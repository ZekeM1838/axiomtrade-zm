//! Tape trading simulator: paper trading against recorded market data.
//!
//! Walks each pair's recorded prints in arrival order. While flat, it asks an
//! entry policy (the gate, in practice) whether to enter; while holding, it
//! feeds every print to the real exit engine — the same
//! [`crate::strategy::exit::on_mark`] and risk rails the live bot uses — and
//! fills whatever they decide against the tape.
//!
//! # Deliberately pessimistic
//!
//! An optimistic simulator is worse than none: it produces confident numbers
//! that are wrong exactly where cost decides the outcome. So every fill here
//! is charged against the operator:
//!
//! - **Latency.** An order fills at the pool's price `latency_ms` after the
//!   decision: the last print at or before that instant. On a constant-product
//!   pool the price only moves on a trade, so that print IS the pool's state.
//!   (The first version filled at the first print *after* the delay, which in
//!   a quiet market or across a recorder gap could be minutes later.)
//! - **Worse of two marks.** A buy pays the higher of the decision mark and
//!   the fill print; a sell gets the lower.
//! - **Own price impact**, constant product, from the fill print's reserves.
//! - **Measured fees** from [`CostModel`], per leg, at the leg's own notional.
//! - **Adverse selection, crudely.** A buy decided while the price is rising
//!   fills worse by `adverse_vol_frac` of the window's realized volatility:
//!   chasing a green candle is when a fill is contested. An assumption, not
//!   a measurement, and charged separately so its size is visible.
//! - **Recorder coverage is respected.** Nothing is entered unless the gate's
//!   whole lookback and the fill both lie in recorded time: a gap before the
//!   lookback would make volume look like it exploded. A position still open
//!   when coverage breaks is closed at the last known price, flagged
//!   `cut_by_gap`, and **excluded from the statistics**: what happened in a
//!   gap is unknown.
//! - **Liquidity pulled** (side code 3) forces an exit. If the pool never
//!   prints again after it, the position is booked at **zero**: selling into
//!   a pool with no liquidity is not a fill. No entry is taken after a pull.
//! - **Portfolio limits, in [`simulate_all`].** Every pair is walked on one
//!   global clock through a shared [`crate::risk::rails::Rails`], so the
//!   `max_concurrent` slot cap and the daily loss cap decide which candidate
//!   entries are actually admitted — the same admission logic and the same
//!   `RiskParams` the live bot's rails enforce, not a copy of it. A trade a
//!   real book could not have afforded is a refusal here too, not a trade.
//!   [`simulate_pair`] and the single-entry probes ([`simulate_entry_at`] and
//!   siblings) deliberately skip this: they price one candidate trade in
//!   isolation, which is what the feature study and the transfer test need.
//!
//! # What it cannot model
//!
//! - **Adverse selection, properly.** Beyond the flat penalty above, it never
//!   competes for a fill, so it overstates how often fills happen at all. A
//!   profitable simulation is necessary, not sufficient; the real-money
//!   transfer test remains the arbiter.
//! - **Its own footprint.** The tape does not contain the bot's own buy, so
//!   the price after entry is the market without it.
//! - **The AMM's LP fee**, which is unmeasured and not in the cost model.
//! - **Attribution delay.** The live bot's rails hold a slot `Opening` until
//!   the chain confirms it; here a fill is already fully resolved the instant
//!   it is decided, so [`simulate_all`] submits and attributes a reservation
//!   in the same tick. A slot frees the moment its trade closes, not after a
//!   confirmation round trip.
//!
//! Nothing here touches the network or the journal.

use super::decode::{buy_price_impact, sell_price_impact_by_value};
use super::replay::PairTape;
use crate::cost::{lamports_to_sol, CostModel, Side};
use crate::journal::PositionState;
use crate::risk::attribution::AttributionParams;
use crate::risk::kill::KillState;
use crate::risk::liveness::{LivenessParams, MarkHealth, StaleReason};
use crate::risk::rails::{DailyLedger, EntryRequest, Rails, RiskParams, Ticket};
use crate::strategy::exit::{on_mark, ExitAction, ExitParams, ExitState, HeldPosition};
use crate::strategy::gate::{realized_vol, Gate, GateContext, GateParams};
use std::collections::{BTreeMap, BTreeSet};

/// Pump-style mints use 6 decimals; the exit engine counts raw units.
const RAW_PER_WHOLE: f64 = 1e6;

#[derive(Debug, Clone, PartialEq)]
pub struct SimParams {
    /// Decision to fill. **Provisional:** the browser relay's round trip is
    /// unmeasured ("hundreds of ms" to "seconds"); 2 s leans pessimistic.
    pub latency_ms: i64,
    /// How often the entry policy is asked while flat.
    pub step_ms: i64,
    /// Apply `StaleMark` to gaps between prints, as the live bot does with no
    /// mark-confirmation source wired. Turn off to see what that rule costs.
    pub stale_exit_on_gap: bool,
    /// History the entry policy reads before a decision. It must all lie in
    /// recorded time. 10 min = the gate's two 5-minute volume windows.
    pub lookback_ms: i64,
    /// The AMM's own swap fee per leg, as a fraction. **Unmeasured**: not in
    /// the cost model, so 0 by default. Set it to see how sensitive a result
    /// is to a fee of, say, 0.25-1%.
    pub lp_fee_rate: f64,
    /// A buy decided while the price is above the pool's price
    /// `adverse_window_ms` earlier fills worse by this fraction of that
    /// window's realized volatility. **An assumption, not a measurement**;
    /// 0 turns it off.
    pub adverse_vol_frac: f64,
    pub adverse_window_ms: i64,
    /// Let a REST mark confirmation that AGREES with the held mark keep a
    /// quiet pair alive instead of exiting it (TODOS #9). Needs `price:<pair>`
    /// frames on the tape; without them nothing changes. Turn it off to
    /// measure what the confirmations are worth. See [`super::price`].
    pub use_confirmations: bool,
}

impl Default for SimParams {
    fn default() -> Self {
        Self {
            latency_ms: 2_000,
            step_ms: 5_000,
            stale_exit_on_gap: true,
            lookback_ms: 10 * 60_000,
            lp_fee_rate: 0.0,
            adverse_vol_frac: 0.10,
            adverse_window_ms: 60_000,
            use_confirmations: true,
        }
    }
}

/// When the recorder was actually receiving: disjoint, ascending intervals.
#[derive(Debug, Clone, PartialEq)]
pub struct Coverage {
    sessions: Vec<(i64, i64)>,
}

impl Coverage {
    /// One unbroken session over `span`.
    pub fn whole(span: (i64, i64)) -> Self {
        Self { sessions: vec![span] }
    }

    /// From the tape's span and its gaps, as `Journal::coverage_gaps` reports
    /// them: `(last frame before, first frame after)`.
    pub fn from_gaps(span: (i64, i64), gaps: &[(i64, i64)]) -> Self {
        let mut sessions = Vec::new();
        let mut start = span.0;
        for &(before, after) in gaps {
            if before >= start {
                sessions.push((start, before));
            }
            start = after;
        }
        if span.1 >= start {
            sessions.push((start, span.1));
        }
        Self { sessions }
    }

    pub fn sessions(&self) -> &[(i64, i64)] {
        &self.sessions
    }

    /// `[a, b]` lies inside one session.
    pub fn covers(&self, a: i64, b: i64) -> bool {
        self.sessions.iter().any(|&(s, e)| s <= a && b <= e)
    }

    /// End of the session containing `t`, if `t` is recorded time.
    pub fn session_end(&self, t: i64) -> Option<i64> {
        self.sessions.iter().find(|&&(s, e)| s <= t && t <= e).map(|&(_, e)| e)
    }

    pub fn covered_ms(&self) -> i64 {
        self.sessions.iter().map(|(s, e)| e - s).sum()
    }

    /// The instant by which `fraction` of the recorded time has elapsed. The
    /// training / held-out split, so dead time between runs is not counted.
    pub fn time_at_fraction(&self, fraction: f64) -> i64 {
        let target = (self.covered_ms() as f64 * fraction.clamp(0.0, 1.0)).round() as i64;
        let mut acc = 0;
        for &(s, e) in &self.sessions {
            if acc + (e - s) >= target {
                return s + (target - acc);
            }
            acc += e - s;
        }
        self.sessions.last().map_or(0, |&(_, e)| e)
    }
}

/// One simulated fill.
#[derive(Debug, Clone, PartialEq)]
pub struct SimFill {
    pub decided_ms: i64,
    /// Arrival time of the print it filled against.
    pub filled_ms: i64,
    pub decision_mark_sol: f64,
    pub print_sol: f64,
    /// What was actually paid or received per whole token.
    pub effective_sol: f64,
    /// Whole tokens bought or sold.
    pub tokens: f64,
    /// Notional on a buy; gross proceeds on a sell.
    pub lamports: u64,
    pub fee_lamports: u64,
    /// Cost of the bot's own price impact.
    pub impact_lamports: u64,
    /// Cost of the market moving against the order during `latency_ms`.
    pub latency_lamports: u64,
    /// Cost of the assumed adverse-selection penalty. Buys into a rise only.
    pub adverse_lamports: u64,
    pub pool_sol_reserve: f64,
    /// `entry`, or the exit reason (`partial_profit`, `hard_stop`, …).
    pub reason: &'static str,
}

