//! A full-screen terminal dashboard for `--signal-mode`. Presentation (and,
//! for the "open this pair" action, browser navigation) only.
//!
//! # Isolation
//!
//! This renders state the recorder already computes ([`super::signal_mode`])
//! and reads terminal input. Its one side effect beyond drawing is
//! [`navigate_to_pair`], which changes what page the bot's EXISTING Axiom tab
//! shows — it opens no new tab, fills no form field, and clicks nothing on
//! that page. This file itself never touches the journal, the socket,
//! `strategy::gate`, `tape::sim`, or an order; `b` and the position poll
//! surface as [`TuiAction`] values, and it's the recorder's own loop
//! (already the sole writer of every other journal record) that turns those
//! into frames.
//!
//! # Manually-marked trades are their own record kind, never `FillRecord`
//!
//! Pressing `b` and the live PnL poll ARE written to the journal (as
//! `manual_entry:<pair>`, `manual_pnl:<pair>`, `manual_exit:<pair>` — plain
//! `RoomKind::Other` frames, the same mechanism as every websocket frame).
//! They are deliberately NOT written as a [`crate::journal::FillRecord`].
//! `FillRecord` exists for a fill traced to a real on-chain transaction —
//! exact signed token/lamport deltas, a signature, a slot, matched from
//! Axiom's own transaction feed. What this module has is an operator's
//! keypress (a timestamp, not a transaction) and Axiom's DISPLAYED PnL
//! percentage (real, but not a raw fill). Writing that into the same table
//! as verified fills would let approximate, keypress-timed data pass as the
//! precise thing `FillRecord`'s own field docs promise. Any future training
//! use of this data should read it as what it is — operator-reported,
//! browser-sourced, honestly imprecise — not silently merged with `fills`.
//!
//! # Why the URL is never guessed
//!
//! Axiom's token-page URL is read from `AXIOM_PAIR_URL_TEMPLATE` in the
//! environment (a `{pair}` placeholder), set by the operator from their own
//! browser's address bar. This repo has twice shipped code against a URL or
//! response shape nobody verified (`get_portfolio_summary`,
//! `get_token_info`/`get_token_analysis` — see TODOS.md); guessing this one
//! would be the same mistake a third time, and unlike those, a wrong guess
//! here changes the tab the operator is about to act on.
//!
//! # Why a guard, not just a shutdown call
//!
//! Raw mode and the alternate screen are terminal-wide state, not
//! process-local: if this exits (return, `?`, or a panic) without restoring
//! them, the operator's shell is left broken — no visible input echo, no
//! cursor, a truncated scrollback — until they know to run `reset`. `Drop`
//! restores it on every exit path, and the panic hook restores it before the
//! default panic handler prints, so a bug here never costs the operator
//! their terminal.
//!
//! # Why polling, not the async event stream
//!
//! The recorder's frame loop already runs its own `tokio::time::timeout`
//! poll once a second-ish; folding a zero-timeout `crossterm::event::poll`
//! into the same loop keeps one control flow instead of two tasks racing to
//! share one stdout.

