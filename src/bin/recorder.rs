//! Read-only tape recorder.
//!
//! Connects to Axiom's WebSocket, subscribes to the global rooms plus the
//! per-pair rooms of newly discovered pairs, and writes every frame to the
//! journal **verbatim**.
//!
//! It never places an order. See `axiomtrade_rs::tape` — the only frame type
//! it can send is a subscription, and it links no executor. Execution is a
//! separate module that arrives later in the build order.
//!
//! ```text
//!   recorder --minutes 30        record for 30 minutes, then flush and exit
//!   recorder                     record until Ctrl-C
//!   recorder --signal-mode       also print a terminal alert on a pair that
//!                                clears the sandbox boundaries in
//!                                `tape::signal_mode` (print-only, isolated
//!                                from the tape and the gate — see that
//!                                module for what it checks and why)
//! ```
//!
//! Ctrl-C flushes the buffer before exiting, so a run is never lost. A
//! dropped connection reconnects on its own (re-reading the session from the
//! bot's Chrome window), so an hours-long run survives network blips.

use axiomtrade_rs::auth::{AuthClient, AuthError, AuthTokens};
use axiomtrade_rs::journal::Journal;
use axiomtrade_rs::tape::{
    classify, default_global_rooms, pair_from_new_pairs, pair_rooms, price, socket, OutboundFrame,
    PairSubscriptions, RoomKind, TapeWriter,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_tungstenite::tungstenite::protocol::Message;

/// Frames buffered before a flush. Sized so a busy pair does not fsync per print.
const FLUSH_AT: usize = 200;
/// Wall-clock flush, so a quiet market still persists what it saw.
const FLUSH_EVERY: Duration = Duration::from_secs(5);
/// Status line cadence.
const STATUS_EVERY: Duration = Duration::from_secs(15);
/// No frames for this long means the stream is dead, not that the market is
/// quiet: reconnect. A silently dead socket is the failure this repo already
/// has.
const STALE_AFTER: Duration = Duration::from_secs(120);
/// Pairs followed at once. Recording is far cheaper than gating, so this is
/// generous; quiet pairs give their slots up (see `PAIR_IDLE`).
const MAX_PAIRS: usize = 60;
/// A pair with no frames for this long gives its slot to the next launch.
/// The first tape's pairs went quiet after ~3.5 minutes on average.
const PAIR_IDLE: Duration = Duration::from_secs(180);
/// Consecutive failed reconnects before the recorder gives up.
const MAX_FAILURES: u32 = 8;
/// How often the REST spot price is polled for the pairs being followed, so
/// the sim can replay what a confirmed mark would have done (TODOS #9).
/// `PRICE_POLL_MS=0` turns it off. Three polls fit inside the 10 s the exit
/// rails allow a mark to age.
const PRICE_POLL_DEFAULT_MS: u64 = 3_000;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

type BoxError = Box<dyn std::error::Error>;

const COPY_COOKIES: &str = "  Give the recorder its OWN session, not your everyday tab's. Axiom's refresh
  tokens are single-use: whenever your Safari tab renews its login, a copied
  token dies (HTTP 418).

    1. Safari → File → New Private Window, go to https://axiom.trade, sign in with Google
    2. Develop → Show Web Inspector (Cmd+Option+I) → Storage → Cookies → axiom.trade
       (no Develop menu: Safari → Settings → Advanced → Show features for web developers)
    3. Copy the Value of  auth-access-token   into  AXIOM_ACCESS_TOKEN=
       Copy the Value of  auth-refresh-token  into  AXIOM_REFRESH_TOKEN=
    4. Close the private window, so only the recorder ever renews that session
    5. Delete .axiom_tokens.json, then run the recorder within ~10 minutes

  `cargo run --bin trader -- doctor` checks the pasted values look right.";

/// The session from the bot's own Chrome window, plus that Chrome's
/// User-Agent for the socket handshake.
///
/// Opens the window if it is not running, waits for a Google sign-in if
/// there is none, and reloads the axiom.trade tab when the access token is
/// about to lapse so the page renews it. Never refreshes on its own: the
/// refresh token is single-use, and using it here would sign the window out.
async fn chrome_session() -> Result<(AuthTokens, String), BoxError> {
    use axiomtrade_rs::browser::chrome;
    let cfg = chrome::ChromeConfig::from_env()?;

    let browser_ws = match chrome::browser_ws_url(cfg.port).await {
        Some(ws) => {
            println!("bot Chrome window found (debug port {})", cfg.port);
            ws
        }
        None => {
            if chrome::profile_in_use(&cfg.user_data_dir) {
                return Err(format!(
                    "a Chrome is running on the bot profile ({}) without its debugging port.\n  \
                     Quit that Chrome window (Cmd+Q) and run again; the recorder reopens it.",
                    cfg.user_data_dir.display()
                )
                .into());
            }
            chrome::launch(&cfg)?;
            println!("opened the bot's Chrome window ({})", cfg.user_data_dir.display());
            chrome::wait_for_port(cfg.port, 20).await?
        }
    };
    chrome::ensure_axiom_tab(cfg.port).await?;

    let mut session = chrome::read_session(&browser_ws).await?;
    if session.is_none() {
        println!(
            "\n  → Sign in to axiom.trade with Google in the bot's Chrome window.\n    \
             One time only: the window keeps you signed in. Waiting… (Ctrl-C to stop)\n"
        );
        let deadline = Instant::now() + Duration::from_secs(600);
        while session.is_none() {
            if Instant::now() > deadline {
                return Err("no sign-in within 10 minutes".into());
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
            session = chrome::read_session(&browser_ws).await?;
        }
    }
    let mut s = session.expect("loop exits only with a session");

    if expires_within(&s.access_token, 90) {
        println!("  auth      access token about to lapse — reloading the axiom.trade tab to renew it");
        chrome::reload_axiom_tab(cfg.port).await?;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Some(fresh) = chrome::read_session(&browser_ws).await? {
                if !expires_within(&fresh.access_token, 90) {
                    s = fresh;
                    break;
                }
            }
            if Instant::now() > deadline {
                return Err("the tab reloaded but the session did not renew. It may be signed \
                            out: sign in again in the bot's Chrome window and run again."
                    .into());
            }
        }
    }

    println!("  auth      ok — session from the bot's Chrome window ({})", token_lifetime(&s.access_token));
    let ua = chrome::user_agent(cfg.port).await.unwrap_or_else(|| socket::SAFARI_USER_AGENT.to_string());
    Ok((
        AuthTokens {
            expires_at: axiomtrade_rs::auth::client::jwt_expiry(&s.access_token),
            access_token: s.access_token,
            refresh_token: s.refresh_token,
        },
        ua,
    ))
}

/// Poll the REST spot price for the pairs the recorder is following, and send
/// each answer back to be written as a `price:<pair>` frame.
///
/// Read-only, and it never refreshes the session: a 401 stops the polling for
/// this connection rather than spending the single-use refresh token, which
/// would sign the bot's Chrome window out. It only ever reads pairs the
/// recorder already follows, and a failed request is skipped, not retried in
/// a tight loop — a missing confirmation just means `StaleMark` behaves as it
/// does today.
fn spawn_price_poller(
    chrome_port: Option<u16>,
    pairs: tokio::sync::watch::Receiver<Vec<String>>,
    out: tokio::sync::mpsc::Sender<(i64, Vec<price::PairPrice>)>,
) -> tokio::task::JoinHandle<()> {
    let every = std::env::var("PRICE_POLL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(PRICE_POLL_DEFAULT_MS);
    tokio::spawn(async move {
        let Some(port) = chrome_port else {
            println!("  price     no confirmations: they need the bot's Chrome window (AXIOM_LOGIN=chrome)");
            return;
        };
        if every == 0 {
            return;
        }
        let mut errors = 0u32;
        let mut page_ws: Option<String> = None;
        loop {
            tokio::time::sleep(Duration::from_millis(every)).await;
            let batch: Vec<String> = pairs.borrow().iter().take(price::MAX_BATCH).cloned().collect();
            if batch.is_empty() {
                continue;
            }
            // The tab can be closed or navigated away from under us; find it
            // again rather than giving up on the run.
            if page_ws.is_none() {
                page_ws = axiomtrade_rs::browser::chrome::axiom_page_ws(port).await.ok().flatten();
            }
            let Some(ws) = page_ws.clone() else {
                errors += 1;
                if errors % 20 == 1 {
                    println!("  price     no axiom.trade tab in the bot's Chrome window; confirmations paused");
                }
                continue;
            };
            let asked_ms = now_ms();
            match price::fetch_batch(&ws, &batch).await {
                Ok(prices) => {
                    errors = 0;
                    if out.send((asked_ms, prices)).await.is_err() {
                        return; // the recorder moved on
                    }
                }
                Err(price::PriceError::Unauthorized) => {
                    println!("  price     confirmation polling stopped: session refused (not refreshing it here)");
                    return;
                }
                Err(e) => {
                    errors += 1;
                    page_ws = None; // re-resolve the tab next time
                    if errors % 20 == 1 {
                        println!("  price     poll failed ({e}); confirmations are optional, recording continues");
                    }
                }
            }
        }
    })
}

fn expires_within(access_token: &str, secs: i64) -> bool {
    axiomtrade_rs::auth::client::jwt_expiry(access_token)
        .is_none_or(|exp| exp - chrono::Utc::now() < chrono::Duration::seconds(secs))
}

/// `cookies` / `password` modes: a saved session the recorder refreshes
/// itself, else the tokens pasted into .env, else a password login.
async fn saved_or_manual_session(method: &str) -> Result<AuthTokens, BoxError> {
    // Present as the browser the pasted session was issued to.
    let mut auth = AuthClient::new_with_user_agent(socket::SAFARI_USER_AGENT)?;
    match auth.ensure_valid_authentication().await {
        Ok(t) => {
            println!("ok (saved session, {})", token_lifetime(&t.access_token));
            Ok(t)
        }
        Err(
            AuthError::NotAuthenticated
            | AuthError::TokenExpired
            | AuthError::TokenNotFound
            | AuthError::RefreshFailed(_),
        ) => {
            if method == "password" {
                println!("no saved session — logging in with email + password");
                interactive_login(&mut auth).await
            } else {
                println!("no saved session — using the cookies pasted into .env");
                browser_session(&mut auth).await
            }
        }
        Err(e) => Err(e.into()),
    }
}

/// Seed the session from the browser cookies in .env, refreshing the access
/// token if the copied one has already expired.
async fn browser_session(auth: &mut AuthClient) -> Result<AuthTokens, BoxError> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let (Some(access), Some(refresh)) = (env("AXIOM_ACCESS_TOKEN"), env("AXIOM_REFRESH_TOKEN")) else {
        return Err(format!("AXIOM_ACCESS_TOKEN / AXIOM_REFRESH_TOKEN are not set in .env.\n\n{COPY_COOKIES}").into());
    };
    auth.import_session(&access, &refresh).await?;
    let tokens = auth.ensure_valid_authentication().await.map_err(|e| {
        format!(
            "the browser session in .env was not accepted ({e}).\n\n{COPY_COOKIES}"
        )
    })?;
    println!("  auth      ok — browser session ({})", token_lifetime(&tokens.access_token));
    Ok(tokens)
}

fn token_lifetime(access_token: &str) -> String {
    match axiomtrade_rs::auth::client::jwt_expiry(access_token) {
        Some(exp) => {
            let mins = (exp - chrono::Utc::now()).num_minutes();
            if mins >= 0 { format!("access token valid {mins} more min") } else { "access token expired".into() }
        }
        None => "access token lifetime unknown".into(),
    }
}

/// Email + password, then the one-time code typed at the terminal. Only for
/// accounts that sign in with a password, and only with AXIOM_LOGIN=password.
///
/// A new, separate session: the browser's own session is untouched. Sharing
/// the browser's refresh token instead would have two holders of a
/// single-use token, and one of them would end up logged out.
async fn interactive_login(auth: &mut AuthClient) -> Result<AuthTokens, BoxError> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let email = env("AXIOM_EMAIL").ok_or("AXIOM_EMAIL is not set in .env")?;
    let password = env("AXIOM_PASSWORD").ok_or("AXIOM_PASSWORD is not set in .env")?;

    let pending = auth.start_login(&email, &password).await?;
    println!("  otp       Axiom is emailing a login code to {}", mask_email(pending.email()));

    let code = tokio::task::spawn_blocking(|| -> std::io::Result<String> {
        use std::io::Write;
        print!("  code      ");
        std::io::stdout().flush()?;
        let mut s = String::new();
        std::io::stdin().read_line(&mut s)?;
        Ok(s.trim().to_string())
    })
    .await??;
    if code.is_empty() || !code.chars().all(|c| c.is_ascii_digit()) {
        return Err("expected the numeric code from the email; nothing was sent".into());
    }

    let result = auth.finish_login(pending, &code).await?;
    println!("  auth      ok — session saved to .axiom_tokens.json (0600); later runs skip the code");
    Ok(result.tokens)
}