/// One simulated round trip, with the fields the learning layer reads.
#[derive(Debug, Clone, PartialEq)]
pub struct SimTrade {
    pub pair_address: String,
    pub entry: SimFill,
    pub exits: Vec<SimFill>,
    /// The gate's inputs at the moment it said enter.
    pub entry_inputs_json: String,
    pub cost_basis_lamports: u64,
    pub net_pnl_lamports: i64,
    pub fees_lamports: u64,
    pub impact_lamports: u64,
    pub latency_lamports: u64,
    pub adverse_lamports: u64,
    /// Times a REST mark confirmation kept a quiet pair from a `stale_mark`
    /// exit while this position was open (TODOS #9).
    pub confirmed_marks: usize,
    pub mfe_bps: Option<i64>,
    pub mae_bps: Option<i64>,
    pub hold_ms: i64,
    /// Coverage broke while the position was open. Closed at the last known
    /// price and excluded from the statistics.
    pub cut_by_gap: bool,
}

impl SimTrade {
    pub fn final_reason(&self) -> &'static str {
        self.exits.last().map_or("none", |f| f.reason)
    }
    /// Return before friction: what the price path gave, with fees, impact,
    /// latency and the adverse penalty added back. This is the quantity an
    /// `E[R] > F_total` rule needs on the left-hand side, because `F_total` is
    /// the right-hand side.
    pub fn gross_pct(&self) -> f64 {
        let friction = (self.fees_lamports + self.impact_lamports + self.latency_lamports + self.adverse_lamports) as f64;
        (self.net_pnl_lamports as f64 + friction) / self.cost_basis_lamports.max(1) as f64
    }
    pub fn net_pct(&self) -> f64 {
        self.net_pnl_lamports as f64 / self.cost_basis_lamports.max(1) as f64
    }
    pub fn exit_ms(&self) -> i64 {
        self.exits.last().map_or(self.entry.filled_ms, |f| f.filled_ms)
    }
}

/// An entry policy: given what was known at `now`, the pair's earlier entry
/// times and last exit, return the entry's trace inputs to enter, or `None`.
pub trait EntryPolicy: FnMut(&PairTape, i64, &[i64], Option<i64>) -> Option<String> {}
impl<F: FnMut(&PairTape, i64, &[i64], Option<i64>) -> Option<String>> EntryPolicy for F {}

/// The real gate as an entry policy.
pub fn gate_policy(
    gate: &Gate,
    cost: CostModel,
    clip_lamports: u64,
    params: GateParams,
) -> impl FnMut(&PairTape, i64, &[i64], Option<i64>) -> Option<String> + '_ {
    move |tape, now, entries, last_exit| {
        let ctx = GateContext {
            cost,
            clip_lamports,
            now_ms: now,
            params: params.clone(),
            mint_entries_ms: entries.to_vec(),
            mint_last_exit_ms: last_exit,
        };
        let r = gate.evaluate(&tape.snapshot_at(now), &ctx);
        r.entered().then(|| r.inputs_json())
    }
}

/// Everything the simulator holds constant across pairs.
#[derive(Debug, Clone)]
pub struct SimConfig {
    pub clip_lamports: u64,
    pub cost: CostModel,
    pub risk: RiskParams,
    pub exit: ExitParams,
    pub liveness: LivenessParams,
    pub sim: SimParams,
}

/// The AMM's own LP fee on one leg. Unmeasured, so 0 unless asked for.
fn lp_fee(cfg: &SimConfig, notional_lamports: u64) -> u64 {
    (notional_lamports as f64 * cfg.sim.lp_fee_rate).round() as u64
}

/// Index of the last print that had arrived by `t`: the pool's state at `t`.
fn state_at(tape: &PairTape, t: i64) -> Option<usize> {
    tape.trades.partition_point(|(recv, _)| *recv <= t).checked_sub(1)
}

/// The adverse-selection penalty on a buy decided at `decided_ms`: a fraction
/// of the window's realized volatility if the price rose over the window,
/// else 0. From prints that had arrived by the decision only.
fn adverse_penalty(cfg: &SimConfig, tape: &PairTape, decided_ms: i64) -> f64 {
    if cfg.sim.adverse_vol_frac <= 0.0 {
        return 0.0;
    }
    let Some(now) = state_at(tape, decided_ms) else { return 0.0 };
    // A pool younger than the window is measured from its first print.
    let then = state_at(tape, decided_ms - cfg.sim.adverse_window_ms).unwrap_or(0);
    let prices: Vec<f64> = tape.trades[then..=now].iter().map(|(_, t)| t.price_sol).collect();
    if !(prices[prices.len() - 1] > prices[0]) {
        return 0.0;
    }
    cfg.sim.adverse_vol_frac * realized_vol(&prices).0
}

fn buy_fill(cfg: &SimConfig, decided_ms: i64, decision_mark: f64, tape: &PairTape, i: usize, at_ms: i64) -> Option<SimFill> {
    let (_, tr) = &tape.trades[i];
    if !(tr.price_sol > 0.0 && decision_mark > 0.0) {
        return None;
    }
    let clip_sol = lamports_to_sol(cfg.clip_lamports);
    let impact = buy_price_impact(clip_sol, tr.pool_sol_reserve)?;
    let adverse = adverse_penalty(cfg, tape, decided_ms);
    let mark = decision_mark.max(tr.price_sol);
    let effective = mark * (1.0 + impact) * (1.0 + adverse);
    let clip = cfg.clip_lamports as f64;
    Some(SimFill {
        decided_ms,
        filled_ms: at_ms,
        decision_mark_sol: decision_mark,
        print_sol: tr.price_sol,
        effective_sol: effective,
        tokens: clip_sol / effective,
        lamports: cfg.clip_lamports,
        fee_lamports: cfg.cost.side_cost_lamports(cfg.clip_lamports, Side::Buy) + lp_fee(cfg, cfg.clip_lamports),
        impact_lamports: (clip * impact / (1.0 + impact)).round() as u64,
        latency_lamports: (clip * (mark - decision_mark) / mark).round() as u64,
        adverse_lamports: (clip * adverse / (1.0 + adverse)).round() as u64,
        pool_sol_reserve: tr.pool_sol_reserve,
        reason: "entry",
    })
}

#[allow(clippy::too_many_arguments)]
fn sell_fill(
    cfg: &SimConfig,
    tokens: f64,
    decided_ms: i64,
    decision_mark: f64,
    tape: &PairTape,
    i: usize,
    at_ms: i64,
    reason: &'static str,
) -> SimFill {
    let (_, tr) = &tape.trades[i];
    let mark = if tr.price_sol > 0.0 { decision_mark.min(tr.price_sol) } else { decision_mark };
    // From the SOL reserve and value only: `[10]` is the USD price on many
    // pools, and reading it as a token reserve booked sells at ~zero.
    let impact = sell_price_impact_by_value(tokens * mark, tr.pool_sol_reserve).unwrap_or(0.0);
    let effective = mark * (1.0 - impact);
    let gross = (tokens * effective * 1e9).max(0.0).round() as u64;
    SimFill {
        decided_ms,
        filled_ms: at_ms,
        decision_mark_sol: decision_mark,
        print_sol: tr.price_sol,
        effective_sol: effective,
        tokens,
        lamports: gross,
        fee_lamports: cfg.cost.side_cost_lamports(gross, Side::Sell) + lp_fee(cfg, gross),
        impact_lamports: (tokens * mark * impact * 1e9).round() as u64,
        latency_lamports: (tokens * (decision_mark - mark) * 1e9).max(0.0).round() as u64,
        adverse_lamports: 0,
        pool_sol_reserve: tr.pool_sol_reserve,
        reason,
    }
}

/// Liquidity was pulled and nothing has traded since: there is no one to sell to.
fn worthless_fill(tokens: f64, decided_ms: i64, decision_mark: f64, at_ms: i64) -> SimFill {
    SimFill {
        decided_ms,
        filled_ms: at_ms,
        decision_mark_sol: decision_mark,
        print_sol: 0.0,
        effective_sol: 0.0,
        tokens,
        lamports: 0,
        fee_lamports: 0,
        impact_lamports: 0,
        latency_lamports: 0,
        adverse_lamports: 0,
        pool_sol_reserve: 0.0,
        reason: "liquidity_removed",
    }
}

struct PendingExit {
    decided_ms: i64,
    fill_after_ms: i64,
    tokens: f64,
    full: bool,
    reason: &'static str,
    decision_mark: f64,
}