use super::decode::round_trip_price_impact;
use super::signal_mode::{
    PairSnapshot, SandboxSignal, MAX_FLOW_SKEW_SOL, MAX_TOP_HOLDER_DUMP, MIN_POOL_SOL, MOCK_HARD_STOP_PCT, MOCK_PARTIAL_PROFIT_PCT,
    SANDBOX_CLIP_SOL, SANDBOX_WALLET_SOL,
};
use crossterm::event::{self, EnableMouseCapture, DisableMouseCapture, Event, KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::prelude::CrosstermBackend;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, List, ListItem, Paragraph, Row, Table, Widget};
use ratatui::Terminal;
use std::collections::VecDeque;
use std::io::{self, Stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Alerts kept for the scrollback panel. Bounded so an hours-long run cannot
/// grow this without limit; old alerts are still in the plain-text scrollback
/// nowhere else, but the journal itself is the durable record, not this UI.
const MAX_ALERT_HISTORY: usize = 500;

/// Redraw cadence. Fast enough to feel live, slow enough that redrawing is
/// never the bottleneck next to actual frame decoding.
pub const DRAW_INTERVAL: Duration = Duration::from_millis(200);

/// Lines the ONE highlighted (selected) alert renders — header, the three
/// boundary readings, the advisory line, the strategy-read line, the action
/// hint, and the position/timer line. Mouse hit-testing assumes this exactly
/// matches [`render_alerts`].
const RICH_ITEM_LINES: u16 = 6;
/// Lines every OTHER alert renders. Same assumption as above.
const COMPACT_ITEM_LINES: u16 = 2;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

pub struct StatusLine {
    pub journal_path: String,
    pub uptime_secs: u64,
    pub total_frames: u64,
    pub frames_per_sec: f64,
    pub pairs_active: usize,
    pub pairs_capacity: usize,
    pub pairs_joined: usize,
    pub pairs_retired: usize,
    pub price_checks: u64,
}

struct AlertRow {
    recv_ms: i64,
    sig: SandboxSignal,
    /// Set by the operator pressing `b` on this alert — "I actually bought
    /// this." Starts an honest elapsed-time-in-trade counter. Never set by
    /// this program on its own: there is no position feed here, only what
    /// the operator tells it.
    bought_at_ms: Option<i64>,
    /// Axiom's own PnL for this pair, polled while it is the last-opened
    /// pair and marked bought — see [`SignalTui::apply_position_pnl`]. Real,
    /// not estimated; `None` until the first successful poll.
    live_pnl_pct: Option<f64>,
    /// Edge-triggered like the sandbox scan itself: rings once per crossing
    /// of a mock exit target, not on every poll while still past it.
    sell_alert_rung: bool,
}

/// What pressing Enter or clicking the highlighted alert asked for. The
/// caller (the recorder's async loop) is the one that actually awaits
/// [`navigate_to_pair`] — `poll_input` itself stays synchronous, since
/// crossterm's polling is not async.
pub enum TuiAction {
    None,
    OpenPair { pair: String, pool_sol: f64 },
    /// The operator pressed `b` on a not-yet-bought alert. Carries the
    /// alert's own fire-time signal snapshot so the caller can journal it
    /// alongside the mark — see `signal_tui`'s module doc on why this is a
    /// SEPARATE record kind from `journal::FillRecord`.
    MarkBought { pair: String, pool_sol: f64, flow_skew_sol: f64, top_holder_dump_pct: f64, at_ms: i64 },
    /// The operator pressed `b` again to clear a bought mark.
    ClearBought { pair: String, last_pnl_pct: Option<f64>, in_trade_s: i64, at_ms: i64 },
}

/// Owns the alternate screen for the process's lifetime. Construct once,
/// after the startup banner has printed and before the frame loop begins;
/// [`SignalTui::suspend`] / [`resume`](SignalTui::resume) hand the screen
/// back temporarily for a reconnect's ordinary scrolling messages.
pub struct SignalTui {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    alerts: VecDeque<AlertRow>,
    /// Absolute index into `alerts` (0 = newest) of the ONE highlighted
    /// alert — what Enter or a click acts on. A new alert resets this to 0.
    alert_selected: usize,
    pairs: Vec<PairSnapshot>,
    status: Option<StatusLine>,
    last_draw: Instant,
    last_note: Option<(Instant, String)>,
    /// Read once at startup: is `AXIOM_PAIR_URL_TEMPLATE` usable? Shown in
    /// the footer so the operator knows why Enter does or doesn't navigate.
    nav_enabled: bool,
    /// The pair the browser was last told to open — [`apply_position_pnl`]
    /// assumes the browser is still showing this pair's page, since the
    /// position row has no pair address of its own to match against.
    last_opened_pair: Option<String>,
}

impl SignalTui {
    /// Takes the terminal: enables raw mode, mouse capture, and switches to
    /// the alternate screen. Fails (rather than half-initializing) when
    /// stdout is not a TTY, e.g. output piped to a file — the caller falls
    /// back to [`super::signal_mode::print_alert`] in that case.
    pub fn new() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(e) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture) {
            let _ = disable_raw_mode();
            return Err(e);
        }
        install_panic_restore();
        let terminal = match Terminal::new(CrosstermBackend::new(stdout)) {
            Ok(t) => t,
            Err(e) => {
                let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
                let _ = disable_raw_mode();
                return Err(e);
            }
        };
        Ok(Self {
            terminal,
            alerts: VecDeque::new(),
            alert_selected: 0,
            pairs: Vec::new(),
            status: None,
            last_draw: Instant::now() - DRAW_INTERVAL,
            last_note: None,
            nav_enabled: pair_url_template().is_some(),
            last_opened_pair: None,
        })
    }

    pub fn set_last_opened(&mut self, pair: String) {
        self.last_opened_pair = Some(pair);
    }

    /// The pair a `manual_pnl` journal write should be filed under, if a
    /// poll just succeeded. `None` means there's nothing to attribute it to.
    pub fn last_opened_pair(&self) -> Option<String> {
        self.last_opened_pair.clone()
    }

    /// Whether it's worth the caller spending a CDP round trip on
    /// [`read_position_pnl`] at all right now.
    pub fn has_bought_alert(&self) -> bool {
        self.alerts.iter().any(|a| a.bought_at_ms.is_some())
    }

    /// Applies a poll of Axiom's own PnL to whichever alert matches
    /// [`Self::last_opened_pair`] and is marked bought, ringing the bell
    /// once per crossing of a mock exit target (not on every poll while
    /// still past it — that would just be noise).
    pub fn apply_position_pnl(&mut self, pnl: PositionPnl) {
        let Some(pair) = &self.last_opened_pair else { return };
        let Some(row) = self.alerts.iter_mut().find(|a| &a.sig.pair == pair && a.bought_at_ms.is_some()) else { return };
        row.live_pnl_pct = Some(pnl.pnl_pct);
        let past_target = pnl.pnl_pct <= MOCK_HARD_STOP_PCT || pnl.pnl_pct >= MOCK_PARTIAL_PROFIT_PCT;
        if past_target && !row.sell_alert_rung {
            row.sell_alert_rung = true;
            print!("\x07\x07\x07"); // triple bell: distinct from the single-bell new-alert sound
            let verdict = if pnl.pnl_pct <= MOCK_HARD_STOP_PCT { "HARD STOP" } else { "PARTIAL PROFIT" };
            self.note(format!("SELL ALERT — {pair}: {verdict} hit, PnL {:+.1}% (SOL {:+.4})", pnl.pnl_pct, pnl.pnl_sol));
        } else if !past_target {
            row.sell_alert_rung = false; // back inside the band; a later crossing can ring again
        }
    }

    pub fn record_alert(&mut self, sig: SandboxSignal, recv_ms: i64) {
        self.alerts.push_front(AlertRow { recv_ms, sig, bought_at_ms: None, live_pnl_pct: None, sell_alert_rung: false });
        self.alerts.truncate(MAX_ALERT_HISTORY);
        self.alert_selected = 0; // a new alert regains focus
    }

    pub fn update_pairs(&mut self, pairs: Vec<PairSnapshot>) {
        self.pairs = pairs;
    }

    pub fn update_status(&mut self, status: StatusLine) {
        self.status = Some(status);
    }

    /// A transient status line shown in the footer for a few seconds — the
    /// result of the last navigate attempt, since that call is async and
    /// happens outside this method.
    pub fn note(&mut self, msg: impl Into<String>) {
        self.last_note = Some((Instant::now(), msg.into()));
    }

    /// Non-blocking: quit keys ('q', Esc, Ctrl-C — raw mode stops the
    /// terminal turning Ctrl-C into SIGINT itself, so it must be read here
    /// as a key), Up/Down to move the highlighted alert, Enter or a
    /// left-click on an alert to ask for it to be opened. Sets `stop`
    /// exactly like the recorder's own `tokio::signal::ctrl_c` handler does,
    /// so every existing graceful-shutdown path is unchanged.
    pub fn poll_input(&mut self, stop: &Arc<AtomicBool>) -> io::Result<TuiAction> {
        let mut action = TuiAction::None;
        let size = self.terminal.size()?;
        let term_area = Rect::new(0, 0, size.width, size.height);
        while event::poll(Duration::ZERO)? {
            match event::read()? {
                Event::Key(key) => match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => stop.store(true, Ordering::Relaxed),
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        stop.store(true, Ordering::Relaxed)
                    }
                    KeyCode::Up => self.alert_selected = self.alert_selected.saturating_sub(1),
                    KeyCode::Down => {
                        if !self.alerts.is_empty() {
                            self.alert_selected = (self.alert_selected + 1).min(self.alerts.len() - 1);
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(row) = self.alerts.get(self.alert_selected) {
                            action = TuiAction::OpenPair { pair: row.sig.pair.clone(), pool_sol: row.sig.pool_sol };
                        }
                    }
                    // Toggle: the operator's own record of "I bought this",
                    // never inferred. Pressing it again clears the timer, in
                    // case of a misplaced key or the trade closing out.
                    KeyCode::Char('b') => {
                        let now = now_ms();
                        if let Some(row) = self.alerts.get_mut(self.alert_selected) {
                            row.bought_at_ms = match row.bought_at_ms {
                                Some(bought_at) => {
                                    let in_trade_s = ((now - bought_at).max(0)) / 1000;
                                    action = TuiAction::ClearBought {
                                        pair: row.sig.pair.clone(),
                                        last_pnl_pct: row.live_pnl_pct,
                                        in_trade_s,
                                        at_ms: now,
                                    };
                                    row.live_pnl_pct = None;
                                    row.sell_alert_rung = false;
                                    None
                                }
                                None => {
                                    action = TuiAction::MarkBought {
                                        pair: row.sig.pair.clone(),
                                        pool_sol: row.sig.pool_sol,
                                        flow_skew_sol: row.sig.flow_skew_sol,
                                        top_holder_dump_pct: row.sig.top_holder_dump_pct,
                                        at_ms: now,
                                    };
                                    Some(now)
                                }
                            };
                        }
                    }
                    _ => {}
                },
                Event::Mouse(m) if matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) => {
                    if let Some(idx) = self.hit_test_alert(term_area, m.row) {
                        self.alert_selected = idx;
                        if let Some(row) = self.alerts.get(idx) {
                            action = TuiAction::OpenPair { pair: row.sig.pair.clone(), pool_sol: row.sig.pool_sol };
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(action)
    }

    /// Best-effort: assumes every alert renders at exactly
    /// [`RICH_ITEM_LINES`] (the highlighted one, always first) or
    /// [`COMPACT_ITEM_LINES`] (every other) — see `render_alerts`. Terminal
    /// mouse reporting itself is inconsistent across emulators (Terminal.app
    /// especially), which is why Up/Down + Enter is the reliable path and
    /// this is a bonus, not the primary control.
    fn hit_test_alert(&self, term_area: Rect, row: u16) -> Option<usize> {
        if self.alerts.is_empty() {
            return None;
        }
        let area = compute_layout(term_area)[3];
        if area.height < 2 {
            return None;
        }
        let inner_top = area.y + 1; // top border
        let inner_bottom = area.y + area.height.saturating_sub(1); // bottom border
        if row < inner_top || row >= inner_bottom {
            return None;
        }
        let offset = row - inner_top;
        if offset < RICH_ITEM_LINES {
            return Some(self.alert_selected);
        }
        let after = offset - RICH_ITEM_LINES;
        let idx = self.alert_selected + 1 + (after / COMPACT_ITEM_LINES) as usize;
        (idx < self.alerts.len()).then_some(idx)
    }

    /// Redraws if [`DRAW_INTERVAL`] has passed since the last draw. Cheap to
    /// call every loop iteration; the interval check makes that free.
    pub fn maybe_draw(&mut self) -> io::Result<()> {
        if self.last_draw.elapsed() < DRAW_INTERVAL {
            return Ok(());
        }
        self.last_draw = Instant::now();
        let status = &self.status;
        let pairs = &self.pairs;
        let alerts = &self.alerts;
        let selected = self.alert_selected;
        let nav_enabled = self.nav_enabled;
        let note = self.last_note.as_ref().filter(|(t, _)| t.elapsed() < Duration::from_secs(6)).map(|(_, m)| m.as_str());
        self.terminal.draw(|f| render(f.area(), f.buffer_mut(), status, pairs, alerts, selected, nav_enabled, note))?;
        Ok(())
    }

    /// Give the screen back for the recorder's ordinary scrolling println
    /// output — used around a reconnect, which prints its own status lines.
    pub fn suspend(&mut self) -> io::Result<()> {
        execute!(self.terminal.backend_mut(), DisableMouseCapture, LeaveAlternateScreen)?;
        disable_raw_mode()
    }

    /// Reclaim the screen after [`suspend`](Self::suspend).
    pub fn resume(&mut self) -> io::Result<()> {
        enable_raw_mode()?;
        execute!(self.terminal.backend_mut(), EnterAlternateScreen, EnableMouseCapture)?;
        self.terminal.clear()
    }
}

impl Drop for SignalTui {
    fn drop(&mut self) {
        let _ = execute!(self.terminal.backend_mut(), DisableMouseCapture, LeaveAlternateScreen);
        let _ = disable_raw_mode();
    }
}

/// So a panic inside the frame loop (elsewhere in the recorder, not
/// necessarily this file) restores the terminal before printing the
/// backtrace, instead of leaving the operator's shell in raw mode forever.
fn install_panic_restore() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
        let _ = disable_raw_mode();
        previous(info);
    }));
}