fn mask_email(email: &str) -> String {
    match email.split_once('@') {
        Some((user, domain)) => format!("{}…@{domain}", user.chars().take(2).collect::<String>()),
        None => "<your AXIOM_EMAIL>".into(),
    }
}

fn login_failed_help(e: &dyn std::error::Error) {
    eprintln!("\n  Login failed: {e}\n\n  Nothing was recorded and nothing was traded.");
}

#[tokio::main]
async fn main() {
    // Never `dotenv().ok()`: a bad line silently drops every key after it,
    // including the session tokens at the bottom of the file.
    if let Err(p) = axiomtrade_rs::utils::env_loader::load_dotenv_strict() {
        eprintln!("\n  {p}\n\n  Nothing was recorded and nothing was traded.");
        std::process::exit(1);
    }

    let mut minutes: Option<u64> = None;
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--minutes") {
        minutes = args.get(i + 1).and_then(|v| v.parse().ok());
        if minutes.is_none() {
            eprintln!("--minutes needs a number");
            std::process::exit(2);
        }
    }
    let signal_mode = args.iter().any(|a| a == "--signal-mode");

    if let Err(e) = run(minutes, signal_mode).await {
        eprintln!("\nrecorder failed: {e}");
        std::process::exit(1);
    }
}

async fn run(minutes: Option<u64>, signal_mode: bool) -> Result<(), Box<dyn std::error::Error>> {
    let journal_path =
        std::env::var("JOURNAL_PATH").unwrap_or_else(|_| "./data/journal.sqlite".into());
    let journal = Journal::open(&journal_path)?;
    let start_count = journal.tape_frame_count()?;
    println!("tape recorder — READ ONLY, places no orders");
    println!("  journal   {journal_path} ({start_count} frames already recorded)");
    if signal_mode {
        println!(
            "  signal    ON — print-only sandbox scan (pool_sol > {:.0}, flow_skew <= {:.0}, top_holder_dump < {:.0}%). No orders, no extra journal writes.",
            axiomtrade_rs::tape::signal_mode::MIN_POOL_SOL,
            axiomtrade_rs::tape::signal_mode::MAX_FLOW_SKEW_SOL,
            axiomtrade_rs::tape::signal_mode::MAX_TOP_HOLDER_DUMP * 100.0
        );
    }
    let mut scanner = signal_mode.then(axiomtrade_rs::tape::signal_mode::SignalScanner::new);

    let method = std::env::var("AXIOM_LOGIN").unwrap_or_default();
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            stop.store(true, Ordering::Relaxed);
        });
    }

    // Mark confirmations are fetched as the page (Axiom answers that route only
    // to a real browser session), so they need the bot's Chrome window.
    // Unset means chrome, as in `authenticate`.
    let chrome_port = matches!(method.trim(), "chrome" | "")
        .then(axiomtrade_rs::browser::chrome::ChromeConfig::from_env)
        .and_then(Result::ok)
        .map(|c| c.port);

    let mut writer = TapeWriter::new(journal, FLUSH_AT);
    let mut subs = PairSubscriptions::new(MAX_PAIRS, PAIR_IDLE.as_millis() as i64);
    let began = Instant::now();
    let deadline = minutes.map(|m| began + Duration::from_secs(m * 60));
    let mut unparsed: u64 = 0;
    let mut reconnects: u32 = 0;
    let mut failures: u32 = 0;
    let mut first = true;

    // Each pass: log in, connect, subscribe, record until the connection
    // drops. A drop reconnects with backoff; Ctrl-C or the time limit ends it.
    // On the first pass any failure is fatal and explained: nothing has been
    // recorded, and the operator is watching.
    'session: loop {
        // Also here, not only in the connected loop below: a drop near the end
        // of a run would otherwise reconnect and record past the limit, and a
        // run that kept losing its connection would never stop at all.
        if deadline.is_some_and(|d| Instant::now() >= d) {
            println!("\n  time limit reached — flushing.");
            break 'session;
        }
        print!("  auth      ");
        let (tokens, user_agent) = match authenticate(&method).await {
            Ok(x) => x,
            Err(e) if first => {
                login_failed_help(&*e);
                return Err(e);
            }
            Err(e) => {
                println!("failed: {e}");
                if !backoff(&mut failures, &stop).await {
                    break 'session;
                }
                continue;
            }
        };

        // Not `connect_async`: it sends header names lowercase and the socket
        // host answers that with a 444. See `tape::socket`.
        let host = "socket8.axiom.trade";
        let cookie = format!(
            "auth-access-token={}; auth-refresh-token={}",
            tokens.access_token, tokens.refresh_token
        );
        print!("  socket    ");
        let ws = match socket::connect(host, &cookie, &user_agent).await {
            Ok(ws) => ws,
            Err(socket::ConnectError::Refused { status }) if first => {
                println!("REFUSED");
                eprintln!("\n  WebSocket handshake returned HTTP {status}.");
                match status {
                    401 | 403 => eprintln!(
                        "  The session was rejected. Sign in again in the bot's Chrome window\n  \
                         (or, for AXIOM_LOGIN=cookies, delete .axiom_tokens.json and re-copy)."
                    ),
                    444 => eprintln!(
                        "  444 is nginx dropping a request it thinks is a bot, before it looks at\n  \
                         the session. The handshake's shape was not accepted."
                    ),
                    _ => {}
                }
                eprintln!("\n  Nothing was recorded and nothing was traded.");
                return Err(format!("socket handshake refused: HTTP {status}").into());
            }
            Err(e) if first => return Err(e.into()),
            Err(e) => {
                println!("failed: {e}");
                if !backoff(&mut failures, &stop).await {
                    break 'session;
                }
                continue;
            }
        };
        println!("connected wss://{host}/");
        failures = 0;
        log_event(&mut writer, if first { "connected" } else { "reconnected" }, "")?;
        let (mut sink, mut stream) = ws.split();

        // Subscribe: globals, own fills, and on a reconnect every pair still
        // holding a slot. Retired pairs are not re-joined; they had gone quiet.
        let globals = default_global_rooms();
        for room in &globals {
            sink.send(Message::Text(OutboundFrame::Join { room: room.clone() }.to_json())).await?;
        }
        if let Ok(uuid) = std::env::var("AXIOM_USER_UUID") {
            if !uuid.trim().is_empty() && !uuid.starts_with("00000000") {
                let room = format!("user-tx:{uuid}");
                sink.send(Message::Text(OutboundFrame::Join { room }.to_json())).await?;
            }
        }
        let rejoin = subs.active_pairs();
        for pair in &rejoin {
            for room in pair_rooms(pair) {
                sink.send(Message::Text(OutboundFrame::Join { room }.to_json())).await?;
            }
        }
        if first {
            println!("  rooms     {} global: {} (+ user-tx)", globals.len(), globals.join(", "));
            match minutes {
                Some(m) => println!("\n  recording for {m} minute(s). Ctrl-C to stop early.\n"),
                None => println!("\n  recording until Ctrl-C.\n"),
            }
        } else {
            println!("  rooms     resubscribed: {} global + {} active pairs", globals.len(), rejoin.len());
        }
        first = false;

        let mut last_flush = Instant::now();
        let mut last_status = Instant::now();
        let mut last_frame = Instant::now();

        // Mark confirmation, on its own task: a request takes ~90 ms and can
        // take a second, and the frame loop must never wait on it. The loop
        // publishes the pairs it is following; the task answers with prices.
        let (pairs_tx, pairs_rx) = tokio::sync::watch::channel(subs.active_pairs());
        let (prices_tx, mut prices_rx) = tokio::sync::mpsc::channel(16);
        let poller = spawn_price_poller(chrome_port, pairs_rx, prices_tx);
        let mut polled: u64 = 0;

        let dropped: String = loop {
            if stop.load(Ordering::Relaxed) {
                println!("\n  Ctrl-C — flushing.");
                break 'session;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                println!("\n  time limit reached — flushing.");
                break 'session;
            }

            match tokio::time::timeout(Duration::from_secs(1), stream.next()).await {
                Ok(Some(Ok(Message::Text(txt)))) => {
                    last_frame = Instant::now();
                    let recv = now_ms();

                    // Envelope confirmed live: {"room": "...", "content": ...}
                    match serde_json::from_str::<Value>(&txt) {
                        Ok(v) => {
                            let room = v.get("room").and_then(|r| r.as_str());
                            let content = v.get("content");
                            match (room, content) {
                                (Some(room), Some(content)) => {
                                    writer.record(room, content, &txt, recv)?;

                                    let (kind, pair) = classify(room);
                                    if let Some(pair) = &pair {
                                        subs.touch(pair, recv);
                                        if let Some(scanner) = scanner.as_mut() {
                                            if let Some(sig) = scanner.on_frame(&kind, pair, content, recv) {
                                                axiomtrade_rs::tape::signal_mode::print_alert(&sig);
                                            }
                                        }
                                    }
                                    // Discover pairs and widen the tape.
                                    if kind == RoomKind::NewPairs {
                                        if let Some(pair) = pair_from_new_pairs(content) {
                                            for r in subs.admit(&pair, recv) {
                                                sink.send(Message::Text(OutboundFrame::Join { room: r }.to_json()))
                                                    .await?;
                                            }
                                        }
                                    }
                                }
                                // Not an envelope we recognise. Record it anyway
                                // under a synthetic room: an unknown frame is data,
                                // and silently dropping it is exactly the bug that
                                // makes this SDK's websocket useless.
                                _ => {
                                    unparsed += 1;
                                    writer.record("__unenveloped", &Value::Null, &txt, recv)?;
                                }
                            }
                        }
                        Err(_) => {
                            unparsed += 1;
                            writer.record("__unparseable", &Value::Null, &txt, recv)?;
                        }
                    }
                }
                Ok(Some(Ok(Message::Close(f)))) => break format!("server closed the connection: {f:?}"),
                Ok(Some(Ok(_))) => {} // ping/pong/binary
                Ok(Some(Err(e))) => break format!("socket error: {e}"),
                Ok(None) => break "stream ended".to_string(),
                Err(_) => {} // 1s tick with no frame; fall through to housekeeping
            }

            // Confirmations the poller has answered with, and the pairs it
            // should ask about next.
            while let Ok((asked_ms, prices)) = prices_rx.try_recv() {
                for p in &prices {
                    let (room, content, raw) = price::frame_json(p, asked_ms);
                    writer.record(&room, &content, &raw, now_ms())?;
                    polled += 1;
                }
            }
            let _ = pairs_tx.send(subs.active_pairs());

            if last_flush.elapsed() >= FLUSH_EVERY {
                writer.flush()?;
                last_flush = Instant::now();
            }

            // `sol-slot` alone ticks several times a second, so total silence
            // is a dead connection, not a quiet market. Reconnect.
            if last_frame.elapsed() >= STALE_AFTER {
                break format!("no frames for {}s", STALE_AFTER.as_secs());
            }

            if last_status.elapsed() >= STATUS_EVERY {
                let secs = began.elapsed().as_secs().max(1);
                let total = writer.total_written + writer.pending() as u64;
                println!(
                    "  {:>5}s  {:>7} frames  {:>5.1}/s  pairs {:>2}/{} active, {} joined, {} retired, {polled} price checks",
                    secs,
                    total,
                    total as f64 / secs as f64,
                    subs.len(),
                    MAX_PAIRS,
                    subs.joined_total(),
                    subs.evicted_total()
                );
                last_status = Instant::now();
            }
        };

        poller.abort();
        log_event(&mut writer, "connection_lost", &dropped)?;
        writer.flush()?;
        reconnects += 1;
        println!("\n  connection lost: {dropped}. Reconnecting (#{reconnects}).");
        if !backoff(&mut failures, &stop).await {
            break 'session;
        }
    }

    writer.flush()?;

    // ── Report ───────────────────────────────────────────────────────────────
    let secs = began.elapsed().as_secs().max(1);
    let journal = writer.journal();
    println!("\n  recorded {} frames in {}s", writer.total_written, secs);
    println!("  journal now holds {} frames total", journal.tape_frame_count()?);
    println!(
        "  pairs     {} joined, {} retired after {} min quiet, {} reconnect(s)",
        subs.joined_total(),
        subs.evicted_total(),
        PAIR_IDLE.as_secs() / 60,
        reconnects
    );
    if unparsed > 0 {
        println!("  {unparsed} frame(s) did not match the expected envelope (kept verbatim)");
    }
    println!("\n  by room kind:");
    for (kind, n) in journal.tape_counts_by_kind()? {
        println!("    {kind:<14} {n:>8}");
    }
    println!("\n  no orders were placed.");
    Ok(())
}

