//! Exits: partial profit and the trailing stop, on top of the risk rails.
//!
//! The payoff shape this serves (design premise 5): **many small capped losses
//! funded by rare large winners.** So losers are cut by the hard stop, and
//! winners are allowed to run — the trailing stop only arms once a position is
//! clearly working, then follows the high up and never down.
//!
//! ```text
//!   mark vs avg cost      what is live
//!   ─────────────────     ──────────────────────────────────────────────
//!   below +25% (ever)     hard stop only (−25%, from the rails)
//!   high reached +25%     trailing stop arms: 15% below the high-water mark,
//!                         never below the hard stop, only ever moves up
//!   +40%                  sell 50% of tokens held, once
//! ```
//!
//! Every forced exit — hard stop, max hold, stale mark, kill switch, no cost
//! basis — comes from [`crate::risk::rails::forced_exits`] and takes priority
//! over anything here. This module adds the strategy's own exits; it does not
//! duplicate the rails.
//!
//! All prices are SOL per whole token, the unit Axiom quotes and the unit
//! `avg_cost_per_token_sol` is in. Never USD: a 15% SOL/USD move alone would
//! trip every trailing stop.
//!
//! Pure logic. It returns what to sell and why; it never places an order.

use crate::journal::PositionState;
use crate::risk::kill::KillState;
use crate::risk::liveness::MarkHealth;
use crate::risk::rails::{forced_exits, hard_stop_price, ForcedExit, PositionView, RiskParams};
use serde_json::json;

// ── Parameters ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct ExitParams {
    /// `0.40` == take partial profit at +40% over average cost.
    pub partial_trigger: f64,
    /// `0.50` == sell half of the tokens held.
    pub partial_fraction: f64,
    /// `0.25` == the trailing stop arms once the high reaches +25%.
    pub trail_activation: f64,
    /// `0.15` == the trailing stop sits 15% below the high-water mark.
    pub trail_distance: f64,
    /// A partial that would leave less than this (at the current mark) sells
    /// everything instead: the remainder's own exit costs a fixed ~0.0101 SOL
    /// (platform fixed fee + priority fee + Jito tip), so a tiny remainder is
    /// mostly fees. **NEW provisional**, not in the design; never binds at the
    /// 0.25 clip, where the remainder at +40% is ~0.18 SOL.
    pub min_remainder_lamports: u64,
}