/// `AXIOM_PAIR_URL_TEMPLATE`, if set and it actually has a `{pair}`
/// placeholder to substitute into. Never a guessed default — see the module
/// doc for why.
fn pair_url_template() -> Option<String> {
    std::env::var("AXIOM_PAIR_URL_TEMPLATE").ok().filter(|t| t.contains("{pair}"))
}

/// Navigates the bot's EXISTING Axiom tab to a pair's page over the same CDP
/// connection the price-poller already uses. Opens no new tab, fills no
/// field, clicks nothing on the page itself — changing the URL is the whole
/// effect. Returns an explanatory error rather than acting on a guess when
/// the template is missing or the tab cannot be found.
pub async fn navigate_to_pair(chrome_port: u16, pair: &str) -> Result<(), String> {
    let template = pair_url_template()
        .ok_or_else(|| "AXIOM_PAIR_URL_TEMPLATE is not set in .env (needs a {pair} placeholder)".to_string())?;
    let url = template.replace("{pair}", pair);
    let ws = crate::browser::chrome::axiom_page_ws(chrome_port)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no axiom.trade tab in the bot's Chrome window".to_string())?;
    crate::browser::chrome::cdp_call(&ws, "Page.navigate", serde_json::json!({ "url": url }))
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// The preset slot dedicated to this tool's writes. Axiom keeps three saved
/// presets; whichever is selected when a write happens is the one that gets
/// overwritten, so this tool always switches to its own slot first rather
/// than touching whatever the operator last had selected manually. Presets 1
/// and 2 are never touched by this program.
const MANAGED_PRESET_LABEL: &str = "PRESET 3";

/// Writes the same heuristic tiers as [`advisory_line`] into the slippage,
/// priority and bribe fields of [`MANAGED_PRESET_LABEL`], and the two
/// take-profit tiers of the "Advanced Trading Strategy" panel if it's open.
/// Verified 2026-09-21 against the operator's real page: slippage/priority/
/// bribe each sit in their own `div.group` container alongside a unique
/// label (`SLIPPAGE`, `PRIORITY`, `BRIBE`); the two TP tiers are the only
/// inputs on the page with placeholder `"+0"`, in order. A plain
/// `el.value = x` is invisible to React's controlled-input state, so this
/// uses the native setter and dispatches `input`/`change` the same way a
/// real keystroke would, confirmed by reading the value back afterward.
///
/// Also opens the settings panel itself if it isn't already open (clicking
/// the `ri-list-settings-line` icon — verified against the operator's real
/// page; only clicked when the panel is confirmed NOT already open, since
/// it's a toggle and clicking it while open would close it), then selects
/// [`MANAGED_PRESET_LABEL`]. Both are best-effort: their outcome is reported
/// (`opened_settings`, `selected_preset`) but a failure there doesn't stop
/// the attempt to find and write the fields.
///
/// The take-profit values come from `MOCK_PARTIAL_PROFIT_PCT` — the same
/// number already shown in the alert's advisory line, split into two tiers
/// (1x and 2x) rather than a separately invented pair. This is Axiom's OWN
/// order-execution feature: setting these numbers is the same category of
/// action as setting slippage, not new custom sell logic run by this
/// program. The per-tier SELL AMOUNT split (currently 50/50 on the operator's
/// account) is left untouched — there is no basis here for a better split.
///
/// Slippage is an absolute, clearly-bounded percentage (10/15/20 by pool
/// depth) since that range is safe regardless of precision. Priority and
/// bribe are multiples of whatever is ALREADY in the field rather than an
/// invented absolute SOL amount — this repo has no measured basis for what
/// an absolute priority fee should be, only for how contested a thin pool
/// tends to be.
pub async fn write_suggested_presets(chrome_port: u16, pool_sol: f64) -> Result<String, String> {
    let slippage_pct = if pool_sol < 75.0 {
        20.0
    } else if pool_sol < 150.0 {
        15.0
    } else {
        10.0
    };
    let factor = if pool_sol < 75.0 { 1.5 } else { 1.0 };
    let tp1 = MOCK_PARTIAL_PROFIT_PCT;
    let tp2 = MOCK_PARTIAL_PROFIT_PCT * 2.0;

    let ws = crate::browser::chrome::axiom_page_ws(chrome_port)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no axiom.trade tab in the bot's Chrome window".to_string())?;

    let expression = format!(
        r#"(async () => {{
            const wait = (ms) => new Promise(r => setTimeout(r, ms));
            const groups = () => Array.from(document.querySelectorAll('div.group'));
            const panelOpen = () => groups().some(el => el.textContent.includes('SLIPPAGE'));
            const clickLeafText = (text) => {{
                const el = Array.from(document.querySelectorAll('span,div,button'))
                    .find(e => e.children.length === 0 && e.textContent.trim() === text);
                if (!el) return false;
                (el.closest('button') || el).click();
                return true;
            }};

            let openedSettings = false;
            if (!panelOpen()) {{
                const icon = document.querySelector('i.ri-list-settings-line');
                if (icon) {{
                    (icon.closest('button') || icon).click();
                    openedSettings = true;
                    await wait(500);
                }}
            }}
            const selectedPreset = clickLeafText({preset_label});
            if (selectedPreset) await wait(400);

            const byLabel = (label) => {{
                const g = groups().find(el => el.textContent.includes(label));
                return g ? g.querySelector('input') : null;
            }};
            const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
            const apply = (el, value) => {{
                if (!el) return null;
                setter.call(el, String(value));
                el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                el.blur();
                return {{ after: el.value }};
            }};

            const slippage = byLabel('SLIPPAGE');
            const priority = byLabel('PRIORITY');
            const bribe = byLabel('BRIBE');
            const priorityBefore = priority ? (parseFloat(priority.value) || 0) : 0;
            const bribeBefore = bribe ? (parseFloat(bribe.value) || 0) : 0;
            const tpInputs = Array.from(document.querySelectorAll('input[placeholder="+0"]'));

            const result = {{
                openedSettings, selectedPreset,
                slippage: apply(slippage, {slippage_pct}),
                priority: apply(priority, (priorityBefore * {factor}).toFixed(6)),
                bribe: apply(bribe, (bribeBefore * {factor}).toFixed(6)),
                tp1: apply(tpInputs[0], '+{tp1}'),
                tp2: apply(tpInputs[1], '+{tp2}'),
            }};

            // Leave the page the way it was found: only close the panel back
            // up if THIS call is the one that opened it.
            if (openedSettings) {{
                const icon = document.querySelector('i.ri-list-settings-line');
                if (icon) (icon.closest('button') || icon).click();
            }}
            return result;
        }})()"#,
        preset_label = serde_json::to_string(MANAGED_PRESET_LABEL).unwrap(),
    );

    let reply = crate::browser::chrome::cdp_call(&ws, "Runtime.evaluate", serde_json::json!({
        "expression": expression,
        "returnByValue": true,
        "awaitPromise": true
    }))
    .await
    .map_err(|e| e.to_string())?;

    let value = reply.pointer("/result/value").ok_or_else(|| {
        reply.pointer("/exceptionDetails/text").and_then(|v| v.as_str()).unwrap_or("no value returned from the page").to_string()
    })?;

    let read = |name: &str| value.get(name).and_then(|v| v.as_object()).and_then(|o| o.get("after")).and_then(|v| v.as_str()).map(str::to_string);
    let read_bool = |name: &str| value.get(name).and_then(|v| v.as_bool()).unwrap_or(false);

    let mut applied = Vec::new();
    let mut missing = Vec::new();
    for name in ["slippage", "priority", "bribe"] {
        match read(name) {
            Some(after) => applied.push(format!("{name}={after}")),
            None => missing.push(name),
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "could not find: {} even after trying to open {} and select {MANAGED_PRESET_LABEL} ({}) (opened {} ok)",
            missing.join(", "),
            if read_bool("openedSettings") { "the settings panel" } else { "(settings panel already open)" },
            if read_bool("selectedPreset") { "preset click ok" } else { "preset click failed" },
            if applied.is_empty() { "none".to_string() } else { applied.join(", ") }
        ));
    }

    let tp_summary = match (read("tp1"), read("tp2")) {
        (Some(a), Some(b)) => format!(", TP tiers {a}/{b} (amounts untouched)"),
        _ => ", TP tiers skipped (Advanced Trading Strategy panel not open)".to_string(),
    };
    Ok(format!(
        "{MANAGED_PRESET_LABEL} heuristic ({}), pool_sol {pool_sol:.0}: {}{tp_summary}",
        if factor > 1.0 { "thin pool" } else { "normal" },
        applied.join(", ")
    ))
}