/// Simulate one pair from start to end of its tape.
pub fn simulate_pair(tape: &PairTape, enter: &mut impl EntryPolicy, cfg: &SimConfig, cov: &Coverage) -> Vec<SimTrade> {
    let (Some(start), Some(end)) = (tape.first_recv_ms(), tape.last_recv_ms()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut entries: Vec<i64> = Vec::new();
    let mut last_exit: Option<i64> = None;
    let removed_at = tape.liquidity_removed_at();
    let mut t = start;

    while t <= end {
        if removed_at.is_some_and(|r| r <= t) {
            break; // never enter a pool whose liquidity was pulled
        }
        let fill_at = t + cfg.sim.latency_ms;
        if !cov.covers(t - cfg.sim.lookback_ms, fill_at) {
            t += cfg.sim.step_ms;
            continue;
        }
        let Some(inputs) = enter(tape, t, &entries, last_exit) else {
            t += cfg.sim.step_ms;
            continue;
        };
        let Some(trade) = enter_and_hold(tape, t, cfg.sim.latency_ms, inputs, cfg, cov) else {
            t += cfg.sim.step_ms;
            continue;
        };
        entries.push(t);

        last_exit = Some(trade.exit_ms());
        // Resume on the same grid of decision instants (start + k * step), so
        // a policy whose answers were computed on that grid — the parameter
        // sweep's cached gate — sees exactly the instants it was asked about.
        let resume = trade.exit_ms() + cfg.sim.step_ms;
        t = start + (resume - start + cfg.sim.step_ms - 1).div_euclid(cfg.sim.step_ms) * cfg.sim.step_ms;
        out.push(trade);
    }
    out
}

/// Enter at `t`, fill `entry_latency_ms` later, and hold to the exit (exits
/// use `cfg.sim.latency_ms`). `None` if no fill is possible then.
fn enter_and_hold(tape: &PairTape, t: i64, entry_latency_ms: i64, inputs: String, cfg: &SimConfig, cov: &Coverage) -> Option<SimTrade> {
    let fill_at = t + entry_latency_ms;
    let (di, fi) = (state_at(tape, t)?, state_at(tape, fill_at)?);
    let entry = buy_fill(cfg, t, tape.trades[di].1.price_sol, tape, fi, fill_at)?;
    Some(hold(tape, fi, entry, inputs, cfg, cov))
}

/// One trade entered at `t`, with no entry policy: what entering then would
/// have netted under the exit rules and costs in `cfg`. The feature study's
/// outcome. `None` unless `t` and the fill lie in recorded time and the pool
/// still has its liquidity.
pub fn simulate_entry_at(tape: &PairTape, t: i64, cfg: &SimConfig, cov: &Coverage) -> Option<SimTrade> {
    if !cov.covers(t, t + cfg.sim.latency_ms) || tape.liquidity_removed_at().is_some_and(|r| r <= t) {
        return None;
    }
    enter_and_hold(tape, t, cfg.sim.latency_ms, String::new(), cfg, cov)
}

/// [`simulate_entry_at`] with the entry's own delay: the order fills
/// `entry_latency_ms` after `t` while exits keep `cfg.sim.latency_ms`, so
/// entry timing can be compared with everything after it held fixed.
pub fn simulate_entry_after(tape: &PairTape, t: i64, entry_latency_ms: i64, cfg: &SimConfig, cov: &Coverage) -> Option<SimTrade> {
    if !cov.covers(t, t + entry_latency_ms) || tape.liquidity_removed_at().is_some_and(|r| r <= t) {
        return None;
    }
    enter_and_hold(tape, t, entry_latency_ms, String::new(), cfg, cov)
}

/// One trade filled against print `i` itself, with no decision delay: the
/// pool's state right after that print. A bound, not a policy: the smart-money
/// study uses it to price entering in the same block as a known trade, which
/// no order sent after seeing that trade can do.
pub fn simulate_entry_at_print(tape: &PairTape, i: usize, cfg: &SimConfig, cov: &Coverage) -> Option<SimTrade> {
    let at = tape.trades.get(i)?.0;
    if !cov.covers(at, at) || tape.liquidity_removed_at().is_some_and(|r| r <= at) {
        return None;
    }
    let entry = buy_fill(cfg, at, tape.trades[i].1.price_sol, tape, i, at)?;
    Some(hold(tape, i, entry, String::new(), cfg, cov))
}

/// One held position, steppable one tape event at a time instead of run to
/// completion in one call. [`hold`] still runs one to completion for the
/// single-pair path; [`simulate_all`] steps several of these in lockstep
/// across pairs, interleaved on a global clock, so a shared [`Rails`] sees
/// them compete for slots and the daily cap the way one live book would.
///
/// A [`HoldCursor`] is exactly the loop [`hold`] used to run inline, with
/// every local that survived across iterations promoted to a field.
struct HoldCursor<'a> {
    tape: &'a PairTape,
    cfg: &'a SimConfig,
    entry: SimFill,
    inputs: String,
    cost_basis: u64,
    held: f64,
    avg: f64,
    opened: i64,
    session_end: i64,
    removed_at: Option<i64>,
    st: ExitState,
    exits: Vec<SimFill>,
    pending: Option<PendingExit>,
    state: PositionState,
    last_idx: usize,
    last_refresh: i64,
    last_price: f64,
    next: usize,
    removal_seen: bool,
    clock_live: bool,
    /// Times a REST confirmation kept this mark alive instead of exiting.
    confirmed_marks: usize,
    now: i64,
}

impl<'a> HoldCursor<'a> {
    fn new(tape: &'a PairTape, fi: usize, entry: SimFill, inputs: String, cfg: &'a SimConfig, cov: &'a Coverage) -> Self {
        let cost_basis = entry.lamports + entry.fee_lamports;
        let held = entry.tokens;
        let avg = lamports_to_sol(cost_basis) / held;
        let opened = entry.filled_ms;
        let session_end = cov.session_end(opened).unwrap_or(opened);
        let removed_at = tape.liquidity_removed_at().filter(|&r| r >= entry.decided_ms);
        Self {
            last_idx: fi,
            last_refresh: tape.trades[fi].0,
            last_price: tape.trades[fi].1.price_sol,
            next: fi + 1,
            tape,
            cfg,
            entry,
            inputs,
            cost_basis,
            held,
            avg,
            opened,
            session_end,
            removed_at,
            st: ExitState::default(),
            exits: Vec::new(),
            pending: None,
            state: PositionState::Open,
            removal_seen: false,
            clock_live: true,
            confirmed_marks: 0,
            now: opened,
        }
    }

    fn position(&self, pending: bool) -> HeldPosition {
        HeldPosition {
            state: self.state,
            avg_cost_per_token_sol: Some(self.avg),
            tokens_held: (self.held * RAW_PER_WHOLE).round() as u64,
            decimals: 6,
            opened_ms: self.opened,
            exit_pending: pending,
            liquidity_removed: self.removal_seen,
        }
    }

    fn to_pending(action: ExitAction, decided_ms: i64, mark: f64, held: f64, latency_ms: i64) -> Option<PendingExit> {
        match action {
            ExitAction::Sell { tokens, full, reason } => Some(PendingExit {
                decided_ms,
                fill_after_ms: decided_ms + latency_ms,
                tokens: if full { held } else { tokens as f64 / RAW_PER_WHOLE },
                full,
                reason: reason.name(),
                decision_mark: mark,
            }),
            ExitAction::Hold => None,
        }
    }

    /// Next event. Ties: a print first (a fill at the same instant sees it),
    /// then a liquidity pull, then a fill, then the clock.
    fn next_candidate(&self) -> Option<(i64, u8)> {
        let clock = (self.pending.is_none() && self.clock_live).then(|| {
            let stale = if self.cfg.sim.stale_exit_on_gap {
                self.last_refresh + self.cfg.liveness.mark_max_age_ms + 1
            } else {
                i64::MAX
            };
            // Never in the past: a pool quiet since before the fill would
            // otherwise decide an exit before the position existed (a trade
            // with negative hold time was the symptom).
            (self.opened + self.cfg.risk.max_hold_ms).min(stale).max(self.now)
        });
        let candidates = [
            (self.tape.trades.get(self.next).map(|p| p.0), 0u8),
            (self.removed_at.filter(|_| !self.removal_seen), 1),
            (self.pending.as_ref().map(|p| p.fill_after_ms), 2),
            (clock, 3),
        ];
        candidates.iter().filter_map(|&(t, k)| t.map(|t| (t, k))).min_by_key(|&(t, k)| (t, k))
    }

    /// The newest confirmation in `(last_refresh, now]` that agrees with the
    /// mark being held, if the mark would otherwise have aged out.
    ///
    /// Strictly after `last_refresh`, so each confirmation is used at most
    /// once and the clock always moves forward.
    fn agreeing_confirmation(&self, now: i64) -> Option<i64> {
        if !self.cfg.sim.use_confirmations
            || !self.cfg.sim.stale_exit_on_gap
            || now - self.last_refresh <= self.cfg.liveness.mark_max_age_ms
        {
            return None;
        }
        self.tape
            .confirmations
            .iter()
            .rev()
            .find(|&&(at, price)| at > self.last_refresh && at <= now && super::price::agrees(price, self.last_price))
            .map(|&(at, _)| at)
    }