impl Default for ExitParams {
    fn default() -> Self {
        Self {
            partial_trigger: 0.40,
            partial_fraction: 0.50,
            trail_activation: 0.25,
            trail_distance: 0.15,
            min_remainder_lamports: 50_000_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ExitParamError {
    #[error("{key}={value:?} is not a number. Refusing to guess an exit parameter.")]
    NotANumber { key: &'static str, value: String },
    #[error("{key}={value} is out of range: {why}")]
    OutOfRange { key: &'static str, value: String, why: &'static str },
}

impl ExitParams {
    pub fn from_env() -> Result<Self, ExitParamError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// `PARTIAL_PROFIT_PCT`, `PARTIAL_SELL_PCT`, `TRAIL_ACTIVATION_PCT`,
    /// `TRAIL_DISTANCE_PCT`. Missing keys take the design defaults; a
    /// malformed or out-of-range value is an error, never a silent default.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ExitParamError> {
        let pct = |key: &'static str| -> Result<Option<f64>, ExitParamError> {
            match get(key).map(|v| v.trim().trim_matches('"').to_string()).filter(|v| !v.is_empty()) {
                None => Ok(None),
                Some(v) => match v.parse::<f64>() {
                    Ok(x) if x.is_finite() => Ok(Some(x / 100.0)),
                    _ => Err(ExitParamError::NotANumber { key, value: v }),
                },
            }
        };
        let d = Self::default();
        let p = Self {
            partial_trigger: pct("PARTIAL_PROFIT_PCT")?.unwrap_or(d.partial_trigger),
            partial_fraction: pct("PARTIAL_SELL_PCT")?.unwrap_or(d.partial_fraction),
            trail_activation: pct("TRAIL_ACTIVATION_PCT")?.unwrap_or(d.trail_activation),
            trail_distance: pct("TRAIL_DISTANCE_PCT")?.unwrap_or(d.trail_distance),
            min_remainder_lamports: d.min_remainder_lamports,
        };
        p.validate()?;
        Ok(p)
    }

    pub fn validate(&self) -> Result<(), ExitParamError> {
        let bad = |key, v: f64, why| Err(ExitParamError::OutOfRange { key, value: format!("{}", v * 100.0), why });
        if !(self.partial_trigger > 0.0) {
            return bad("PARTIAL_PROFIT_PCT", self.partial_trigger, "must be > 0");
        }
        if !(self.partial_fraction > 0.0 && self.partial_fraction < 1.0) {
            return bad("PARTIAL_SELL_PCT", self.partial_fraction, "must be in (0, 100); 100 is a full exit, not a partial");
        }
        if !(self.trail_activation > 0.0) {
            return bad("TRAIL_ACTIVATION_PCT", self.trail_activation, "must be > 0");
        }
        if !(self.trail_distance > 0.0 && self.trail_distance <= 0.5) {
            return bad("TRAIL_DISTANCE_PCT", self.trail_distance, "must be in (0, 50]");
        }
        Ok(())
    }
}

// ── State ───────────────────────────────────────────────────────────────────

/// What the exit engine remembers about one position between marks.
///
/// Excursions are measured on the mark against average cost, gross of exit
/// costs, in basis points — the `max_favorable_excursion` / `max_drawdown`
/// fields the learning layer reads ("max profit during trade, max drawdown").
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExitState {
    /// Best fresh mark seen while open. Stale marks never move it.
    pub high_water_mark_sol: Option<f64>,
    /// Peak unrealized gain, bps of average cost.
    pub mfe_bps: Option<i64>,
    /// Worst unrealized loss, bps of average cost (negative when underwater).
    pub mae_bps: Option<i64>,
    pub trail_active: bool,
    pub partial_taken: bool,
    /// The effective stop last reported, so moves can be traced.
    pub last_stop_sol: Option<f64>,
}

impl ExitState {
    /// The partial sell was **certainly** not sent (refused before the
    /// browser acted). Re-arms the trigger. If there is any doubt the sell
    /// went out, do not call this: the chain reconciliation decides.
    pub fn rearm_partial(&mut self) {
        self.partial_taken = false;
    }
}

/// What the exit engine needs to know about one held position.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldPosition {
    pub state: PositionState,
    /// SOL per whole token, entry fees included. `None` when unknown.
    pub avg_cost_per_token_sol: Option<f64>,
    /// Raw token units, as the chain reports them.
    pub tokens_held: u64,
    pub decimals: u8,
    pub opened_ms: i64,
    /// A sell is already waiting for the chain. Never send a second one: two
    /// sells in flight is the duplicate-order bug on the exit leg.
    pub exit_pending: bool,
    /// The pool reported liquidity pulled. Forces a full exit via the rails.
    pub liquidity_removed: bool,
}

impl HeldPosition {
    fn view(&self) -> PositionView {
        PositionView {
            state: self.state,
            avg_cost_per_token_sol: self.avg_cost_per_token_sol,
            opened_ms: self.opened_ms,
            liquidity_removed: self.liquidity_removed,
        }
    }

    /// Lamports value of `tokens` raw units at `mark_sol` per whole token.
    fn value_lamports(&self, tokens: u64, mark_sol: f64) -> u64 {
        let whole = tokens as f64 / 10f64.powi(self.decimals as i32);
        (whole * mark_sol * 1e9).max(0.0).round() as u64
    }
}

// ── Decisions ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum ExitReason {
    /// From the risk rails. Always a full exit.
    Forced(ForcedExit),
    TrailingStop { mark_sol: f64, stop_sol: f64 },
    PartialProfit { mark_sol: f64, trigger_sol: f64 },
}

