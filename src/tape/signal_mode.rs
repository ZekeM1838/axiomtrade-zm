//! `--signal-mode`: a passive, print-only sandbox scanner bolted onto the
//! recorder's live stream.
//!
//! # Isolation
//!
//! This is not the Phase 0 gate and does not touch it. It imports only two
//! pure, already-verified read functions — [`super::decode::decode_frame`]
//! and [`super::holders::profile`] — against frames the recorder already
//! classifies. It writes nothing to the journal beyond what the recorder
//! already records, sends nothing to the socket, and has no path to
//! `strategy::gate`, `tape::sim`, or an order. Toggled by a flag that
//! defaults off; with it off, this module is never called.
//!
//! # What it checks
//!
//! Four boundaries tighter than the production gate (`strategy::gate`),
//! picked as a manual, parallel sandbox — not a replacement for the sweep:
//!   1. `pool_sol > 50` — well above the gate's own 20 SOL floor, to keep
//!      impact on a 0.05 SOL clip negligible.
//!   2. `flow_skew <= 0` — `net_flow_5m_sol` (buy SOL minus sell SOL over the
//!      last 5 minutes), the same quantity TODOS #9c measured: buy-skewed
//!      flow was the worst cell on the tape, not the best.
//!   3. `top_holder_dump < 5%` — the price impact if the single largest
//!      holder dumped now (`tape::holders`), a lower bound since it only sees
//!      supply that traded while the recorder was watching.
//!   4. Clip / exits are mock display only: a 0.05 SOL clip against a fixed
//!      0.6 SOL sandbox wallet, and a -10% / +30% hard-stop / partial-profit
//!      pair. Nothing here sizes, checks a balance, or places an order.

use super::decode::{decode_frame, Side, Trade};
use super::holders::{self, BUNDLE_WINDOW_MS};
use super::RoomKind;
use serde_json::Value;
use std::collections::HashMap;

pub const SANDBOX_CLIP_SOL: f64 = 0.05;
pub const SANDBOX_WALLET_SOL: f64 = 0.6;
pub const MOCK_HARD_STOP_PCT: f64 = -10.0;
pub const MOCK_PARTIAL_PROFIT_PCT: f64 = 30.0;

pub const MIN_POOL_SOL: f64 = 50.0;
pub const MAX_FLOW_SKEW_SOL: f64 = 0.0;
pub const MAX_TOP_HOLDER_DUMP: f64 = 0.05;

/// Same window `learn::features` uses for `net_flow_5m_sol` — kept in sync by
/// eye, not by importing `learn` (that module reads recorded tape, not a live
/// stream, and pulling it in here would blur the boundary this file exists to
/// keep clean).
const FLOW_WINDOW_MS: i64 = 5 * 60_000;

/// Minimum gap between two fires on the SAME pair. Without this, a metric
/// sitting right at its boundary (e.g. `top_holder_dump` ticking 4.99% /
/// 5.01% as new trades land) re-arms and re-fires within seconds — observed
/// live on 2026-09-21, two fires on one pair 15 seconds apart. The edge
/// trigger alone only guards against firing on every trade while comfortably
/// inside the boundaries; it does nothing for a value oscillating across the
/// line itself.
const FIRE_COOLDOWN_MS: i64 = 60_000;

/// A pair is dropped from history after this many minutes without a print —
/// matches the recorder's own `PAIR_IDLE`, so this map never outgrows what
/// the recorder itself is still tracking.
const PAIR_IDLE_MS: i64 = 180_000;

/// Trades kept per pair. Generous relative to what a pair sees in 3 minutes;
/// only ever bounds memory, never the window the checks look at.
const MAX_KEPT_TRADES: usize = 4_000;

/// The last computed reading for a pair, cached so a TUI redraw (many times a
/// second) never has to re-run `holders::profile` itself — `on_frame` already
/// computed it for the fire decision.
#[derive(Debug, Clone, Copy)]
struct Metrics {
    pool_sol: f64,
    flow_skew_sol: f64,
    top_holder_dump_pct: f64,
    pool_pass: bool,
    flow_pass: bool,
    dump_pass: bool,
}