/// Current SOL balance shown in the wallet button in Axiom's top nav —
/// verified 2026-09-21 against the operator's real page: the balance is the
/// `<span>` immediately after `<img alt="SOL">` inside that button. Read-only.
pub async fn read_wallet_balance_sol(chrome_port: u16) -> Result<f64, String> {
    let ws = crate::browser::chrome::axiom_page_ws(chrome_port)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no axiom.trade tab in the bot's Chrome window".to_string())?;

    let expression = r#"(() => {
        const img = document.querySelector('img[alt="SOL"]');
        const span = img ? img.parentElement.querySelector('span') : null;
        return span ? span.textContent.trim() : null;
    })()"#;

    let reply = crate::browser::chrome::cdp_call(&ws, "Runtime.evaluate", serde_json::json!({
        "expression": expression,
        "returnByValue": true
    }))
    .await
    .map_err(|e| e.to_string())?;

    let text = reply
        .pointer("/result/value")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "SOL balance not found on the page (wallet button not rendered?)".to_string())?;
    text.parse::<f64>().map_err(|_| format!("could not parse balance {text:?}"))
}

/// Axiom's own PnL for whatever pair's page is currently open — not
/// estimated from tape prices. Verified 2026-09-21: the "PnL" label sits in
/// its own column alongside Bought/Sold/Holding, and its own SOL-denominated
/// reading matches `{sign}{sol} ({sign}{pct}%)`, e.g. `"+0 (+0%)"`. Read-only.
pub struct PositionPnl {
    pub pnl_sol: f64,
    pub pnl_pct: f64,
}