impl ExitReason {
    /// Stable name for traces and for the per-exit-target hit rates the
    /// transfer test reports.
    pub fn name(&self) -> &'static str {
        match self {
            ExitReason::Forced(f) => f.name(),
            ExitReason::TrailingStop { .. } => "trailing_stop",
            ExitReason::PartialProfit { .. } => "partial_profit",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExitAction {
    Hold,
    /// Sell `tokens` raw units. `full` means everything held.
    Sell { tokens: u64, full: bool, reason: ExitReason },
}

/// The effective stop moved. Recorded as a `StopMoved` trace.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StopMove {
    pub from_sol: Option<f64>,
    pub to_sol: f64,
    pub trailing: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExitDecision {
    pub action: ExitAction,
    /// Every forced exit that applied, most severe first. The action names
    /// the first; the rest are kept for the trace.
    pub forced: Vec<ForcedExit>,
    pub stop_moved: Option<StopMove>,
    /// What would have been sold if a sell were not already in flight.
    pub deferred_by_pending_exit: Option<ExitReason>,
    /// The effective stop now in force, if the position has a cost basis.
    pub stop_sol: Option<f64>,
}

impl ExitDecision {
    /// Trace inputs, under their true names and units.
    pub fn inputs_json(&self, state: &ExitState, pos: &HeldPosition, mark: &MarkHealth) -> String {
        json!({
            "avg_cost_per_token_sol": pos.avg_cost_per_token_sol,
            "mark_sol": mark.price(),
            "high_water_mark_sol": state.high_water_mark_sol,
            "stop_sol": self.stop_sol,
            "trail_active": state.trail_active,
            "partial_taken": state.partial_taken,
            "mfe_bps": state.mfe_bps,
            "mae_bps": state.mae_bps,
            "tokens_held": pos.tokens_held,
            "exit_pending": pos.exit_pending,
            "forced": self.forced.iter().map(ForcedExit::name).collect::<Vec<_>>(),
            "action": match &self.action {
                ExitAction::Hold => "hold".to_string(),
                ExitAction::Sell { tokens, full, reason } => {
                    format!("sell {tokens} ({}) {}", if *full { "all" } else { "partial" }, reason.name())
                }
            },
            "deferred": self.deferred_by_pending_exit.as_ref().map(ExitReason::name),
        })
        .to_string()
    }
}

/// Evaluate one mark for one position.
///
/// Order: forced exits from the rails first (full exit), then the trailing
/// stop (full exit), then partial profit. Excursions and the high-water mark
/// update on every FRESH mark, whether or not anything is sold, so the
/// learning fields are complete even for positions that never trigger.
pub fn on_mark(
    state: &mut ExitState,
    pos: &HeldPosition,
    mark: MarkHealth,
    kill: KillState,
    now_ms: i64,
    risk: &RiskParams,
    p: &ExitParams,
) -> ExitDecision {
    let mut d = ExitDecision {
        action: ExitAction::Hold,
        forced: Vec::new(),
        stop_moved: None,
        deferred_by_pending_exit: None,
        stop_sol: None,
    };
    if !matches!(pos.state, PositionState::Open | PositionState::Reducing | PositionState::Unattributed | PositionState::Orphaned) {
        return d;
    }

    let avg = pos.avg_cost_per_token_sol.filter(|a| a.is_finite() && *a > 0.0);

    // 1. Book-keeping on fresh marks: high-water mark, excursions, trail arm.
    if let (MarkHealth::Fresh { price_sol, .. }, Some(avg)) = (mark, avg) {
        let hwm = state.high_water_mark_sol.map_or(price_sol, |h| h.max(price_sol));
        state.high_water_mark_sol = Some(hwm);
        let bps = ((price_sol / avg - 1.0) * 10_000.0).round() as i64;
        state.mfe_bps = Some(state.mfe_bps.map_or(bps, |m| m.max(bps)));
        state.mae_bps = Some(state.mae_bps.map_or(bps, |m| m.min(bps)));
        if !state.trail_active && hwm >= avg * (1.0 + p.trail_activation) {
            state.trail_active = true;
        }
    }

    // 2. The effective stop: the hard stop, raised by the trail once armed.
    let trail_stop = state
        .trail_active
        .then(|| state.high_water_mark_sol.map(|h| h * (1.0 - p.trail_distance)))
        .flatten();
    if let Some(avg) = avg {
        let hard = hard_stop_price(avg, risk.hard_stop_fraction);
        let stop = trail_stop.map_or(hard, |t| t.max(hard));
        // Only ever up. A later lower candidate (cannot happen with a
        // ratcheting high, but guard anyway) never lowers a stop in force.
        let stop = state.last_stop_sol.map_or(stop, |s| s.max(stop));
        if state.last_stop_sol != Some(stop) {
            d.stop_moved = Some(StopMove {
                from_sol: state.last_stop_sol,
                to_sol: stop,
                trailing: trail_stop.is_some_and(|t| t >= hard),
            });
            state.last_stop_sol = Some(stop);
        }
        d.stop_sol = Some(stop);
    }

    // 3. Decide.
    let full = |reason| ExitAction::Sell { tokens: pos.tokens_held, full: true, reason };
    d.forced = forced_exits(risk, &pos.view(), mark, kill, now_ms);
    let wanted: Option<ExitAction> = if let Some(first) = d.forced.first() {
        Some(full(ExitReason::Forced(first.clone())))
    } else if let (MarkHealth::Fresh { price_sol, .. }, Some(avg)) = (mark, avg) {
        match trail_stop {
            Some(stop_sol) if price_sol <= stop_sol => Some(full(ExitReason::TrailingStop { mark_sol: price_sol, stop_sol })),
            _ => {
                let trigger_sol = avg * (1.0 + p.partial_trigger);
                (!state.partial_taken && price_sol >= trigger_sol).then(|| {
                    let reason = ExitReason::PartialProfit { mark_sol: price_sol, trigger_sol };
                    let slice = (pos.tokens_held as f64 * p.partial_fraction).floor() as u64;
                    let remainder = pos.tokens_held.saturating_sub(slice);
                    if slice == 0 || pos.value_lamports(remainder, price_sol) < p.min_remainder_lamports {
                        full(reason)
                    } else {
                        ExitAction::Sell { tokens: slice, full: false, reason }
                    }
                })
            }
        }
    } else {
        None
    };

    if pos.tokens_held == 0 {
        return d;
    }
    match wanted {
        Some(ExitAction::Sell { reason, .. }) if pos.exit_pending => {
            d.deferred_by_pending_exit = Some(reason);
        }
        Some(action) => {
            if let ExitAction::Sell { reason: ExitReason::PartialProfit { .. }, .. } = &action {
                state.partial_taken = true;
            }
            d.action = action;
        }
        None => {}
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::risk::liveness::StaleReason;

    const T0: i64 = 1_789_953_000_000;
    const AVG: f64 = 1.0e-6;
    /// 250k whole tokens at 6 decimals: 0.25 SOL at AVG.
    const HELD: u64 = 250_000_000_000;

    fn pos() -> HeldPosition {
        HeldPosition {
            state: PositionState::Open,
            avg_cost_per_token_sol: Some(AVG),
            tokens_held: HELD,
            decimals: 6,
            opened_ms: T0,
            exit_pending: false,
            liquidity_removed: false,
        }
    }

    fn fresh(mult: f64) -> MarkHealth {
        MarkHealth::Fresh { price_sol: AVG * mult, age_ms: 100 }
    }

    fn step(s: &mut ExitState, p: &HeldPosition, mult: f64) -> ExitDecision {
        on_mark(s, p, fresh(mult), KillState::Run, T0 + 60_000, &RiskParams::default(), &ExitParams::default())
    }

    fn reason(d: &ExitDecision) -> Option<&'static str> {
        match &d.action {
            ExitAction::Sell { reason, .. } => Some(reason.name()),
            ExitAction::Hold => None,
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-15
    }

    #[test]
    fn defaults_match_the_design() {
        let p = ExitParams::default();
        assert_eq!((p.partial_trigger, p.partial_fraction, p.trail_activation, p.trail_distance), (0.40, 0.50, 0.25, 0.15));
        p.validate().unwrap();
    }

    #[test]
    fn below_activation_only_the_hard_stop_is_live() {
        let (mut s, p) = (ExitState::default(), pos());
        let d = step(&mut s, &p, 1.20);
        assert_eq!(d.action, ExitAction::Hold);
        assert!(!s.trail_active);
        assert!(close(d.stop_sol.unwrap(), AVG * 0.75), "hard stop at -25%");
        // A fall from +20% to -24% is not a trailing stop: the trail never armed.
        assert_eq!(step(&mut s, &p, 0.76).action, ExitAction::Hold);
        assert_eq!(reason(&step(&mut s, &p, 0.75)), Some("hard_stop"));
    }

    #[test]
    fn the_trail_arms_at_plus_25_and_sits_15_below_the_high() {
        let (mut s, p) = (ExitState::default(), pos());
        step(&mut s, &p, 1.10);
        let d = step(&mut s, &p, 1.25);
        assert!(s.trail_active);
        let mv = d.stop_moved.unwrap();
        assert!(mv.trailing);
        assert!(close(mv.to_sol, AVG * 1.25 * 0.85), "1.0625x avg: locks a small gain");
        assert!(close(mv.from_sol.unwrap(), AVG * 0.75));
    }

    #[test]
    fn the_trail_only_ratchets_up_and_stays_armed_below_activation() {
        let (mut s, p) = (ExitState::default(), pos());
        step(&mut s, &p, 1.30);
        let high = step(&mut s, &p, 1.36).stop_sol.unwrap();
        // Pull back below +25%, but above the trail: armed, stop unchanged.
        let d = step(&mut s, &p, 1.20);
        assert_eq!(d.action, ExitAction::Hold);
        assert!(s.trail_active, "once armed, stays armed");
        assert_eq!(d.stop_moved, None, "a lower mark never moves the stop");
        assert!(close(d.stop_sol.unwrap(), high));
        assert_eq!(reason(&step(&mut s, &p, 1.15)), Some("trailing_stop"), "1.15 <= 1.36*0.85 = 1.156");
    }

    #[test]
    fn partial_profit_sells_half_once_at_plus_40() {
        let (mut s, p) = (ExitState::default(), pos());
        let d = step(&mut s, &p, 1.40);
        assert_eq!(d.action, ExitAction::Sell {
            tokens: HELD / 2,
            full: false,
            reason: ExitReason::PartialProfit { mark_sol: AVG * 1.40, trigger_sol: AVG * 1.40 },
        });
        assert!(s.partial_taken);
        let after = HeldPosition { tokens_held: HELD / 2, state: PositionState::Reducing, ..pos() };
        assert_eq!(step(&mut s, &after, 1.45).action, ExitAction::Hold, "once only");
    }

    #[test]
    fn a_remainder_too_small_to_exit_sensibly_sells_everything() {
        let (mut s, _) = (ExitState::default(), ());
        // 50k whole tokens: 0.05 SOL at avg, 0.07 at +40%. Half is 0.035 SOL < 0.05 minimum.
        let small = HeldPosition { tokens_held: 50_000_000_000, ..pos() };
        let d = step(&mut s, &small, 1.40);
        assert!(matches!(d.action, ExitAction::Sell { full: true, tokens: 50_000_000_000, .. }));
        assert_eq!(reason(&d), Some("partial_profit"));

        let mut s = ExitState::default();
        let dust = HeldPosition { tokens_held: 1, ..pos() };
        assert!(matches!(step(&mut s, &dust, 1.40).action, ExitAction::Sell { full: true, tokens: 1, .. }));
    }

    #[test]
    fn a_partial_certainly_not_sent_can_be_rearmed() {
        let (mut s, p) = (ExitState::default(), pos());
        step(&mut s, &p, 1.40);
        s.rearm_partial();
        assert_eq!(reason(&step(&mut s, &p, 1.41)), Some("partial_profit"));
    }

    #[test]
    fn a_sell_in_flight_blocks_a_second_one_but_excursions_still_update() {
        let mut s = ExitState::default();
        let pending = HeldPosition { exit_pending: true, ..pos() };
        let d = step(&mut s, &pending, 1.50);
        assert_eq!(d.action, ExitAction::Hold);
        assert_eq!(d.deferred_by_pending_exit.as_ref().map(ExitReason::name), Some("partial_profit"));
        assert!(!s.partial_taken, "not taken: nothing was decided");
        assert_eq!(s.mfe_bps, Some(5_000));
        assert!(close(s.high_water_mark_sol.unwrap(), AVG * 1.5));
    }

    #[test]
    fn forced_exits_come_first() {
        let (mut s, p) = (ExitState::default(), pos());
        let d = on_mark(&mut s, &p, fresh(1.60), KillState::Flatten, T0, &RiskParams::default(), &ExitParams::default());
        assert!(matches!(d.action, ExitAction::Sell { full: true, .. }));
        assert_eq!(reason(&d), Some("kill_flatten"), "flatten beats a partial");

        let mut s = ExitState::default();
        let d = on_mark(&mut s, &p, fresh(1.60), KillState::Run, T0 + 30 * 60_000, &RiskParams::default(), &ExitParams::default());
        assert_eq!(reason(&d), Some("max_hold"));
    }

    #[test]
    fn a_stale_mark_exits_and_never_moves_the_high() {
        let (mut s, p) = (ExitState::default(), pos());
        step(&mut s, &p, 1.10);
        let stale = MarkHealth::Stale(StaleReason::FeedSilent { silent_ms: 12_000 });
        let d = on_mark(&mut s, &p, stale, KillState::Run, T0, &RiskParams::default(), &ExitParams::default());
        assert_eq!(reason(&d), Some("stale_mark"));
        assert!(close(s.high_water_mark_sol.unwrap(), AVG * 1.10));
    }

    #[test]
    fn excursions_record_best_and_worst_in_bps_of_avg_cost() {
        let (mut s, p) = (ExitState::default(), pos());
        for m in [1.05, 0.90, 1.22, 0.80, 1.10] {
            step(&mut s, &p, m);
        }
        assert_eq!(s.mfe_bps, Some(2_200));
        assert_eq!(s.mae_bps, Some(-2_000));
    }

    #[test]
    fn opening_and_closed_positions_are_left_alone() {
        for state in [PositionState::Opening, PositionState::Closed] {
            let mut s = ExitState::default();
            let d = step(&mut s, &HeldPosition { state, ..pos() }, 2.0);
            assert_eq!(d.action, ExitAction::Hold);
            assert_eq!(s, ExitState::default());
        }
    }

    /// The right-tail shape the strategy exists for: take half at +40%, let
    /// the rest ride with a ratcheting trail, exit 15% off the peak.
    #[test]
    fn a_runner_is_partly_banked_then_trailed_out_near_the_peak() {
        let (mut s, mut p) = (ExitState::default(), pos());
        let mut sold = Vec::new();
        for m in [1.1, 1.3, 1.42, 1.8, 2.5, 3.1, 2.9, 3.4, 3.0, 2.88] {
            let d = step(&mut s, &p, m);
            if let ExitAction::Sell { tokens, full, reason } = d.action {
                sold.push((m, reason.name(), full));
                p.tokens_held -= tokens;
                p.state = if full { PositionState::Closed } else { PositionState::Reducing };
            }
        }
        assert_eq!(sold, vec![(1.42, "partial_profit", false), (2.88, "trailing_stop", true)]);
        assert_eq!(s.mfe_bps, Some(24_000), "peak +240%");
        assert!(close(s.last_stop_sol.unwrap(), AVG * 3.4 * 0.85));
    }

    #[test]
    fn exit_params_parse_and_refuse_nonsense() {
        let get = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(key, _)| *key == k).map(|(_, v)| v.to_string())
        };
        let p = ExitParams::from_lookup(get(&[("PARTIAL_PROFIT_PCT", "60"), ("TRAIL_DISTANCE_PCT", "20")])).unwrap();
        assert_eq!((p.partial_trigger, p.trail_distance), (0.60, 0.20));
        assert!(matches!(ExitParams::from_lookup(get(&[("TRAIL_DISTANCE_PCT", "l5")])), Err(ExitParamError::NotANumber { .. })));
        for (k, v) in [("PARTIAL_SELL_PCT", "100"), ("PARTIAL_SELL_PCT", "0"), ("TRAIL_DISTANCE_PCT", "70"), ("TRAIL_ACTIVATION_PCT", "-5")] {
            let pairs: &'static [(&'static str, &'static str)] = Box::leak(Box::new([(k, v)]));
            assert!(matches!(ExitParams::from_lookup(get(pairs)), Err(ExitParamError::OutOfRange { .. })), "{k}={v}");
        }
    }
}