    /// This cursor's next event instant, for a scheduler comparing several
    /// pairs. Always answers: a cursor with tokens held always has something
    /// to do, even if that is only closing out at the last known price.
    fn next_event_ms(&self) -> i64 {
        self.next_candidate().map_or(self.now, |(t, _)| t)
    }

    /// Process exactly one event. `Some` once the position is fully closed.
    fn step(&mut self) -> Option<SimTrade> {
        let Some((t, kind)) = self.next_candidate() else {
            return Some(self.finish(false));
        };
        if t > self.session_end {
            return Some(self.finish(false)); // coverage ends before the next event: unknowable from here
        }
        self.now = t;

        match kind {
            0 => {
                self.last_idx = self.next;
                self.next += 1;
                self.last_refresh = t;
                self.last_price = self.tape.trades[self.last_idx].1.price_sol;
                let mark = MarkHealth::Fresh { price_sol: self.last_price, age_ms: 0 };
                let pos = self.position(self.pending.is_some());
                let d = on_mark(&mut self.st, &pos, mark, KillState::Run, t, &self.cfg.risk, &self.cfg.exit);
                if self.pending.is_none() {
                    self.pending = Self::to_pending(d.action, t, self.last_price, self.held, self.cfg.sim.latency_ms);
                }
            }
            1 => {
                self.removal_seen = true;
                if self.pending.is_none() {
                    let mark = MarkHealth::Fresh { price_sol: self.last_price, age_ms: t - self.last_refresh };
                    let pos = self.position(false);
                    let d = on_mark(&mut self.st, &pos, mark, KillState::Run, t, &self.cfg.risk, &self.cfg.exit);
                    self.pending = Self::to_pending(d.action, t, self.last_price, self.held, self.cfg.sim.latency_ms);
                }
            }
            2 => {
                let p = self.pending.take().expect("fill event implies a pending exit");
                let tokens = p.tokens.min(self.held);
                let no_one_to_sell_to = self.removal_seen && self.removed_at.is_some_and(|r| self.tape.trades[self.last_idx].0 < r);
                let f = if no_one_to_sell_to {
                    worthless_fill(tokens, p.decided_ms, p.decision_mark, t)
                } else {
                    sell_fill(self.cfg, tokens, p.decided_ms, p.decision_mark, self.tape, self.last_idx, t, p.reason)
                };
                self.held -= f.tokens;
                self.exits.push(f);
                if p.full || self.held * RAW_PER_WHOLE < 1.0 {
                    return Some(self.finish(true));
                }
                self.state = PositionState::Reducing;
            }
            _ => {
                // A confirmation that agrees with the mark says the pool is
                // quiet, not that the feed is dead: it refreshes the mark
                // rather than exiting. Disagreement confirms nothing, so this
                // can only remove forced exits, never invent a price.
                if let Some(at) = self.agreeing_confirmation(t) {
                    self.last_refresh = at;
                    self.confirmed_marks += 1;
                    return None;
                }
                let age = t - self.last_refresh;
                let health = if self.cfg.sim.stale_exit_on_gap && age > self.cfg.liveness.mark_max_age_ms {
                    MarkHealth::Stale(StaleReason::Unrefreshed { age_ms: age })
                } else {
                    MarkHealth::Fresh { price_sol: self.last_price, age_ms: age }
                };
                let pos = self.position(false);
                let d = on_mark(&mut self.st, &pos, health, KillState::Run, t, &self.cfg.risk, &self.cfg.exit);
                self.pending = Self::to_pending(d.action, t, self.last_price, self.held, self.cfg.sim.latency_ms);
                if self.pending.is_none() {
                    self.clock_live = false; // cannot happen with tokens held; never loop on it
                }
            }
        }
        None
    }

    fn finish(&mut self, closed: bool) -> SimTrade {
        let cut_by_gap = !closed;
        if cut_by_gap {
            let at = self.session_end.max(self.now);
            let no_one_to_sell_to = self.removal_seen && self.removed_at.is_some_and(|r| self.tape.trades[self.last_idx].0 < r);
            self.exits.push(if no_one_to_sell_to {
                worthless_fill(self.held, at, self.last_price, at)
            } else {
                sell_fill(self.cfg, self.held, at, self.last_price, self.tape, self.last_idx, at, "coverage_gap")
            });
        }
        let proceeds: i64 = self.exits.iter().map(|f| f.lamports as i64 - f.fee_lamports as i64).sum();
        let exit_ms = self.exits.last().map_or(self.opened, |f| f.filled_ms);
        SimTrade {
            pair_address: self.tape.pair_address.clone(),
            cost_basis_lamports: self.cost_basis,
            net_pnl_lamports: proceeds - self.cost_basis as i64,
            fees_lamports: self.entry.fee_lamports + self.exits.iter().map(|f| f.fee_lamports).sum::<u64>(),
            impact_lamports: self.entry.impact_lamports + self.exits.iter().map(|f| f.impact_lamports).sum::<u64>(),
            latency_lamports: self.entry.latency_lamports + self.exits.iter().map(|f| f.latency_lamports).sum::<u64>(),
            adverse_lamports: self.entry.adverse_lamports + self.exits.iter().map(|f| f.adverse_lamports).sum::<u64>(),
            confirmed_marks: self.confirmed_marks,
            mfe_bps: self.st.mfe_bps,
            mae_bps: self.st.mae_bps,
            hold_ms: exit_ms - self.opened,
            cut_by_gap,
            entry: self.entry.clone(),
            exits: std::mem::take(&mut self.exits),
            entry_inputs_json: std::mem::take(&mut self.inputs),
        }
    }
}

/// From an entry fill to the last exit fill, as a sequence of timed events:
/// prints, a liquidity pull, a pending exit reaching its fill instant, and
/// the clock (max hold, `StaleMark`). Coverage ending cuts the trade.
fn hold(tape: &PairTape, fi: usize, entry: SimFill, inputs: String, cfg: &SimConfig, cov: &Coverage) -> SimTrade {
    let mut cursor = HoldCursor::new(tape, fi, entry, inputs, cfg, cov);
    loop {
        if let Some(trade) = cursor.step() {
            return trade;
        }
    }
}

/// Where one pair is in a portfolio-wide simulation.
enum PairCursor<'a> {
    /// Not holding; due for its next entry-decision check at this instant.
    Flat { next_check_ms: i64 },
    /// Holding, with the slot ticket that admitted it.
    Holding { ticket: Ticket, cursor: Box<HoldCursor<'a>> },
    /// Tape exhausted, or its liquidity was pulled: nothing left to do.
    Done,
}

/// Reserve a slot and attempt the entry fill. On success the reservation is
/// submitted and attributed immediately: the sim's fill is already fully
/// resolved (latency and impact are priced into it directly), so there is no
/// attribution delay to model, unlike the live bot waiting on the chain. On
/// any failure the reservation, if one was taken, is released and no slot is
/// spent.
fn admit_and_enter<'a>(
    tape: &'a PairTape,
    t: i64,
    inputs: String,
    cfg: &'a SimConfig,
    cov: &'a Coverage,
    rails: &mut Rails,
) -> Option<(Ticket, HoldCursor<'a>)> {
    let req = EntryRequest {
        pair_address: tape.pair_address.clone(),
        mint: tape.pair_address.clone(),
        notional_lamports: cfg.clip_lamports,
    };
    let reservation = rails.admit(&req, &cfg.cost, KillState::Run, t).ok()?;
    let fill_at = t + cfg.sim.latency_ms;
    let (Some(di), Some(fi)) = (state_at(tape, t), state_at(tape, fill_at)) else {
        rails.release(reservation);
        return None;
    };
    let Some(entry) = buy_fill(cfg, t, tape.trades[di].1.price_sol, tape, fi, fill_at) else {
        rails.release(reservation);
        return None;
    };
    let ticket = rails.entry_submitted(reservation, t);
    rails.entry_attributed(ticket, &tape.pair_address).expect("just submitted: attribution cannot fail here");
    Some((ticket, HoldCursor::new(tape, fi, entry, inputs, cfg, cov)))
}