fn parse_pnl(text: &str) -> Option<PositionPnl> {
    let (sol_part, rest) = text.split_once('(')?;
    let pct_part = rest.trim_end_matches(')').trim_end_matches('%');
    Some(PositionPnl { pnl_sol: sol_part.trim().parse().ok()?, pnl_pct: pct_part.trim().parse().ok()? })
}

pub async fn read_position_pnl(chrome_port: u16) -> Result<PositionPnl, String> {
    let ws = crate::browser::chrome::axiom_page_ws(chrome_port)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "no axiom.trade tab in the bot's Chrome window".to_string())?;

    let expression = r#"(() => {
        const label = Array.from(document.querySelectorAll('span')).find(e => e.textContent.trim() === 'PnL');
        if (!label) return null;
        const container = label.closest('div').parentElement;
        const spans = Array.from(container.querySelectorAll('span')).filter(s => /\(.*%\)/.test(s.textContent));
        return spans.length > 0 ? spans[0].textContent.trim() : null;
    })()"#;

    let reply = crate::browser::chrome::cdp_call(&ws, "Runtime.evaluate", serde_json::json!({
        "expression": expression,
        "returnByValue": true
    }))
    .await
    .map_err(|e| e.to_string())?;

    let text = reply
        .pointer("/result/value")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "PnL row not found (is a token page open?)".to_string())?;
    parse_pnl(text).ok_or_else(|| format!("could not parse PnL text {text:?}"))
}

