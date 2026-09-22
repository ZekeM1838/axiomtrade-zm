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
const MAX_PAIRS: usize = 70;
/// A pair with no frames for this long gives its slot to the next launch.
/// The first tape's pairs went quiet after ~3.5 minutes on average.
const PAIR_IDLE: Duration = Duration::from_secs(180);
/// Of `MAX_PAIRS`, how many are held for migration destinations.
///
/// Sized from the tape, not guessed. Pump AMM and Raydium CPMM migrations
/// arrived at 952 over 858 recorded minutes, about 1.11 a minute. Held for
/// `MIGRATED_IDLE`, steady-state occupancy is ~1.11 x 35 = 39, so 40 covers the
/// mean with a little headroom and bursts spill into the shared pool.
///
/// This is a deliberate rebalance, not a tuning tweak: the newborn population
/// existed to serve the micro-scalp hypothesis the Phase 0 gate retired, and
/// W3A needs migrated pairs instead. Newborns keep 20 slots because a
/// migration's own curve-phase history (where `dev_has_sold` is computed)
/// comes from having followed the `from` pair before it graduated.
///
/// Resized 2026-09-22 from 40 (of 60) to 50 (of 70). The live post-cutover run
/// measured target-venue migrations at ~1.3 a minute, not 1.11; held for
/// `MIGRATED_MAX_AGE` that is ~46 slots, so 40 turned ~15% away even with an
/// age limit. Newborns keep their 20.
const MIGRATED_SLOTS: usize = 50;
/// Idle timeout for a migrated pair. Must exceed the longest horizon under
/// test: Pump AMM migrations printed for 24.4 minutes on average and Raydium
/// CPMM for 40.1, and a 30 minute swing needs 30 minutes of prints after entry.
const MIGRATED_IDLE: Duration = Duration::from_secs(35 * 60);
/// Hard lifetime of a migrated slot. Without it the idle timeout was the only
/// exit, busy pools never idled, and the 2026-09-22 run captured zero
/// target-venue migrations after its first ~45 minutes. A released pair stays
/// joined on the socket, so its prints keep recording past this.
const MIGRATED_MAX_AGE: Duration = Duration::from_secs(35 * 60);
/// Venues a migration is worth protecting a slot for.
///
/// Meteora AMM V2 is 72% of migrations and is deliberately absent: its reserve
/// path fails a `k = S*T` invariant check (27% of windows negative) and TODOS
/// #9 measured only 21% price agreement on it, so we cannot price it. It still
/// records opportunistically in the shared pool — excluding it at capture would
/// be irreversible, and the distrust is an analysis problem, not a data one.
const MIGRATED_PROTOCOLS: [&str; 3] = ["Pump AMM", "Raydium CPMM", "Raydium V4"];
/// Consecutive failed reconnects before the recorder gives up.
const MAX_FAILURES: u32 = 8;
/// Wall-clock ahead of monotonic by this much in one tick means the machine was
/// suspended. The loop ticks at 1 s, so this is well clear of scheduler jitter.
const SLEEP_DETECT_MS: i64 = 5_000;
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
/// `quiet` suppresses this task's own `println!`s: while `--signal-mode` owns
/// the alternate screen, any stray print from this independent task would
/// scribble over the TUI's drawn frame. The errors it would have reported are
/// already non-fatal ("confirmations are optional, recording continues"), so
/// quiet just means the operator does not see them until they check the log
/// with signal-mode off.
fn spawn_price_poller(
    chrome_port: Option<u16>,
    pairs: tokio::sync::watch::Receiver<Vec<String>>,
    out: tokio::sync::mpsc::Sender<(i64, Vec<price::PairPrice>)>,
    quiet: bool,
) -> tokio::task::JoinHandle<()> {
    let every = std::env::var("PRICE_POLL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(PRICE_POLL_DEFAULT_MS);
    tokio::spawn(async move {
        let Some(port) = chrome_port else {
            if !quiet {
                println!("  price     no confirmations: they need the bot's Chrome window (AXIOM_LOGIN=chrome)");
            }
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
                if !quiet && errors % 20 == 1 {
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
                    if !quiet {
                        println!("  price     confirmation polling stopped: session refused (not refreshing it here)");
                    }
                    return;
                }
                Err(e) => {
                    errors += 1;
                    page_ws = None; // re-resolve the tab next time
                    if !quiet && errors % 20 == 1 {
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
    let mut tui: Option<axiomtrade_rs::tape::signal_tui::SignalTui> = None;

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
    let mut subs = PairSubscriptions::new(MAX_PAIRS, PAIR_IDLE.as_millis() as i64)
        .with_migrated(MIGRATED_SLOTS, MIGRATED_IDLE.as_millis() as i64)
        .with_migrated_max_age(MIGRATED_MAX_AGE.as_millis() as i64);
    // `new_pairs` and `migrations` announce the same destination in the same
    // instant (measured delta: 0.0 s) and their order is not guaranteed, so
    // both halves are remembered and whichever lands second does the work.
    let mut migrated_to: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut pair_protocol: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let began = Instant::now();
    let deadline = minutes.map(|m| began + Duration::from_secs(m * 60));
    let mut unparsed: u64 = 0;
    let mut reconnects: u32 = 0;
    let mut failures: u32 = 0;
    let mut first = true;
    // How often the sell-alert box polls Axiom's own PnL row — only while an
    // alert is marked bought (`SignalTui::has_bought_alert`), so this costs
    // nothing the rest of the time.
    const POSITION_POLL_EVERY: Duration = Duration::from_secs(3);
    let mut last_position_poll = Instant::now() - POSITION_POLL_EVERY;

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

        // Hand the screen to the dashboard now that the ordinary startup /
        // reconnect messages above have printed. Falls back to the plain
        // print-per-alert path if the terminal cannot take raw mode (stdout
        // piped to a file, a non-interactive shell) — recording is unaffected
        // either way.
        if signal_mode {
            match tui.as_mut() {
                Some(t) => {
                    if let Err(e) = t.resume() {
                        println!("  signal    could not reclaim the terminal ({e}); alerts will print plainly");
                        tui = None;
                    }
                }
                None => match axiomtrade_rs::tape::signal_tui::SignalTui::new() {
                    Ok(t) => tui = Some(t),
                    Err(e) => println!("  signal    TUI unavailable ({e}); falling back to plain alerts"),
                },
            }
        }

        let mut last_flush = Instant::now();
        let mut last_status = Instant::now();
        let mut last_frame = Instant::now();
        // Sleep detection, paired: `Instant` is monotonic and does NOT advance
        // while the machine is suspended, `SystemTime` does. Their divergence
        // across one tick is how long we were unconscious.
        let mut last_tick = (Instant::now(), now_ms());

        // Mark confirmation, on its own task: a request takes ~90 ms and can
        // take a second, and the frame loop must never wait on it. The loop
        // publishes the pairs it is following; the task answers with prices.
        let (pairs_tx, pairs_rx) = tokio::sync::watch::channel(subs.active_pairs());
        let (prices_tx, mut prices_rx) = tokio::sync::mpsc::channel(16);
        let poller = spawn_price_poller(chrome_port, pairs_rx, prices_tx, tui.is_some());
        let mut polled: u64 = 0;

        let dropped: String = loop {
            if stop.load(Ordering::Relaxed) {
                drop(tui.take()); // restore the terminal before the final report prints
                println!("\n  Ctrl-C — flushing.");
                break 'session;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                drop(tui.take());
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
                                                match tui.as_mut() {
                                                    Some(t) => t.record_alert(sig, recv),
                                                    None => axiomtrade_rs::tape::signal_mode::print_alert(&sig),
                                                }
                                            }
                                        }
                                    }
                                    // Discover pairs and widen the tape.
                                    if kind == RoomKind::NewPairs {
                                        if let Some(pair) = pair_from_new_pairs(content) {
                                            let proto = content
                                                .get("protocol")
                                                .and_then(Value::as_str)
                                                .unwrap_or_default()
                                                .to_string();
                                            let priority = MIGRATED_PROTOCOLS.contains(&proto.as_str())
                                                && migrated_to.contains(&pair);
                                            pair_protocol.insert(pair.clone(), proto);
                                            let rooms = if priority {
                                                subs.admit_migrated(&pair, recv)
                                            } else {
                                                subs.admit(&pair, recv)
                                            };
                                            for r in rooms {
                                                sink.send(Message::Text(OutboundFrame::Join { room: r }.to_json()))
                                                    .await?;
                                            }
                                        }
                                    }
                                    // A migration completed. Protect its
                                    // destination: on the 2026-09-21 tape only
                                    // 15% of migrations kept a slot long enough
                                    // to print, which is why W3A had nothing to
                                    // measure.
                                    if kind == RoomKind::Migrations {
                                        if let Some(to) = content.get("to").and_then(Value::as_str) {
                                            migrated_to.insert(to.to_string());
                                            let known_good = pair_protocol
                                                .get(to)
                                                .is_some_and(|p| MIGRATED_PROTOCOLS.contains(&p.as_str()));
                                            // Unknown protocol means `new_pairs`
                                            // has not landed yet; it will read
                                            // `migrated_to` and admit correctly.
                                            if known_good {
                                                for r in subs.promote(to, recv) {
                                                    sink.send(Message::Text(
                                                        OutboundFrame::Join { room: r }.to_json(),
                                                    ))
                                                    .await?;
                                                }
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

            // Did the machine just sleep? Every multi-minute hole in the
            // 2026-09-21 tape was this, not a fault: an 8h44m one was the lid
            // closing. `STALE_AFTER` cannot catch it, because `last_frame` is
            // an `Instant` and suspended time never reaches it — correct
            // behaviour that happens to be blind here. Recording the event
            // makes a gap self-explanatory instead of needing `pmset -g log`,
            // and the socket is certainly dead, so reconnect now rather than
            // waiting out a staleness clock that just restarted.
            let slept_ms = (now_ms() - last_tick.1) - last_tick.0.elapsed().as_millis() as i64;
            last_tick = (Instant::now(), now_ms());
            if slept_ms >= SLEEP_DETECT_MS {
                log_event(&mut writer, "slept", &format!("{:.0}s suspended", slept_ms as f64 / 1000.0))?;
                writer.flush()?;
                break format!("machine slept for {:.0}s", slept_ms as f64 / 1000.0);
            }

            // `sol-slot` alone ticks several times a second, so total silence
            // is a dead connection, not a quiet market. Reconnect.
            if last_frame.elapsed() >= STALE_AFTER {
                break format!("no frames for {}s", STALE_AFTER.as_secs());
            }

            // The dashboard redraws on its own cadence (`maybe_draw`
            // self-throttles), checked every tick rather than only every
            // `STATUS_EVERY` so the quit key and a fresh alert both feel
            // immediate. With no TUI, the plain 15 s status line is unchanged.
            // Read any pending key/click first, as a short-lived borrow: the
            // navigate call below is async, and a `&mut SignalTui` cannot be
            // held across that await while also being re-borrowed after it.
            let tui_action = match tui.as_mut() {
                Some(t) => t.poll_input(&stop)?,
                None => axiomtrade_rs::tape::signal_tui::TuiAction::None,
            };
            match tui_action {
                axiomtrade_rs::tape::signal_tui::TuiAction::OpenPair { pair, pool_sol } => {
                    let nav_result = match chrome_port {
                        Some(port) => axiomtrade_rs::tape::signal_tui::navigate_to_pair(port, &pair).await,
                        None => Err("no bot Chrome window configured (AXIOM_LOGIN=chrome)".to_string()),
                    };
                    // Page.navigate returns as soon as Chrome ACCEPTS the
                    // navigation, not once the new page has actually loaded and
                    // its SPA has mounted — reading the page immediately after
                    // was landing mid-navigation and finding nothing. This is a
                    // blunt fixed wait rather than polling for a ready signal
                    // this repo hasn't verified exists; it only costs time on an
                    // occasional, operator-triggered action, and frames arriving
                    // during it queue in the socket rather than being lost.
                    if nav_result.is_ok() {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                    }
                    // Best-effort: the settings panel may not be open on the new
                    // page, in which case this reports which field(s) it could
                    // not find rather than pretending it worked. Either way,
                    // nothing here clicks Buy — that stays the operator's call.
                    let preset_result = match chrome_port {
                        Some(port) => axiomtrade_rs::tape::signal_tui::write_suggested_presets(port, pool_sol).await,
                        None => Err("no bot Chrome window configured".to_string()),
                    };
                    let wallet_sol = match chrome_port {
                        Some(port) => axiomtrade_rs::tape::signal_tui::read_wallet_balance_sol(port).await.ok(),
                        None => None,
                    };
                    let nav_ok = nav_result.is_ok();
                    if let Some(t) = tui.as_mut() {
                        let nav_msg = match nav_result {
                            Ok(()) => format!("opened {pair}"),
                            Err(e) => format!("open failed: {e}"),
                        };
                        let preset_msg = match preset_result {
                            Ok(applied) => applied,
                            Err(e) => format!("presets not applied ({e})"),
                        };
                        // 1% of the LIVE wallet balance: prudent, bounded
                        // position sizing — NOT a claim that this size (or
                        // any size) makes the trade profitable. Nothing sizes
                        // a "profitable" clip; the strategy's own measured
                        // expectancy is negative regardless of clip size.
                        let wallet_msg = match wallet_sol {
                            Some(sol) => format!("  |  wallet {sol:.3} SOL  |  risk-sized clip {:.4} SOL (1% of balance, not a profit guarantee)", (sol * 0.01).max(0.001)),
                            None => String::new(),
                        };
                        t.note(format!("{nav_msg}  |  {preset_msg}{wallet_msg}"));
                        // The position row belongs to whichever page is open now,
                        // so PnL polling should track this pair from here on.
                        if nav_ok {
                            t.set_last_opened(pair.clone());
                        }
                    }
                }
                axiomtrade_rs::tape::signal_tui::TuiAction::MarkBought { pair, pool_sol, flow_skew_sol, top_holder_dump_pct, at_ms } => {
                    // See signal_tui's module doc: deliberately its own
                    // record kind, never journal::FillRecord — this is a
                    // keypress and Axiom's displayed PnL, not a verified
                    // on-chain fill.
                    let content = serde_json::json!({
                        "event": "manual_entry", "pair": pair, "bought_at_ms": at_ms,
                        "pool_sol": pool_sol, "flow_skew_sol": flow_skew_sol, "top_holder_dump_pct": top_holder_dump_pct,
                    });
                    let raw = serde_json::json!({ "room": format!("manual_entry:{pair}"), "content": content }).to_string();
                    writer.record(&format!("manual_entry:{pair}"), &content, &raw, at_ms)?;
                    if let Some(t) = tui.as_mut() {
                        t.note(format!("marked bought: {pair} (journaled)"));
                    }
                }
                axiomtrade_rs::tape::signal_tui::TuiAction::ClearBought { pair, last_pnl_pct, in_trade_s, at_ms } => {
                    let content = serde_json::json!({
                        "event": "manual_exit", "pair": pair, "cleared_at_ms": at_ms,
                        "in_trade_s": in_trade_s, "last_pnl_pct": last_pnl_pct,
                    });
                    let raw = serde_json::json!({ "room": format!("manual_exit:{pair}"), "content": content }).to_string();
                    writer.record(&format!("manual_exit:{pair}"), &content, &raw, at_ms)?;
                    if let Some(t) = tui.as_mut() {
                        t.note(format!("cleared bought mark: {pair} (journaled)"));
                    }
                }
                axiomtrade_rs::tape::signal_tui::TuiAction::None => {}
            }

            // The sell-alert box: only while something is marked bought, and
            // no more often than POSITION_POLL_EVERY. Read-only — this can
            // only ring the bell and update a display, never place an order.
            let should_poll_position = tui.as_ref().is_some_and(|t| t.has_bought_alert()) && last_position_poll.elapsed() >= POSITION_POLL_EVERY;
            if should_poll_position {
                last_position_poll = Instant::now();
                if let Some(port) = chrome_port {
                    if let Ok(pnl) = axiomtrade_rs::tape::signal_tui::read_position_pnl(port).await {
                        // Same manual_* record kind as MarkBought/ClearBought
                        // — Axiom's own displayed PnL, journaled as a time
                        // series, never as journal::FillRecord (see
                        // signal_tui's module doc).
                        if let Some(pair) = tui.as_ref().and_then(|t| t.last_opened_pair()) {
                            let now = now_ms();
                            let content = serde_json::json!({
                                "event": "manual_pnl", "pair": pair, "pnl_sol": pnl.pnl_sol, "pnl_pct": pnl.pnl_pct,
                            });
                            let raw = serde_json::json!({ "room": format!("manual_pnl:{pair}"), "content": content }).to_string();
                            writer.record(&format!("manual_pnl:{pair}"), &content, &raw, now)?;
                        }
                        if let Some(t) = tui.as_mut() {
                            t.apply_position_pnl(pnl);
                        }
                    }
                }
            }

            if let Some(t) = tui.as_mut() {
                if let Some(scanner) = scanner.as_ref() {
                    t.update_pairs(scanner.snapshot());
                }
                let secs = began.elapsed().as_secs().max(1);
                let total = writer.total_written + writer.pending() as u64;
                t.update_status(axiomtrade_rs::tape::signal_tui::StatusLine {
                    journal_path: journal_path.clone(),
                    uptime_secs: secs,
                    total_frames: total,
                    frames_per_sec: total as f64 / secs as f64,
                    pairs_active: subs.len(),
                    pairs_capacity: MAX_PAIRS,
                    pairs_joined: subs.joined_total(),
                    pairs_retired: subs.evicted_total() as usize,
                    price_checks: polled,
                });
                t.maybe_draw()?;
            } else if last_status.elapsed() >= STATUS_EVERY {
                let secs = began.elapsed().as_secs().max(1);
                let total = writer.total_written + writer.pending() as u64;
                // The tier split is the number that says whether the reserve is
                // sized right: it should settle near MIGRATED_SLOTS. Pinned at
                // the cap means migrations are being turned away and the
                // reserve (or MAX_PAIRS) is too small.
                println!(
                    "  {:>5}s  {:>7} frames  {:>5.1}/s  pairs {:>2}/{} active ({:>2} migrated/{}), {} joined, {} retired, {polled} price checks",
                    secs,
                    total,
                    total as f64 / secs as f64,
                    subs.len(),
                    MAX_PAIRS,
                    subs.migrated_len(),
                    MIGRATED_SLOTS,
                    subs.joined_total(),
                    subs.evicted_total()
                );
                last_status = Instant::now();
            }
        };

        poller.abort();
        // Give the screen back for the plain reconnect/backoff messages below;
        // `resume` reclaims it once resubscribed, further up this loop.
        if let Some(t) = tui.as_mut() {
            let _ = t.suspend();
        }
        log_event(&mut writer, "connection_lost", &dropped)?;
        writer.flush()?;
        reconnects += 1;
        println!("\n  connection lost: {dropped}. Reconnecting (#{reconnects}).");
        if !backoff(&mut failures, &stop).await {
            drop(tui.take());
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