/// Every pair, on one global clock, gated through a shared [`Rails`] so
/// entries compete for the same `max_concurrent` slots and daily loss cap a
/// live book would — instead of each pair being simulated as if it had the
/// whole book's capital to itself. Pairs are otherwise unconnected: only
/// admission and the realized-PnL ledger are shared.
///
/// At each step the pair with the soonest next event — an entry-decision
/// check while flat, or a tape event while holding — is advanced by exactly
/// one event; ties across pairs break on pair address, for a deterministic
/// order. This makes `Rails` see the same interleaving a single-threaded
/// live loop would, at the cost of scanning every pair's cursor once per
/// event (`O(events × pairs)` instead of `O(events)`); sweep parallelism is
/// unaffected, since each call here still owns its own `Rails`.
pub fn simulate_all(
    tapes: &BTreeMap<String, PairTape>,
    enter: &mut impl EntryPolicy,
    cfg: &SimConfig,
    cov: &Coverage,
) -> Vec<SimTrade> {
    let Some(start) = tapes.values().filter_map(|t| t.first_recv_ms()).min() else {
        return Vec::new();
    };
    let mut cursors: BTreeMap<&str, PairCursor> = tapes
        .iter()
        .filter_map(|(addr, t)| t.first_recv_ms().map(|s| (addr.as_str(), PairCursor::Flat { next_check_ms: s })))
        .collect();
    let mut entries: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
    let mut last_exit: BTreeMap<&str, i64> = BTreeMap::new();
    let mut rails = Rails::new(cfg.risk.clone(), AttributionParams::default(), DailyLedger::new(start));
    rails.mark_reconciled();
    let mut out = Vec::new();

    loop {
        let due = cursors
            .iter()
            .filter_map(|(&addr, c)| match c {
                PairCursor::Flat { next_check_ms } => Some((*next_check_ms, addr)),
                PairCursor::Holding { cursor, .. } => Some((cursor.next_event_ms(), addr)),
                PairCursor::Done => None,
            })
            .min();
        let Some((t, addr)) = due else { break };
        let tape = &tapes[addr];

        match cursors.remove(addr).expect("addr came from cursors") {
            PairCursor::Flat { .. } => {
                let end = tape.last_recv_ms().expect("a flat cursor's tape has prints");
                let removed_at = tape.liquidity_removed_at();
                let next = if t > end || removed_at.is_some_and(|r| r <= t) {
                    PairCursor::Done // tape ended, or never enter a pool whose liquidity was pulled
                } else if !cov.covers(t - cfg.sim.lookback_ms, t + cfg.sim.latency_ms) {
                    PairCursor::Flat { next_check_ms: t + cfg.sim.step_ms }
                } else if let Some(inputs) = enter(tape, t, entries.get(addr).map_or(&[][..], Vec::as_slice), last_exit.get(addr).copied()) {
                    match admit_and_enter(tape, t, inputs, cfg, cov, &mut rails) {
                        Some((ticket, cursor)) => PairCursor::Holding { ticket, cursor: Box::new(cursor) },
                        None => PairCursor::Flat { next_check_ms: t + cfg.sim.step_ms },
                    }
                } else {
                    PairCursor::Flat { next_check_ms: t + cfg.sim.step_ms }
                };
                cursors.insert(addr, next);
            }
            PairCursor::Holding { ticket, mut cursor } => match cursor.step() {
                Some(trade) => {
                    let _ = rails.position_reconciled_flat(ticket, trade.net_pnl_lamports, trade.exit_ms());
                    entries.entry(addr).or_default().push(trade.entry.decided_ms);
                    last_exit.insert(addr, trade.exit_ms());
                    // Resume on the same grid of decision instants (this
                    // pair's start + k * step_ms), so a policy whose answers
                    // were computed on that grid sees exactly the instants
                    // it was asked about.
                    let pair_start = tape.first_recv_ms().expect("a holding cursor's tape has prints");
                    let resume = trade.exit_ms() + cfg.sim.step_ms;
                    let next_check =
                        pair_start + (resume - pair_start + cfg.sim.step_ms - 1).div_euclid(cfg.sim.step_ms) * cfg.sim.step_ms;
                    out.push(trade);
                    cursors.insert(addr, PairCursor::Flat { next_check_ms: next_check });
                }
                None => {
                    cursors.insert(addr, PairCursor::Holding { ticket, cursor });
                }
            },
            PairCursor::Done => unreachable!("Done cursors are never due"),
        }
    }
    out
}

// ── Reporting ───────────────────────────────────────────────────────────────