fn pass_style(pass: bool) -> Style {
    if pass {
        Style::default().fg(Color::Green)
    } else {
        Style::default().fg(Color::Red)
    }
}

/// Shared between drawing and mouse hit-testing so the two can never drift
/// apart about where the alerts panel actually is.
fn compute_layout(area: Rect) -> std::rc::Rc<[Rect]> {
    Layout::vertical([
        Constraint::Length(3), // status
        Constraint::Length(1), // thresholds reminder
        Constraint::Min(6),    // active pairs table
        Constraint::Min(8),    // alerts
        Constraint::Length(1), // footer
    ])
    .split(area)
}

#[allow(clippy::too_many_arguments)]
fn render(
    area: Rect,
    buf: &mut ratatui::buffer::Buffer,
    status: &Option<StatusLine>,
    pairs: &[PairSnapshot],
    alerts: &VecDeque<AlertRow>,
    selected: usize,
    nav_enabled: bool,
    note: Option<&str>,
) {
    let rows = compute_layout(area);
    render_status(rows[0], buf, status);
    render_thresholds(rows[1], buf);
    render_pairs(rows[2], buf, pairs);
    render_alerts(rows[3], buf, alerts, selected, nav_enabled);
    render_footer(rows[4], buf, note);
}

fn render_status(area: Rect, buf: &mut ratatui::buffer::Buffer, status: &Option<StatusLine>) {
    let text = match status {
        Some(s) => format!(
            "journal {}  |  {}s uptime  |  {} frames ({:.1}/s)  |  pairs {}/{} active, {} joined, {} retired  |  {} price checks",
            s.journal_path, s.uptime_secs, s.total_frames, s.frames_per_sec, s.pairs_active, s.pairs_capacity, s.pairs_joined, s.pairs_retired, s.price_checks
        ),
        None => "starting…".to_string(),
    };
    Paragraph::new(text)
        .block(Block::default().borders(Borders::ALL).title(" recorder — READ ONLY, places no orders "))
        .render(area, buf);
}