#[derive(Default)]
struct PairWindow {
    trades: Vec<(i64, Trade)>,
    last_seen_ms: i64,
    /// Edge-triggered: fires again only after the pair stops qualifying and
    /// then re-qualifies, so a pair sitting inside the boundaries does not
    /// re-print on every following trade. Starts `true`: a pair whose very
    /// first recorded trade already qualifies must be able to fire, not be
    /// treated as though it had already fired.
    armed: bool,
    /// When this pair last fired, for [`FIRE_COOLDOWN_MS`].
    last_fired_ms: Option<i64>,
    last_metrics: Option<Metrics>,
}

#[derive(Default)]
pub struct SignalScanner {
    pairs: HashMap<String, PairWindow>,
}

pub struct SandboxSignal {
    pub pair: String,
    pub pool_sol: f64,
    pub flow_skew_sol: f64,
    pub top_holder_dump_pct: f64,
}

/// A tracked pair's latest reading, for a display layer (e.g. the TUI) to
/// render without touching `tape::decode` or `tape::holders` itself.
pub struct PairSnapshot {
    pub pair: String,
    pub pool_sol: f64,
    pub flow_skew_sol: f64,
    pub top_holder_dump_pct: f64,
    pub pool_pass: bool,
    pub flow_pass: bool,
    pub dump_pass: bool,
    pub last_seen_ms: i64,
}

impl SignalScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one already-classified frame. `None` unless `pair` just crossed
    /// into passing every boundary this instant, and has not fired within
    /// the last [`FIRE_COOLDOWN_MS`].
    pub fn on_frame(&mut self, kind: &RoomKind, pair: &str, content: &Value, recv_ms: i64) -> Option<SandboxSignal> {
        if *kind != RoomKind::Trade {
            return None;
        }
        let decoded = decode_frame(kind, content).ok()?;
        if decoded.trades.is_empty() {
            return None;
        }

        self.evict_idle(recv_ms);

        let win = self.pairs.entry(pair.to_string()).or_insert_with(|| PairWindow { armed: true, ..Default::default() });
        win.last_seen_ms = recv_ms;
        for t in decoded.trades {
            win.trades.push((recv_ms, t));
        }
        if win.trades.len() > MAX_KEPT_TRADES {
            let cut = win.trades.len() - MAX_KEPT_TRADES;
            win.trades.drain(0..cut);
        }

        let pool_sol = win.trades.last().map(|(_, t)| t.pool_sol_reserve)?;
        let lo = win.trades.partition_point(|(r, _)| *r < recv_ms - FLOW_WINDOW_MS);
        let w5 = &win.trades[lo..];
        let vol: f64 = w5.iter().map(|(_, t)| t.size_sol).sum();
        let buy_vol: f64 = w5.iter().filter(|(_, t)| t.side == Side::Buy).map(|(_, t)| t.size_sol).sum();
        let flow_skew_sol = 2.0 * buy_vol - vol; // buy SOL minus sell SOL, net_flow_5m_sol

        let holder = holders::profile(&win.trades, recv_ms, BUNDLE_WINDOW_MS);
        let top_holder_dump_pct = holder.top_holder_dump * 100.0;

        let pool_pass = pool_sol > MIN_POOL_SOL;
        let flow_pass = flow_skew_sol <= MAX_FLOW_SKEW_SOL;
        let dump_pass = holder.top_holder_dump < MAX_TOP_HOLDER_DUMP;
        let passes = pool_pass && flow_pass && dump_pass;

        win.last_metrics = Some(Metrics { pool_sol, flow_skew_sol, top_holder_dump_pct, pool_pass, flow_pass, dump_pass });

        if !passes {
            win.armed = true; // clear of the boundaries now; next pass can fire
            return None;
        }
        let cooled_down = win.last_fired_ms.is_none_or(|last| recv_ms - last >= FIRE_COOLDOWN_MS);
        if !win.armed || !cooled_down {
            return None; // already fired for this run, or too soon since the last one
        }
        win.armed = false;
        win.last_fired_ms = Some(recv_ms);
        Some(SandboxSignal { pair: pair.to_string(), pool_sol, flow_skew_sol, top_holder_dump_pct })
    }

    /// Every tracked pair's latest reading, for a display layer to render.
    /// Cheap: reads the cache `on_frame` already filled, computes nothing.
    pub fn snapshot(&self) -> Vec<PairSnapshot> {
        self.pairs
            .iter()
            .filter_map(|(pair, w)| {
                let m = w.last_metrics?;
                Some(PairSnapshot {
                    pair: pair.clone(),
                    pool_sol: m.pool_sol,
                    flow_skew_sol: m.flow_skew_sol,
                    top_holder_dump_pct: m.top_holder_dump_pct,
                    pool_pass: m.pool_pass,
                    flow_pass: m.flow_pass,
                    dump_pass: m.dump_pass,
                    last_seen_ms: w.last_seen_ms,
                })
            })
            .collect()
    }

    fn evict_idle(&mut self, now_ms: i64) {
        self.pairs.retain(|_, w| now_ms - w.last_seen_ms < PAIR_IDLE_MS);
    }

    /// Last known price for a tracked pair, from the tape itself — not a
    /// browser read. `None` if the pair isn't tracked or has no trades.
    pub fn current_price(&self, pair: &str) -> Option<f64> {
        self.pairs.get(pair)?.trades.last().map(|(_, t)| t.price_sol)
    }
}