/// Trades by when the decision to enter was made.
pub fn split_at(trades: &[SimTrade], split_ms: i64) -> (Vec<&SimTrade>, Vec<&SimTrade>) {
    trades.iter().partition(|t| t.entry.decided_ms < split_ms)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SimSummary {
    pub trades: usize,
    pub wins: usize,
    pub net_total_lamports: i64,
    pub mean_net_lamports: f64,
    pub median_net_lamports: f64,
    pub mean_net_pct: f64,
    pub best_lamports: i64,
    pub worst_lamports: i64,
    pub fees_lamports: u64,
    pub impact_lamports: u64,
    pub latency_lamports: u64,
    pub adverse_lamports: u64,
    /// Stale exits a REST confirmation prevented, summed over the trades.
    pub confirmed_marks: usize,
    pub mean_hold_ms: f64,
    /// Exit target → how many trades hit it. The per-target hit rates the
    /// transfer test compares against live trades.
    pub exit_hits: BTreeMap<&'static str, usize>,
    /// Trades cut short by a recorder gap. Not in any figure above.
    pub cut_by_gap: usize,
}

/// Statistics over the trades that ran to a real exit. Trades cut by a
/// recorder gap are counted, and excluded: their outcome is unknown.
pub fn summarize(all: &[&SimTrade]) -> SimSummary {
    let cut_by_gap = all.iter().filter(|t| t.cut_by_gap).count();
    let trades: Vec<&SimTrade> = all.iter().copied().filter(|t| !t.cut_by_gap).collect();
    let n = trades.len();
    if n == 0 {
        return SimSummary { cut_by_gap, ..SimSummary::default() };
    }
    let mut nets: Vec<i64> = trades.iter().map(|t| t.net_pnl_lamports).collect();
    nets.sort_unstable();
    let median = if n % 2 == 1 {
        nets[n / 2] as f64
    } else {
        (nets[n / 2 - 1] + nets[n / 2]) as f64 / 2.0
    };
    let mut exit_hits = BTreeMap::new();
    for t in &trades {
        let hit: BTreeSet<&'static str> = t.exits.iter().map(|f| f.reason).collect();
        for r in hit {
            *exit_hits.entry(r).or_default() += 1;
        }
    }
    let total: i64 = nets.iter().sum();
    SimSummary {
        trades: n,
        wins: trades.iter().filter(|t| t.net_pnl_lamports > 0).count(),
        net_total_lamports: total,
        mean_net_lamports: total as f64 / n as f64,
        median_net_lamports: median,
        mean_net_pct: trades.iter().map(|t| t.net_pct()).sum::<f64>() / n as f64,
        best_lamports: *nets.last().unwrap(),
        worst_lamports: nets[0],
        fees_lamports: trades.iter().map(|t| t.fees_lamports).sum(),
        impact_lamports: trades.iter().map(|t| t.impact_lamports).sum(),
        latency_lamports: trades.iter().map(|t| t.latency_lamports).sum(),
        adverse_lamports: trades.iter().map(|t| t.adverse_lamports).sum(),
        confirmed_marks: trades.iter().map(|t| t.confirmed_marks).sum(),
        mean_hold_ms: trades.iter().map(|t| t.hold_ms as f64).sum::<f64>() / n as f64,
        exit_hits,
        cut_by_gap,
    }
}

/// One row per trade, for a spreadsheet. Every learning-layer field the tape
/// can supply; market cap is absent because prints carry no supply.
pub fn to_csv(trades: &[SimTrade]) -> String {
    let mut s = String::from(
        "pair,entry_decided_ms,entry_filled_ms,entry_price_sol,entry_effective_sol,entry_pool_sol,\
         exit_filled_ms,exit_price_sol,exit_pool_sol,exit_reasons,hold_s,cost_basis_sol,fees_sol,\
         impact_sol,latency_sol,adverse_sol,net_pnl_sol,net_pct,mfe_pct,mae_pct,cut_by_gap\n",
    );
    for t in trades {
        let last = t.exits.last();
        let reasons: Vec<&str> = t.exits.iter().map(|f| f.reason).collect();
        let pct = |bps: Option<i64>| bps.map_or(String::new(), |b| format!("{:.2}", b as f64 / 100.0));
        s.push_str(&format!(
            "{},{},{},{:.6e},{:.6e},{:.3},{},{:.6e},{:.3},{},{:.1},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.2},{},{},{}\n",
            t.pair_address,
            t.entry.decided_ms,
            t.entry.filled_ms,
            t.entry.print_sol,
            t.entry.effective_sol,
            t.entry.pool_sol_reserve,
            t.exit_ms(),
            last.map_or(0.0, |f| f.effective_sol),
            last.map_or(0.0, |f| f.pool_sol_reserve),
            reasons.join("|"),
            t.hold_ms as f64 / 1000.0,
            lamports_to_sol(t.cost_basis_lamports),
            lamports_to_sol(t.fees_lamports),
            lamports_to_sol(t.impact_lamports),
            lamports_to_sol(t.latency_lamports),
            lamports_to_sol(t.adverse_lamports),
            t.net_pnl_lamports as f64 / 1e9,
            t.net_pct() * 100.0,
            pct(t.mfe_bps),
            pct(t.mae_bps),
            t.cut_by_gap,
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tape::decode::{PoolEvent, PoolEventKind, Side as TSide, Trade};

    const T0: i64 = 1_789_953_000_000;
    const POOL_SOL: f64 = 100.0;
    const POOL_TOK: f64 = 1.0e8;

    fn print(ts: i64, price: f64) -> (i64, Trade) {
        (
            ts,
            Trade {
                signature: format!("s{ts}"),
                // Spread across wallets: one wallet holding every print would
                // (correctly) trip `holder_concentration`.
                wallet: format!("w{}", ts % 17),
                ts_ms: ts,
                side: TSide::Buy,
                price_sol: price,
                price_usd: price * 112.0,
                size_sol: 0.1,
                size_usd: 11.2,
                tokens: 0.1 / price,
                pool_sol_reserve: POOL_SOL,
                pool_token_reserve: POOL_TOK,
                venue_id: 1,
                priority_fee_sol: 0.00002,
                unknown_11: 0.0,
            },
        )
    }

    /// A tape from `(seconds after T0, price multiple of 1e-6)` points.
    fn tape(points: &[(i64, f64)]) -> PairTape {
        PairTape {
            pair_address: "PAIR".into(),
            trades: points.iter().map(|&(s, m)| print(T0 + s * 1000, m * 1e-6)).collect(),
            lp_burned_pct: Some(100.0),
            ..Default::default()
        }
    }

    fn tape_named(addr: &str, points: &[(i64, f64)]) -> PairTape {
        PairTape { pair_address: addr.into(), ..tape(points) }
    }

    fn with_removal(mut tp: PairTape, at_s: i64) -> PairTape {
        let at = T0 + at_s * 1000;
        tp.pool_events.push((at, PoolEvent {
            signature: "rug".into(),
            ts_ms: at,
            kind: PoolEventKind::LiquidityRemoved,
            sol: 95.0,
            tokens: 8.8e8,
            venue_id: 4,
        }));
        tp
    }

    fn cfg(stale: bool) -> SimConfig {
        SimConfig {
            clip_lamports: 250_000_000,
            cost: CostModel::default(),
            risk: RiskParams::default(),
            exit: ExitParams::default(),
            liveness: LivenessParams::default(),
            sim: SimParams {
                step_ms: 1_000,
                stale_exit_on_gap: stale,
                lookback_ms: 0,
                adverse_vol_frac: 0.0,
                ..SimParams::default()
            },
        }
    }

    /// Recorder coverage from `T0` to `T0 + secs`.
    fn covered(secs: i64) -> Coverage {
        Coverage::whole((T0, T0 + secs * 1000))
    }

    fn sim(tp: &PairTape, at_s: i64, stale: bool, cov_s: i64) -> Vec<SimTrade> {
        simulate_pair(tp, &mut enter_once(at_s), &cfg(stale), &covered(cov_s))
    }

    /// Enter once, at `at_s` seconds.
    fn enter_once(at_s: i64) -> impl FnMut(&PairTape, i64, &[i64], Option<i64>) -> Option<String> {
        move |_, now, entries, _| (entries.is_empty() && now >= T0 + at_s * 1000).then(|| "{}".to_string())
    }

    /// Prints every `every` seconds from `from` to `to`, at a fixed multiple.
    fn flat(from: i64, to: i64, every: i64, m: f64) -> Vec<(i64, f64)> {
        (from..=to).step_by(every as usize).map(|s| (s, m)).collect()
    }

    #[test]
    fn entry_fills_at_the_pool_state_after_latency_worse_mark_plus_impact_and_fees() {
        let tp = tape(&[(0, 1.0), (1, 1.0), (2, 1.05), (3, 1.10), (5, 1.10)]);
        let trades = sim(&tp, 1, false, 60);
        let e = &trades[0].entry;
        assert_eq!(e.decided_ms, T0 + 1_000);
        assert_eq!(e.filled_ms, T0 + 3_000, "decision + 2 s");
        assert!((e.print_sol - 1.10e-6).abs() < 1e-15, "pool state at the fill instant");
        let impact = 0.25 / POOL_SOL;
        assert!((e.effective_sol - 1.10e-6 * (1.0 + impact)).abs() < 1e-15, "worse mark, then own impact");
        assert_eq!(e.fee_lamports, 8_455_000);
        assert_eq!(trades[0].cost_basis_lamports, 258_455_000);
        assert!(e.latency_lamports > 0, "the price ran 10% while the order was in flight");
    }

    fn with_adverse(frac: f64) -> SimConfig {
        let mut c = cfg(false);
        c.sim.adverse_vol_frac = frac;
        c
    }

    /// Chasing a rise: the buy fills worse by 10% of the minute's realized
    /// volatility, and the penalty is charged as its own cost.
    #[test]
    fn a_buy_into_a_rise_pays_the_adverse_selection_penalty() {
        let pts: Vec<_> = [(0, 1.0), (10, 1.1), (20, 1.2), (30, 1.3), (40, 1.4), (50, 1.5)]
            .into_iter()
            .chain(flat(61, 90, 2, 1.5))
            .collect();
        let run = |c: &SimConfig| simulate_pair(&tape(&pts), &mut enter_once(61), c, &covered(120)).remove(0);
        let (base, hit) = (run(&with_adverse(0.0)), run(&with_adverse(0.10)));
        assert_eq!(base.entry.adverse_lamports, 0);
        assert!(hit.entry.adverse_lamports > 0);
        let prices = [1.0, 1.1, 1.2, 1.3, 1.4, 1.5].map(|m| m * 1e-6);
        let penalty = 0.10 * realized_vol(&prices).0;
        let ratio = hit.entry.effective_sol / base.entry.effective_sol;
        assert!((ratio - (1.0 + penalty)).abs() < 1e-12, "ratio {ratio}, penalty {penalty}");
        assert_eq!(hit.adverse_lamports, hit.entry.adverse_lamports, "the trade carries the entry's penalty");
        assert!(hit.net_pnl_lamports < base.net_pnl_lamports);
    }

    #[test]
    fn a_buy_into_a_fall_pays_no_adverse_selection_penalty() {
        let pts: Vec<_> = [(0, 1.5), (10, 1.4), (20, 1.3), (30, 1.2), (40, 1.1), (50, 1.0)]
            .into_iter()
            .chain(flat(61, 90, 2, 1.0))
            .collect();
        let run = |c: &SimConfig| simulate_pair(&tape(&pts), &mut enter_once(61), c, &covered(120)).remove(0);
        let (base, hit) = (run(&with_adverse(0.0)), run(&with_adverse(0.10)));
        assert_eq!(hit.entry.adverse_lamports, 0);
        assert_eq!(hit.entry.effective_sol, base.entry.effective_sol);
    }

    /// The bug the first 30-minute tape exposed: fills landing minutes after
    /// the decision because the next print came minutes later. The price of a
    /// quiet pool is its last print.
    #[test]
    fn a_quiet_pool_fills_at_its_last_price_not_at_a_print_minutes_later() {
        let tp = tape(&[(0, 1.0), (1, 1.0), (200, 3.0), (205, 3.0)]);
        let e = &sim(&tp, 1, false, 300)[0].entry;
        assert_eq!(e.filled_ms, T0 + 3_000);
        assert!((e.print_sol - 1.0e-6).abs() < 1e-15, "no one traded: the price is still the last print");
    }

    /// Regression for the negative hold: the pool was quiet for 30 s before
    /// the fill, so the stale clock pointed into the past.
    #[test]
    fn an_exit_is_never_decided_before_the_position_exists() {
        let pts: Vec<_> = [(0, 1.0), (1, 1.0)].into_iter().chain(flat(40, 60, 2, 1.0)).collect();
        let mut policy = |_: &PairTape, now: i64, e: &[i64], _: Option<i64>| (e.is_empty() && now >= T0 + 30_000).then(|| "{}".to_string());
        let t = &simulate_pair(&tape(&pts), &mut policy, &cfg(true), &covered(120))[0];
        assert!(t.exits[0].decided_ms >= t.entry.filled_ms, "decided {} before filled {}", t.exits[0].decided_ms, t.entry.filled_ms);
        assert!(t.hold_ms >= 0);
    }

    #[test]
    fn a_sell_into_a_deep_pool_costs_little_impact_whatever_field_10_says() {
        let mut tp = tape(&[(0, 1.0), (1, 1.0), (3, 1.0), (6, 0.7), (8, 0.7), (10, 0.7)]);
        for (_, tr) in tp.trades.iter_mut() {
            tr.pool_token_reserve = 5.3e-5; // the USD price, as on many live pools
        }
        let t = &sim(&tp, 1, false, 60)[0];
        let exit = t.exits.last().unwrap();
        assert!(exit.lamports > 150_000_000, "a 0.25 SOL position is not sold for ~nothing: {}", exit.lamports);
        assert!(exit.impact_lamports < 3_000_000, "impact {} lamports on a 100 SOL pool", exit.impact_lamports);
    }

    #[test]
    fn an_lp_fee_is_charged_on_both_legs_when_asked_for() {
        let pts: Vec<_> = [(0, 1.0), (1, 1.0), (3, 1.0), (6, 0.7)].into_iter().chain(flat(8, 20, 2, 0.7)).collect();
        let base = &sim(&tape(&pts), 1, false, 60)[0];
        let mut c = cfg(false);
        c.sim.lp_fee_rate = 0.01;
        let fee = &simulate_pair(&tape(&pts), &mut enter_once(1), &c, &covered(60))[0];
        assert_eq!(fee.entry.fee_lamports - base.entry.fee_lamports, 2_500_000, "1% of the 0.25 SOL buy");
        assert!(fee.net_pnl_lamports < base.net_pnl_lamports);
    }

    #[test]
    fn a_runner_banks_half_then_trails_out_and_nets_a_profit() {
        let mut pts = vec![(0, 1.0), (1, 1.0), (3, 1.0)];
        for (i, m) in [1.2, 1.5, 1.8, 2.4, 3.0, 2.8, 2.5, 2.4, 2.3].iter().enumerate() {
            pts.push((5 + i as i64 * 5, *m));
        }
        pts.extend(flat(50, 60, 2, 2.3));
        let t = &sim(&tape(&pts), 1, false, 120)[0];
        let reasons: Vec<&str> = t.exits.iter().map(|f| f.reason).collect();
        assert_eq!(reasons, vec!["partial_profit", "trailing_stop"]);
        assert!(t.net_pnl_lamports > 0, "net {}", t.net_pnl_lamports);
        assert!(!t.cut_by_gap);
        // The price tripled, but average cost carries the entry fee and the
        // buy's own impact, so the peak is ~+189% over it, not +200%.
        let avg = lamports_to_sol(t.cost_basis_lamports) / t.entry.tokens;
        let expected = ((3.0e-6 / avg - 1.0) * 10_000.0).round() as i64;
        assert_eq!(t.mfe_bps, Some(expected));
        assert_eq!(expected / 100, 189);
    }

    #[test]
    fn a_loser_is_cut_by_the_hard_stop_and_costs_more_than_a_quarter() {
        let pts: Vec<_> = [(0, 1.0), (1, 1.0), (3, 1.0), (6, 0.9), (9, 0.8), (12, 0.74), (15, 0.70)]
            .into_iter()
            .chain(flat(17, 30, 2, 0.70))
            .collect();
        let t = &sim(&tape(&pts), 1, false, 60)[0];
        assert_eq!(t.final_reason(), "hard_stop");
        let loss = -t.net_pnl_lamports;
        assert!(loss > 62_500_000, "fees and slippage come on top of 25%: lost {loss}");
        assert!(loss < 100_000_000, "but it is still bounded: lost {loss}");
    }

    #[test]
    fn a_print_gap_longer_than_the_mark_age_forces_a_stale_exit_only_when_the_rule_is_on() {
        let mut pts = vec![(0, 1.0), (1, 1.0), (3, 1.0), (5, 1.02)];
        pts.push((25, 1.03)); // 20 s without a print, recorder still running
        pts.extend(flat(27, 40, 2, 1.03));
        let on = &sim(&tape(&pts), 1, true, 60)[0];
        assert_eq!(on.final_reason(), "stale_mark");
        assert_eq!(on.exits[0].decided_ms, T0 + 5_000 + 10_001, "decided the moment the mark aged out");
        assert_eq!(on.exits[0].filled_ms, T0 + 5_000 + 10_001 + 2_000, "filled 2 s later, at the pool's state");

        let off = &sim(&tape(&pts), 1, false, 60)[0];
        assert!(off.cut_by_gap, "no stale rule: still open when the recording ended");
    }

    /// `(seconds after T0, price multiple)` REST confirmations on a tape.
    fn with_confirms(mut tp: PairTape, points: &[(i64, f64)]) -> PairTape {
        tp.confirmations = points.iter().map(|&(s, m)| (T0 + s * 1000, m * 1e-6)).collect();
        tp
    }

    /// TODOS #9: the pool is quiet, not dead. A confirmation that agrees with
    /// the mark refreshes it, and the position that `StaleMark` would have
    /// sold for a full round trip stays open.
    #[test]
    fn an_agreeing_confirmation_keeps_a_quiet_pair_out_of_a_stale_exit() {
        // Prints stop at 5 s; the mark ages out at 15 s without confirmation.
        let pts = vec![(0, 1.0), (1, 1.0), (3, 1.0), (5, 1.0), (40, 1.2), (42, 1.2), (44, 1.2)];
        let bare = &sim(&tape(&pts), 1, true, 60)[0];
        assert_eq!(bare.final_reason(), "stale_mark", "no confirmation: sold on silence");
        assert_eq!(bare.exits[0].decided_ms, T0 + 5_000 + 10_001, "10 s after the last print, the mark aged out");
        assert_eq!(bare.confirmed_marks, 0);

        // A confirmation every 3 s through the silence, at the mark's own price.
        let confirms: Vec<(i64, f64)> = (6..=39).step_by(3).map(|s| (s, 1.0)).collect();
        let tp = with_confirms(tape(&pts), &confirms);
        let t = &simulate_pair(&tp, &mut enter_once(1), &cfg(true), &covered(60))[0];
        assert!(t.confirmed_marks > 0, "the confirmations were used");
        assert!(
            t.exits[0].decided_ms >= T0 + 40_000,
            "held past the 35 s of silence and out to the next print, decided at {}",
            t.exits[0].decided_ms - T0
        );
        assert!(t.hold_ms > bare.hold_ms, "held through the silence instead of being sold out of it");
    }

    /// Agreement only. A price that has moved is not a confirmation: the feed
    /// really did miss something, and the exit stands.
    #[test]
    fn a_disagreeing_confirmation_confirms_nothing() {
        let pts = vec![(0, 1.0), (1, 1.0), (3, 1.0), (5, 1.0), (40, 1.2), (42, 1.2), (44, 1.2)];
        let confirms: Vec<(i64, f64)> = (6..=39).step_by(3).map(|s| (s, 1.3)).collect();
        let t = &simulate_pair(&with_confirms(tape(&pts), &confirms), &mut enter_once(1), &cfg(true), &covered(60))[0];
        assert_eq!(t.final_reason(), "stale_mark");
        assert_eq!(t.confirmed_marks, 0);
    }

    /// The switch that measures what the confirmations are worth.
    #[test]
    fn confirmations_can_be_turned_off() {
        let pts = vec![(0, 1.0), (1, 1.0), (3, 1.0), (5, 1.0), (40, 1.2), (42, 1.2), (44, 1.2)];
        let confirms: Vec<(i64, f64)> = (6..=39).step_by(3).map(|s| (s, 1.0)).collect();
        let tp = with_confirms(tape(&pts), &confirms);
        let mut c = cfg(true);
        c.sim.use_confirmations = false;
        let t = &simulate_pair(&tp, &mut enter_once(1), &c, &covered(60))[0];
        assert_eq!(t.final_reason(), "stale_mark");
        assert_eq!(t.confirmed_marks, 0);
    }

    #[test]
    fn a_flat_position_is_closed_at_max_hold() {
        let pts: Vec<_> = [(0, 1.0), (1, 1.0)].into_iter().chain(flat(3, 40 * 60, 5, 1.05)).collect();
        let t = &sim(&tape(&pts), 1, true, 41 * 60)[0];
        assert_eq!(t.final_reason(), "max_hold");
        assert_eq!(t.hold_ms, 30 * 60_000 + 2_000, "decided at 30:00, filled 2 s later");
    }

    #[test]
    fn a_recorder_gap_cuts_the_trade_and_the_summary_leaves_it_out() {
        let pts: Vec<_> = [(0, 1.0), (1, 1.0), (3, 1.0), (6, 1.05), (9, 1.08)].into();
        // Recorder coverage ends at 10 s.
        let t = &sim(&tape(&pts), 1, false, 10)[0];
        assert!(t.cut_by_gap);
        assert_eq!(t.final_reason(), "coverage_gap");
        assert_eq!(t.exit_ms(), T0 + 10_000);
        let s = summarize(&[t]);
        assert_eq!((s.trades, s.cut_by_gap), (0, 1), "unknown outcomes are counted, never averaged in");
    }

    #[test]
    fn nothing_is_entered_unless_lookback_and_fill_are_recorded_time() {
        let pts: Vec<_> = flat(0, 700, 5, 1.0);
        let cov = Coverage::from_gaps((T0, T0 + 700_000), &[(T0 + 100_000, T0 + 400_000)]);
        let mut c = cfg(false);
        c.sim.lookback_ms = 200_000;
        let mut policy = |_: &PairTape, _: i64, e: &[i64], _: Option<i64>| e.is_empty().then(|| "{}".to_string());
        let trades = simulate_pair(&tape(&pts), &mut policy, &c, &cov);
        // Earliest legal decision: 200 s of lookback after the gap ends at 400 s.
        assert_eq!(trades[0].entry.decided_ms, T0 + 600_000);
    }

    #[test]
    fn no_fill_inside_recorded_time_means_no_trade() {
        let pts = vec![(0, 1.0), (1, 1.0)];
        assert!(sim(&tape(&pts), 1, false, 1).is_empty());
    }

    #[test]
    fn the_policy_sees_its_own_entries_and_last_exit() {
        let pts: Vec<_> = [(0, 1.0), (1, 1.0), (3, 1.0), (6, 0.7)].into_iter().chain(flat(8, 120, 2, 0.7)).collect();
        let mut seen: Vec<(usize, Option<i64>)> = Vec::new();
        let mut policy = |_: &PairTape, now: i64, entries: &[i64], last_exit: Option<i64>| {
            seen.push((entries.len(), last_exit));
            (entries.len() < 2 && now >= T0 + 1_000).then(|| "{}".to_string())
        };
        let trades = simulate_pair(&tape(&pts), &mut policy, &cfg(false), &covered(130));
        assert_eq!(trades.len(), 2);
        assert!(seen.iter().any(|&(n, e)| n == 1 && e.is_some()), "second entry decided with the first's exit known");
    }

    #[test]
    fn pulled_liquidity_with_trading_after_it_exits_at_the_pool_state() {
        let pts: Vec<_> = [(0, 1.0), (1, 1.0), (3, 1.0), (5, 1.1), (8, 1.1), (10, 0.4), (12, 0.35)].into();
        let t = &sim(&with_removal(tape(&pts), 7), 1, false, 60)[0];
        assert_eq!(t.final_reason(), "liquidity_removed");
        assert_eq!(t.exits[0].decided_ms, T0 + 7_000);
        assert_eq!(t.exits[0].filled_ms, T0 + 9_000);
        assert!(t.exits[0].lamports > 0, "a print after the pull: someone could still be sold to");
    }

    #[test]
    fn pulled_liquidity_with_no_trading_after_it_is_booked_at_zero() {
        let pts: Vec<_> = [(0, 1.0), (1, 1.0), (3, 1.0), (5, 1.3), (8, 1.35)].into();
        let t = &sim(&with_removal(tape(&pts), 9), 1, false, 60)[0];
        assert_eq!(t.final_reason(), "liquidity_removed");
        assert_eq!(t.exits[0].lamports, 0, "no one left to sell to");
        assert_eq!(t.net_pnl_lamports, -(t.cost_basis_lamports as i64), "a total loss, not a last-price fill");
        assert!(!t.cut_by_gap);
    }

    #[test]
    fn nothing_is_entered_after_liquidity_was_pulled() {
        let pts: Vec<_> = [(0, 1.0), (1, 1.0), (3, 1.0), (5, 1.0), (8, 1.0)].into();
        let mut policy = |_: &PairTape, _: i64, _: &[i64], _: Option<i64>| Some("{}".to_string());
        assert!(simulate_pair(&with_removal(tape(&pts), 0), &mut policy, &cfg(false), &covered(60)).is_empty());
    }

    #[test]
    fn coverage_is_built_from_gaps_and_splits_by_recorded_time() {
        let cov = Coverage::from_gaps((0, 100), &[(30, 60)]);
        assert_eq!(cov.sessions(), &[(0, 30), (60, 100)]);
        assert!(cov.covers(10, 30));
        assert!(!cov.covers(20, 70), "straddles the gap");
        assert_eq!(cov.session_end(65), Some(100));
        assert_eq!(cov.session_end(45), None);
        assert_eq!(cov.covered_ms(), 70);
        // 70% of 70 ms recorded = 49 ms: 30 in the first session, 19 into the second.
        assert_eq!(cov.time_at_fraction(0.7), 79);
    }

    #[test]
    fn holdout_splits_by_entry_decision() {
        let pts = vec![(0, 1.0), (1, 1.0), (3, 1.0), (5, 1.1)];
        let mut early = sim(&tape(&pts), 1, false, 60);
        let mut late = early.clone();
        late[0].entry.decided_ms = T0 + 80_000;
        early.append(&mut late);
        let (train, hold) = split_at(&early, T0 + 70_000);
        assert_eq!((train.len(), hold.len()), (1, 1));
    }

    #[test]
    fn summary_counts_wins_median_and_exit_target_hits() {
        let pts = vec![(0, 1.0), (1, 1.0), (3, 1.0), (5, 1.1)];
        let base = sim(&tape(&pts), 1, false, 60).remove(0);
        let with = |net: i64, reasons: &[&'static str]| {
            let mut t = base.clone();
            t.cut_by_gap = false;
            t.net_pnl_lamports = net;
            t.exits = reasons.iter().map(|r| SimFill { reason: r, ..base.exits[0].clone() }).collect();
            t
        };
        let trades = [
            with(-80, &["hard_stop"]),
            with(10, &["partial_profit", "trailing_stop"]),
            with(300, &["partial_profit", "partial_profit", "trailing_stop"]),
        ];
        let refs: Vec<&SimTrade> = trades.iter().collect();
        let s = summarize(&refs);
        assert_eq!((s.trades, s.wins), (3, 2));
        assert_eq!(s.median_net_lamports, 10.0);
        assert_eq!(s.net_total_lamports, 230);
        assert_eq!(s.exit_hits.get("partial_profit"), Some(&2), "counted once per trade");
        assert_eq!(s.exit_hits.get("hard_stop"), Some(&1));
        assert_eq!(summarize(&[]), SimSummary::default());
    }

    #[test]
    fn csv_has_a_row_per_trade_with_every_column() {
        let pts = vec![(0, 1.0), (1, 1.0), (3, 1.0), (5, 1.1)];
        let trades = sim(&tape(&pts), 1, false, 60);
        let csv = to_csv(&trades);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].split(',').count(), lines[1].split(',').count());
        assert!(lines[1].starts_with("PAIR,"));
    }

    // ── portfolio-wide simulation (simulate_all, Rails-gated) ──────────────

    #[test]
    fn simulate_all_matches_simulate_pair_for_one_unconstrained_pair() {
        let pts: Vec<_> = [(0, 1.0), (1, 1.0), (3, 1.0)].into_iter().chain(flat(5, 60, 5, 1.1)).collect();
        let tp = tape(&pts);
        let tapes = BTreeMap::from([(tp.pair_address.clone(), tp.clone())]);
        let single = sim(&tp, 1, false, 60);
        let portfolio = simulate_all(&tapes, &mut enter_once(1), &cfg(false), &covered(60));
        assert_eq!(single, portfolio, "the HoldCursor refactor must not change a single pair's economics");
    }

    #[test]
    fn max_concurrent_gates_entries_across_pairs_not_just_within_one() {
        let mut c = cfg(false);
        c.risk = RiskParams { max_concurrent: 1, max_hold_ms: 10_000, ..RiskParams::default() };
        let pts: Vec<_> = [(0, 1.0), (1, 1.0)].into_iter().chain(flat(3, 40, 1, 1.0)).collect();
        let a = tape_named("PAIRA", &pts);
        let b = tape_named("PAIRB", &pts);
        let tapes = BTreeMap::from([(a.pair_address.clone(), a), (b.pair_address.clone(), b)]);

        // Always wants in while flat, on both pairs: whether it gets to is
        // exactly what admission decides.
        let mut policy = |_: &PairTape, _now: i64, entries: &[i64], _last_exit: Option<i64>| {
            entries.is_empty().then(|| "{}".to_string())
        };
        let trades = simulate_all(&tapes, &mut policy, &c, &covered(60));

        let a_trades: Vec<_> = trades.iter().filter(|t| t.pair_address == "PAIRA").collect();
        let b_trades: Vec<_> = trades.iter().filter(|t| t.pair_address == "PAIRB").collect();
        assert_eq!(a_trades.len(), 1);
        assert_eq!(b_trades.len(), 1);
        // One slot: A (the tie-break winner at the shared start instant)
        // holds it, so B cannot open before A's position closes.
        assert!(
            b_trades[0].entry.decided_ms >= a_trades[0].exit_ms(),
            "B entered ({}) before A exited ({}) despite max_concurrent=1",
            b_trades[0].entry.decided_ms,
            a_trades[0].exit_ms()
        );
    }

    #[test]
    fn a_realized_loss_on_one_pair_blocks_a_fresh_entry_on_another() {
        let budget = RiskParams::default().stop_loss_budget_lamports(&CostModel::default());
        let mut c = cfg(false);
        c.risk = RiskParams { max_concurrent: 1, daily_loss_cap_lamports: budget + budget / 2, ..RiskParams::default() };

        let crash: Vec<_> = [(0, 1.0), (1, 1.0), (3, 1.0), (6, 0.9), (9, 0.8), (12, 0.74), (15, 0.70)]
            .into_iter()
            .chain(flat(17, 60, 2, 0.70))
            .collect();
        let a = tape_named("PAIRA", &crash);
        let b = tape_named("PAIRB", &flat(0, 60, 1, 1.0));
        let tapes = BTreeMap::from([(a.pair_address.clone(), a), (b.pair_address.clone(), b)]);

        let mut policy = |_: &PairTape, _now: i64, entries: &[i64], _last_exit: Option<i64>| {
            entries.is_empty().then(|| "{}".to_string())
        };
        let trades = simulate_all(&tapes, &mut policy, &c, &covered(60));

        let a_trades: Vec<_> = trades.iter().filter(|t| t.pair_address == "PAIRA").collect();
        let b_trades: Vec<_> = trades.iter().filter(|t| t.pair_address == "PAIRB").collect();
        assert_eq!(a_trades.len(), 1);
        assert_eq!(a_trades[0].final_reason(), "hard_stop");
        assert!(
            b_trades.is_empty(),
            "A's realized loss plus B's own stop-loss budget should exceed the shared daily cap, so B must never be admitted"
        );
    }
}