fn render_thresholds(area: Rect, buf: &mut ratatui::buffer::Buffer) {
    let line = format!(
        " SIGNAL MODE — pool_sol > {MIN_POOL_SOL:.0}   flow_skew <= {MAX_FLOW_SKEW_SOL:.0}   top_holder_dump < {:.0}%   (print/navigate only — never places an order or fills a form)",
        MAX_TOP_HOLDER_DUMP * 100.0
    );
    Paragraph::new(line).style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)).render(area, buf);
}

fn render_pairs(area: Rect, buf: &mut ratatui::buffer::Buffer, pairs: &[PairSnapshot]) {
    let mut sorted: Vec<&PairSnapshot> = pairs.iter().collect();
    sorted.sort_by(|a, b| b.last_seen_ms.cmp(&a.last_seen_ms));

    let header = Row::new(vec!["pair", "pool_sol", "flow_skew", "top_holder_dump", ""]).style(Style::default().add_modifier(Modifier::BOLD));
    let rows = sorted.into_iter().map(|p| {
        let all_pass = p.pool_pass && p.flow_pass && p.dump_pass;
        Row::new(vec![
            Cell::from(p.pair.clone()),
            Cell::from(format!("{:.2}", p.pool_sol)).style(pass_style(p.pool_pass)),
            Cell::from(format!("{:.3}", p.flow_skew_sol)).style(pass_style(p.flow_pass)),
            Cell::from(format!("{:.2}%", p.top_holder_dump_pct)).style(pass_style(p.dump_pass)),
            Cell::from(if all_pass { "QUALIFIES" } else { "" }).style(Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
        ])
    });
    let widths = [Constraint::Length(46), Constraint::Length(12), Constraint::Length(12), Constraint::Length(17), Constraint::Length(10)];
    Table::new(rows, widths)
        .header(header)
        .block(Block::default().borders(Borders::ALL).title(format!(" active pairs ({}) ", pairs.len())))
        .render(area, buf);
}

/// Rule-of-thumb advisory text for the highlighted alert — NOT backtested.
/// The only measured quantity here is the price impact of the mock clip
/// against this pool's own current reserve (`round_trip_price_impact`,
/// already verified elsewhere in `tape::decode`); at a 0.05 SOL clip against
/// a >50 SOL pool it is always small, so slippage tolerance here is really
/// about protecting against price movement between submit and confirm, not
/// this clip's own footprint. Priority/MEV tiers are a plain pool-depth
/// heuristic with no tape evidence behind the specific thresholds.
/// Compact label:value tags, not sentences — same style as the `pool_sol
/// flow_skew top_holder_dump` detail line. Values are heuristic (see the doc
/// on `write_suggested_presets`), not backtested; that status is stated
/// once, in the HEURISTIC tag, not repeated in prose per field.
fn advisory_line(sig: &SandboxSignal) -> String {
    let impact_pct = round_trip_price_impact(SANDBOX_CLIP_SOL, sig.pool_sol).unwrap_or(0.0) * 100.0;
    let (priority, mev) = if sig.pool_sol < 75.0 {
        ("high", "secure")
    } else if sig.pool_sol < 150.0 {
        ("high", "reduced")
    } else {
        ("medium", "reduced")
    };
    format!("HEURISTIC  impact {impact_pct:.3}%  slippage 10-20%  priority {priority}  mev {mev}")
}

fn strategy_read(sig: &SandboxSignal) -> String {
    let flow = if sig.flow_skew_sol < -5.0 {
        "heavy-sell"
    } else if sig.flow_skew_sol < -1.0 {
        "net-sell"
    } else {
        "balanced"
    };
    let holder = if sig.top_holder_dump_pct < 1.0 { "low-risk" } else { "watch" };
    format!("FLOW {flow}  HOLDER {holder} ({:.2}%)", sig.top_holder_dump_pct)
}

fn render_alerts(area: Rect, buf: &mut ratatui::buffer::Buffer, alerts: &VecDeque<AlertRow>, selected: usize, nav_enabled: bool) {
    let now = now_ms();
    let items: Vec<ListItem> = alerts
        .iter()
        .enumerate()
        .skip(selected)
        .map(|(idx, a)| {
            let elapsed_s = ((now - a.recv_ms).max(0)) / 1000;
            let is_selected = idx == selected;
            let is_bought = a.bought_at_ms.is_some();
            let marker = if is_selected { "> " } else { "  " };
            let pair_style = if is_selected {
                Style::default().fg(Color::Black).bg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else if is_bought {
                Style::default().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Black).bg(Color::Green).add_modifier(Modifier::BOLD)
            };
            let head = Line::from(vec![
                Span::styled(format!("{marker}{elapsed_s}s ago  "), Style::default().fg(Color::DarkGray)),
                Span::styled(a.sig.pair.clone(), pair_style),
            ]);
            let detail = Line::from(format!(
                "     pool_sol {:.2}   flow_skew {:.3}   top_holder_dump {:.2}%",
                a.sig.pool_sol, a.sig.flow_skew_sol, a.sig.top_holder_dump_pct
            ));
            if !is_selected {
                return ListItem::new(vec![head, detail]);
            }
            let advisory = Line::from(format!("     {}", advisory_line(&a.sig)));
            let read = Line::from(format!("     {}", strategy_read(&a.sig)));
            let action = if nav_enabled {
                Line::from(Span::styled("     [Enter] OPEN + ADJUST PRESETS", Style::default().fg(Color::Cyan)))
            } else {
                Line::from(Span::styled(
                    "     [Enter] DISABLED — set AXIOM_PAIR_URL_TEMPLATE",
                    Style::default().fg(Color::DarkGray),
                ))
            };
            // Always rendered (both branches), so the selected item's total
            // line count stays fixed at RICH_ITEM_LINES for hit-testing.
            // This is an honest stopwatch the OPERATOR starts by pressing
            // `b` after actually buying — nothing here infers a fill.
            let position = match a.bought_at_ms {
                Some(bought_at) => {
                    let in_trade_s = ((now - bought_at).max(0)) / 1000;
                    let pnl_part = match a.live_pnl_pct {
                        Some(pct) => format!("PNL {pct:+.1}%"),
                        None => "PNL --".to_string(),
                    };
                    let tag = if a.sell_alert_rung { "SELL ALERT" } else { "IN TRADE" };
                    let text = format!(
                        "     {tag}  {in_trade_s}s  {pnl_part}  TARGETS {MOCK_HARD_STOP_PCT:.0}%/+{MOCK_PARTIAL_PROFIT_PCT:.0}%  [b] clear"
                    );
                    let style = if a.sell_alert_rung {
                        Style::default().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD | Modifier::RAPID_BLINK)
                    } else {
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                    };
                    Line::from(Span::styled(text, style))
                }
                None => Line::from(Span::styled("     [b] MARK BOUGHT", Style::default().fg(Color::DarkGray))),
            };
            ListItem::new(vec![head, detail, advisory, read, action, position])
        })
        .collect();
    List::new(items)
        .block(Block::default().borders(Borders::ALL).title(format!(
            " SNIPER ALERTS — {} highlighted, mock clip {:.2}/{:.1} SOL, manual entry only ({}) ",
            "▶",
            SANDBOX_CLIP_SOL,
            SANDBOX_WALLET_SOL,
            alerts.len()
        )))
        .render(area, buf);
}

fn render_footer(area: Rect, buf: &mut ratatui::buffer::Buffer, note: Option<&str>) {
    let text = match note {
        Some(n) => format!(" {n}"),
        None => " [q/Esc/Ctrl-C] quit, flushes first   [↑/↓] select   [Enter] open+adjust presets   [b] mark bought/clear timer".to_string(),
    };
    Paragraph::new(text).style(Style::default().fg(Color::DarkGray)).render(area, buf);
}