/// The recorder's own events, stored in the journal beside the tape under the
/// synthetic room `__recorder`, so a coverage gap found later carries its
/// reason instead of needing the terminal scrollback.
fn log_event(writer: &mut TapeWriter, event: &str, detail: &str) -> Result<(), BoxError> {
    let content = serde_json::json!({ "event": event, "detail": detail });
    let raw = serde_json::json!({ "room": "__recorder", "content": content }).to_string();
    writer.record("__recorder", &content, &raw, now_ms())?;
    Ok(())
}

/// Where the session comes from, per AXIOM_LOGIN:
///   chrome   (default) read it from the bot's own Chrome window, which renews
///            itself; the recorder never refreshes. See browser::chrome.
///   cookies  tokens pasted into .env, then a saved session the recorder
///            refreshes itself. ("browser" is accepted as the old name.)
///   password email + password + emailed code. Password accounts only, and
///            opt-in so a Google password in AXIOM_PASSWORD is never hashed and
///            sent to Axiom.
async fn authenticate(method: &str) -> Result<(AuthTokens, String), BoxError> {
    match method.trim() {
        "chrome" | "" => chrome_session().await,
        m @ ("cookies" | "browser" | "password") => {
            saved_or_manual_session(m).await.map(|t| (t, socket::SAFARI_USER_AGENT.to_string()))
        }
        other => Err(format!("AXIOM_LOGIN={other:?}: expected chrome, cookies or password").into()),
    }
}

/// Wait before the next attempt: 2 s, 5 s, 10 s, 30 s, then 60 s. Returns
/// `false` to give up — after `MAX_FAILURES` in a row, or on Ctrl-C.
async fn backoff(failures: &mut u32, stop: &AtomicBool) -> bool {
    const STEPS: [u64; 5] = [2, 5, 10, 30, 60];
    *failures += 1;
    if *failures > MAX_FAILURES {
        println!("  giving up after {MAX_FAILURES} failed reconnects in a row.");
        return false;
    }
    let wait = STEPS[(*failures as usize - 1).min(STEPS.len() - 1)];
    println!("  retrying in {wait}s ({}/{MAX_FAILURES})", *failures);
    for _ in 0..wait {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    !stop.load(Ordering::Relaxed)
}