/// Plain-terminal alert: the fallback when [`super::signal_tui`] cannot take
/// the screen (stdout is not a TTY — piped to a file, a non-interactive CI
/// shell, etc.). Loud and single-purpose: the pair address is the first
/// thing printed, alone on its own line, so it is the easiest thing on the
/// screen to select and paste into Axiom's search — this is a manual-entry
/// aid, not a display of everything the pair is doing.
pub fn print_alert(sig: &SandboxSignal) {
    let bar = "#".repeat(60);
    // BEL: an audible cue for an operator not looking at the terminal.
    print!("\x07");
    println!("\n{bar}");
    println!("  SNIPER ALERT — SANDBOX BOUNDARIES CLEARED");
    println!("{bar}");
    println!("  {}", sig.pair);
    println!("{bar}");
    println!("  pool_sol          {:>10.2} SOL     (> {:.0} required)", sig.pool_sol, MIN_POOL_SOL);
    println!(
        "  flow_skew         {:>10.4} SOL     (<= {:.2}, sell/balanced only)",
        sig.flow_skew_sol, MAX_FLOW_SKEW_SOL
    );
    println!(
        "  top_holder_dump   {:>9.2}%      (< {:.1}% required)",
        sig.top_holder_dump_pct,
        MAX_TOP_HOLDER_DUMP * 100.0
    );
    println!("  ---");
    println!(
        "  mock clip         {:.2} SOL of a {:.1} SOL sandbox wallet — MANUAL ENTRY ONLY, nothing sent",
        SANDBOX_CLIP_SOL, SANDBOX_WALLET_SOL
    );
    println!("  mock exits        hard_stop {:.0}%    partial_profit +{:.0}%", MOCK_HARD_STOP_PCT, MOCK_PARTIAL_PROFIT_PCT);
    println!("{bar}\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const T0: i64 = 1_789_953_000_000;

    /// A single-row live trade frame, as `decode.rs`'s own fixtures shape it.
    fn trade_row(ts: i64, side: i64, size_sol: f64, pool_sol_reserve: f64) -> Value {
        json!([
            format!("sig{ts}"), "WALLET", ts, side,
            1.0e-6, 1.0e-6 * 112.0, size_sol, size_sol * 112.0,
            size_sol / 1.0e-6, pool_sol_reserve, pool_sol_reserve / 1.0e-6, null, 1, 0.00002
        ])
    }

    #[test]
    fn a_non_trade_room_never_fires() {
        let mut s = SignalScanner::new();
        assert!(s.on_frame(&RoomKind::Stats, "P", &json!({}), T0).is_none());
    }

    #[test]
    fn fires_once_when_every_boundary_is_cleared_then_rearms_after_dropping_out() {
        let mut s = SignalScanner::new();
        // Thin pool with a buy-skewed print: fails pool_sol and flow_skew.
        let miss = trade_row(T0, 0, 1.0, 10.0);
        assert!(s.on_frame(&RoomKind::Trade, "P", &miss, T0).is_none());

        // A sell that pushes the pool over 50 SOL and flow net negative.
        let hit = trade_row(T0 + 1_000, 1, 5.0, 60.0);
        let sig = s.on_frame(&RoomKind::Trade, "P", &hit, T0 + 1_000).expect("should clear all boundaries");
        assert_eq!(sig.pair, "P");
        assert!(sig.pool_sol > MIN_POOL_SOL);
        assert!(sig.flow_skew_sol <= 0.0);

        // Still passing on the very next print: must NOT fire again.
        let still = trade_row(T0 + 2_000, 1, 1.0, 61.0);
        assert!(s.on_frame(&RoomKind::Trade, "P", &still, T0 + 2_000).is_none());
    }

    #[test]
    fn a_pair_idle_past_the_recorder_window_is_forgotten() {
        let mut s = SignalScanner::new();
        let hit = trade_row(T0, 1, 5.0, 60.0);
        s.on_frame(&RoomKind::Trade, "P", &hit, T0);
        assert!(s.pairs.contains_key("P"));
        s.evict_idle(T0 + PAIR_IDLE_MS + 1);
        assert!(!s.pairs.contains_key("P"), "an idle pair must not linger forever");
    }

    /// A pair's very FIRST recorded trade already clears every boundary: it
    /// must still fire. `armed` defaulting to `false` made this silently
    /// swallow the first qualifying instant, reading "already fired" for a
    /// pair that had never fired at all.
    #[test]
    fn a_pair_that_qualifies_on_its_first_ever_trade_still_fires() {
        let mut s = SignalScanner::new();
        let hit = trade_row(T0, 1, 5.0, 60.0);
        assert!(s.on_frame(&RoomKind::Trade, "P", &hit, T0).is_some());
    }

    /// Observed live 2026-09-21: `top_holder_dump` ticked 4.60% / 4.67%
    /// (both under the 5% wall) and fired twice 15 seconds apart. A value
    /// bouncing across a boundary must not re-fire inside the cooldown, but
    /// a later, genuine re-qualification still must.
    #[test]
    fn a_boundary_flicker_within_the_cooldown_does_not_refire_but_a_later_one_does() {
        let mut s = SignalScanner::new();
        let miss = trade_row(T0, 0, 1.0, 10.0);
        assert!(s.on_frame(&RoomKind::Trade, "P", &miss, T0).is_none());
        let hit = trade_row(T0 + 1_000, 1, 5.0, 60.0);
        assert!(s.on_frame(&RoomKind::Trade, "P", &hit, T0 + 1_000).is_some());

        // Flicks out (buy-skewed again)...
        let flick_out = trade_row(T0 + 1_500, 0, 5.0, 65.0);
        assert!(s.on_frame(&RoomKind::Trade, "P", &flick_out, T0 + 1_500).is_none());
        // ...and back in, 1 s after the first fire: still inside the cooldown.
        let flick_in = trade_row(T0 + 2_000, 1, 10.0, 70.0);
        assert!(
            s.on_frame(&RoomKind::Trade, "P", &flick_in, T0 + 2_000).is_none(),
            "a re-qualification inside the cooldown must not re-fire"
        );

        // Well past the cooldown, still qualifying: this one must fire.
        let later = trade_row(T0 + FIRE_COOLDOWN_MS + 5_000, 1, 1.0, 71.0);
        assert!(
            s.on_frame(&RoomKind::Trade, "P", &later, T0 + FIRE_COOLDOWN_MS + 5_000).is_some(),
            "a genuine re-qualification after the cooldown must fire"
        );
    }
}
