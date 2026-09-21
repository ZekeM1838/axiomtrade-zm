//! Entry gate: a registry of named predicates.
//!
//! # Why a registry and not an if-chain
//!
//! The gate has to do three jobs at once: decide, record every input it looked
//! at, and say which condition blocked. As a branching function the recording
//! becomes hand-maintained bookkeeping, and the day someone adds a condition
//! and forgets a trace line that input becomes permanently undiagnosable.
//!
//! Here each condition is a [`Predicate`] that returns its own verdict **and
//! its own inputs**. The gate runs every predicate — never short-circuiting —
//! and the decision trace is assembled from their outputs. A new condition
//! cannot go unrecorded, because recording is what a predicate *is*.
//!
//! # Three verdicts, not two
//!
//! `Pass | Fail | Unavailable`. A predicate whose input does not exist says
//! so, rather than collapsing silently into a pass or a fail. Each slot carries
//! an [`UnavailablePolicy`] deciding whether a missing input blocks entry.
//!
//! This matters most for the Phase 0 sweep: replaying historical mints, several
//! inputs genuinely do not exist, so `Unavailable` is the normal case. Silent
//! fail-open there would produce a sweep claiming a rule works while its safety
//! checks never ran.
//!
//! # What this gate does and does not know
//!
//! Every threshold here is provisional. The expected-move predicate measures
//! **magnitude only** — realized volatility is symmetric and says nothing about
//! direction. Direction comes from the volume-trend predicate. Whether this
//! combination has any edge is exactly what the Phase 0 out-of-sample sweep
//! exists to establish; nothing in this file asserts that it does.

use crate::cost::CostModel;
use serde_json::{json, Value};

const MS_PER_MINUTE: f64 = 60_000.0;
const MS_PER_DAY: i64 = 86_400_000;

// ─── Verdicts ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Pass,
    Fail { reason: String },
    /// The input needed to decide does not exist. NOT a pass and NOT a fail;
    /// the slot's policy decides what happens.
    Unavailable { why: String },
}

impl Verdict {
    fn tag(&self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Fail { .. } => "fail",
            Verdict::Unavailable { .. } => "unavailable",
        }
    }
    fn detail(&self) -> Option<&str> {
        match self {
            Verdict::Pass => None,
            Verdict::Fail { reason } => Some(reason),
            Verdict::Unavailable { why } => Some(why),
        }
    }
}

/// What a missing input means for entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailablePolicy {
    /// Missing input blocks entry. The default for every short-gate predicate:
    /// on real money, "could not check" is not "checked and fine".
    Strict,
    /// Missing input is recorded but does not block. For nice-to-have signals,
    /// and for replaying history where a source never existed.
    Permissive,
}

impl UnavailablePolicy {
    fn as_str(&self) -> &'static str {
        match self {
            UnavailablePolicy::Strict => "strict",
            UnavailablePolicy::Permissive => "permissive",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PredicateOutput {
    pub name: &'static str,
    pub verdict: Verdict,
    /// Every input this predicate looked at, under its true name and unit.
    pub inputs: Value,
}

pub trait Predicate: Send + Sync {
    fn name(&self) -> &'static str;
    fn evaluate(&self, snap: &CandidateSnapshot, ctx: &GateContext) -> PredicateOutput;
}

// ─── Inputs ──────────────────────────────────────────────────────────────────

/// One print from the tape, reduced to what the gate needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TradePoint {
    pub ts_ms: i64,
    /// SOL per whole token, decimal-adjusted.
    pub price_sol: f64,
    pub size_sol: f64,
    pub is_buy: bool,
}

/// Everything known about one candidate at one instant.
///
/// Every field is `Option` because every field has a way to be missing, and
/// the predicates must be able to say so.
#[derive(Debug, Clone, Default)]
pub struct CandidateSnapshot {
    pub pair_address: String,
    pub mint: String,
    /// From `t:<pair>[9]`. Freshest source.
    pub pool_sol_reserve: Option<f64>,
    /// From `/clipboard-pair-info` `liquiditySol`. Same quantity, less fresh.
    pub liquidity_sol: Option<f64>,
    /// Observed prints, ascending by `ts_ms`.
    pub trades: Vec<TradePoint>,
    /// From `/token-analysis-v2`, which is driven by pairAddress (a wrong
    /// ticker changed its response by one byte).
    pub creator_rug_count: Option<u32>,
    /// Raw string. The vocabulary is UNVERIFIED — see [`CreatorRisk`].
    pub creator_risk_level: Option<String>,
    /// From `/token-info-v2`, as a PERCENT (0-100). Captured value: 23.78.
    pub top10_holders_pct: Option<f64>,
    pub bundlers_hold_pct: Option<f64>,
    pub insiders_hold_pct: Option<f64>,
    pub snipers_hold_pct: Option<f64>,
    pub dev_holds_pct: Option<f64>,
    /// Share of the pool's LP tokens burned, 0-100, from `new_pairs`
    /// (`lp_burned`). 100 means the liquidity cannot be pulled.
    pub lp_burned_pct: Option<f64>,
    /// What the largest holder's exit would do to the price, as a fraction,
    /// reconstructed from the tape's own prints. A **lower bound**: it sees
    /// only supply that traded through the pool while the bot was watching.
    /// See [`crate::tape::holders`].
    pub top_holder_dump: Option<f64>,
    /// The five largest together: a bundle is several wallets, not one.
    pub top5_dump: Option<f64>,
    /// Share of the net supply held by wallets that filled in the pair's
    /// first seconds — the bundle signature. Same lower-bound caveat.
    pub launch_bundle_share: Option<f64>,
    /// Wallets holding a positive net position, for the trace.
    pub holder_wallets: Option<usize>,
}

/// Provisional thresholds. Every one of these is a guess until the Phase 0
/// sweep replaces it with a measured value.
#[derive(Debug, Clone)]
pub struct GateParams {
    pub min_liquidity_sol: f64,
    /// Enter only if `E[R] > gate_multiple · F_total`. 1.0 is the rule as
    /// stated; the old 2.0 was a margin for an E[R] that had no sign.
    pub gate_multiple: f64,
    /// The AMM's own swap fee per leg. **Unmeasured**, so 0 hides it; the
    /// sim's `--lp-fee-pct` sets it.
    pub lp_fee_rate: f64,
    /// Round-trip loss to the market moving while orders are in flight, as a
    /// fraction of the clip. Measured: 0.4865 SOL over 43 simulated round
    /// trips at 0.25 SOL and 2 s (2026-09-21 tape). Scale it if latency moves.
    pub latency_cost_rate: f64,
    /// A buy decided while the price is rising fills worse by this fraction
    /// of the last minute's realized volatility, so the gate charges what the
    /// fill charges. Mirrors `SimParams::adverse_vol_frac`; an assumption.
    pub adverse_vol_frac: f64,
    pub adverse_window_ms: i64,
    /// Refuse a pool whose largest holder could move the price more than this
    /// by selling. 0.145 is the TRAINING-period top-quintile boundary of the
    /// 2026-09-21 study (2,964 training samples): above it entries averaged
    /// -30.8%, against -18.0% in the quintile below. Held-out time agreed and
    /// was worse (-50.5%), which is context, not the reason for the cut.
    pub max_top_holder_dump: f64,
    /// Same for the five largest together, because a bundle is several
    /// wallets. Training top quintile: above 0.291, -31.7% against -15.0%.
    pub max_top5_dump: f64,
    /// Refuse a pool whose launch cohort still holds more than this share of
    /// the supply. PROVISIONAL; mirrors the design's 50% top-10 limit. The
    /// study's signal here is weaker than the dump measures.
    pub max_launch_bundle_share: f64,
    /// Refuse pools whose realized volatility over the vol window is above
    /// this. On the 2026-09-21 study's training period, entries above 0.53
    /// averaged -21% and -34% against -11% below it; held-out time agreed.
    /// Those are the dumps that gap through the hard stop.
    pub max_realized_vol: f64,
    /// Horizon the expected move is scaled to. PROVISIONAL, and new: the
    /// design specified `sqrt(hold/5)` without fixing `hold`. 15 minutes is
    /// the midpoint of the 1-30 minute holds the design anticipates.
    pub horizon_minutes: f64,
    pub vol_window_minutes: f64,
    pub vol_k: f64,
    /// Minimum prints in the vol window before volatility is estimated.
    pub min_ticks_for_vol: usize,
    pub volume_window_minutes: f64,
    pub volume_ratio_min: f64,
    /// Reject at or above this many prior rugs.
    pub max_creator_rugs: u32,
    pub max_top10_pct: f64,
    pub max_entries_per_mint_per_day: usize,
    pub reentry_cooldown_minutes: f64,
    /// Refuse entry when the pool's last print is older than this. Mirrors
    /// `LivenessParams::mark_max_age_ms`: a position opened on a stale mark is
    /// force-exited by `StaleMark` at once, which is a guaranteed round trip.
    pub max_mark_age_ms: i64,
    /// Decision to fill. The exit rails first see the mark when the order
    /// lands, so `fresh_mark` judges its age then: `age + fill_latency_ms`.
    /// Mirrors `SimParams::latency_ms`, and is as provisional.
    pub fill_latency_ms: i64,
}

impl Default for GateParams {
    fn default() -> Self {
        Self {
            min_liquidity_sol: 20.0,
            gate_multiple: 1.0,
            lp_fee_rate: 0.0,
            latency_cost_rate: 0.045,
            max_top_holder_dump: 0.145,
            max_top5_dump: 0.291,
            max_launch_bundle_share: 0.50,
            adverse_vol_frac: 0.10,
            adverse_window_ms: 60_000,
            max_realized_vol: 0.53,
            horizon_minutes: 15.0,
            vol_window_minutes: 5.0,
            vol_k: 1.0,
            min_ticks_for_vol: 10,
            volume_window_minutes: 5.0,
            volume_ratio_min: 2.0,
            max_creator_rugs: 2,
            max_top10_pct: 50.0,
            max_entries_per_mint_per_day: 2,
            reentry_cooldown_minutes: 10.0,
            max_mark_age_ms: 10_000,
            fill_latency_ms: 2_000,
        }
    }
}

pub struct GateContext {
    pub cost: CostModel,
    pub clip_lamports: u64,
    pub now_ms: i64,
    pub params: GateParams,
    /// Entry times for THIS mint, from the journal.
    pub mint_entries_ms: Vec<i64>,
    pub mint_last_exit_ms: Option<i64>,
}

// ─── Predicates ──────────────────────────────────────────────────────────────

fn pool_depth(snap: &CandidateSnapshot) -> Option<(f64, &'static str)> {
    snap.pool_sol_reserve
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v, "t:pair[9]"))
        .or_else(|| {
            snap.liquidity_sol
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|v| (v, "clipboard-pair-info"))
        })
}

/// Pool deep enough to trade the clip without the impact eating the edge.
pub struct Liquidity;

impl Predicate for Liquidity {
    fn name(&self) -> &'static str {
        "liquidity"
    }
    fn evaluate(&self, snap: &CandidateSnapshot, ctx: &GateContext) -> PredicateOutput {
        let min = ctx.params.min_liquidity_sol;
        let (verdict, inputs) = match pool_depth(snap) {
            None => (
                Verdict::Unavailable { why: "no pool reserve or liquidity figure".into() },
                json!({ "min_liquidity_sol": min }),
            ),
            Some((depth, source)) => {
                let v = if depth >= min {
                    Verdict::Pass
                } else {
                    Verdict::Fail { reason: format!("{depth:.2} SOL < {min} SOL floor") }
                };
                (v, json!({ "liquidity_sol": depth, "source": source, "min_liquidity_sol": min }))
            }
        };
        PredicateOutput { name: self.name(), verdict, inputs }
    }
}

/// Realized volatility over the trailing window: `sqrt(sum of squared log returns)`.
///
/// Deliberately NOT the per-tick standard deviation the design literally
/// wrote. Per-tick stdev depends on how often a token trades, so two tokens
/// with identical price paths would score differently if one printed ten
/// times more often. Realized variance sums, so it is insensitive to the tick
/// rate for a diffusive path. Same intent as the design, without that bug.
///
/// Non-positive prices are skipped rather than fed to `ln`.
pub fn realized_vol(prices: &[f64]) -> (f64, usize) {
    let mut sum_sq = 0.0;
    let mut n = 0;
    for w in prices.windows(2) {
        let (a, b) = (w[0], w[1]);
        if a > 0.0 && b > 0.0 && a.is_finite() && b.is_finite() {
            let r = (b / a).ln();
            sum_sq += r * r;
            n += 1;
        }
    }
    (sum_sq.sqrt(), n)
}

/// The pool printed recently enough that a stop can be enforced.
///
/// Added after the first multi-hour simulation: 16 of 25 simulated trades
/// were entries into pools already quiet for 10 s+, which the rails'
/// `StaleMark` then force-exited within seconds. That is not a strategy
/// outcome, it is the entry and exit rules contradicting each other, and it
/// cost a full round trip every time. Once a mark-confirmation source exists
/// (TODOS #9), a confirmed mark should count as fresh here too.
pub struct FreshMark;

impl Predicate for FreshMark {
    fn name(&self) -> &'static str {
        "fresh_mark"
    }
    fn evaluate(&self, snap: &CandidateSnapshot, ctx: &GateContext) -> PredicateOutput {
        let max = ctx.params.max_mark_age_ms;
        let latency = ctx.params.fill_latency_ms;
        let (verdict, inputs) = match snap.trades.last() {
            None => (Verdict::Unavailable { why: "no prints".into() }, json!({ "max_mark_age_ms": max })),
            Some(t) => {
                let age = ctx.now_ms - t.ts_ms;
                let at_fill = age + latency;
                let v = if at_fill <= max {
                    Verdict::Pass
                } else {
                    Verdict::Fail {
                        reason: format!(
                            "last print {:.1}s ago, {:.1}s by the fill > {:.0}s",
                            age as f64 / 1000.0,
                            at_fill as f64 / 1000.0,
                            max as f64 / 1000.0
                        ),
                    }
                };
                (v, json!({ "mark_age_ms": age, "mark_age_at_fill_ms": at_fill, "fill_latency_ms": latency, "max_mark_age_ms": max }))
            }
        };
        PredicateOutput { name: self.name(), verdict, inputs }
    }
}

/// The pool's liquidity cannot be pulled: its LP tokens are 100% burned.
///
/// From the first feature study (3,120 simulated entries on 608 pairs): every
/// liquidity pull landed on a pool whose LP was not fully burned (46% of such
/// entries in training, 22% held out), none on a 100%-burned one (0 of 1,994),
/// and a pulled pool cost -82% on average. Unlike a statistical signal this
/// is mechanical: burned LP tokens cannot be redeemed.
pub struct LiquidityLocked;

impl Predicate for LiquidityLocked {
    fn name(&self) -> &'static str {
        "liquidity_locked"
    }
    fn evaluate(&self, snap: &CandidateSnapshot, _ctx: &GateContext) -> PredicateOutput {
        let verdict = match snap.lp_burned_pct {
            None => Verdict::Unavailable { why: "no launch record (lp_burned) for this pair".into() },
            Some(p) if p >= 100.0 => Verdict::Pass,
            Some(p) => Verdict::Fail { reason: format!("only {p:.0}% of LP burned: liquidity can be pulled") },
        };
        PredicateOutput { name: self.name(), verdict, inputs: json!({ "lp_burned_pct": snap.lp_burned_pct }) }
    }
}

/// The expected return must clear this pool's full round-trip friction:
/// `E[R] > gate_multiple · F_total`, with `F_total` from [`CostModel::friction`].
///
/// `E[R] = vol_k · σ · √(horizon / window) · flow`, where `flow` is the
/// window's net buy share, `(buy − sell) / (buy + sell)` by SOL volume. The
/// volatility sets the size of the move and the flow its sign.
///
/// Until 2026-09-21 E[R] was the volatility alone, with no sign. On the
/// recorded tape it had no relation to the signed return (correlation 0.01),
/// predicted its size (0.58), and was anti-correlated with net P&L (-0.52):
/// the gate was choosing the pools most likely to dump. Signing it and
/// capping volatility at `max_realized_vol` took gate-eligible study entries
/// from -13.0% / -11.4% (training / held out) to -8.5% / -8.4%. Better, not
/// profitable.
pub struct ExpectedMove;

impl Predicate for ExpectedMove {
    fn name(&self) -> &'static str {
        "expected_move"
    }
    fn evaluate(&self, snap: &CandidateSnapshot, ctx: &GateContext) -> PredicateOutput {
        let p = &ctx.params;
        let window_ms = (p.vol_window_minutes * MS_PER_MINUTE) as i64;
        let window_start = ctx.now_ms - window_ms;

        let unavailable = |why: String, inputs: Value| PredicateOutput {
            name: self.name(),
            verdict: Verdict::Unavailable { why },
            inputs,
        };

        let Some((depth, source)) = pool_depth(snap) else {
            return unavailable("no pool depth, cannot price impact".into(), json!({}));
        };

        // Warm-up: the window must be fully observed, not merely partly filled.
        let Some(first) = snap.trades.first() else {
            return unavailable("no trades observed".into(), json!({ "pool_sol": depth }));
        };
        if first.ts_ms > window_start {
            let observed_s = (ctx.now_ms - first.ts_ms) / 1000;
            return unavailable(
                format!(
                    "warm-up: {observed_s}s of history, need {}s",
                    window_ms / 1000
                ),
                json!({ "observed_seconds": observed_s, "window_seconds": window_ms / 1000 }),
            );
        }

        let window: Vec<&TradePoint> =
            snap.trades.iter().filter(|t| t.ts_ms >= window_start && t.ts_ms <= ctx.now_ms).collect();
        let prices: Vec<f64> = window.iter().map(|t| t.price_sol).collect();
        let (rv, returns) = realized_vol(&prices);
        if returns + 1 < p.min_ticks_for_vol {
            return unavailable(
                format!("{} prints in window, need {}", returns + 1, p.min_ticks_for_vol),
                json!({ "prints_in_window": returns + 1, "min_ticks": p.min_ticks_for_vol }),
            );
        }
        let (mut buy, mut sell) = (0.0, 0.0);
        for t in window.iter().filter(|t| t.size_sol.is_finite() && t.size_sol > 0.0) {
            if t.is_buy {
                buy += t.size_sol
            } else {
                sell += t.size_sol
            }
        }
        if buy + sell <= 0.0 {
            return unavailable("no volume in window, no direction".into(), json!({ "pool_sol": depth }));
        }
        let flow = (buy - sell) / (buy + sell);

        let magnitude = p.vol_k * rv * (p.horizon_minutes / p.vol_window_minutes).sqrt();
        let expected = magnitude * flow;
        // The same penalty the fill model charges: chasing a rise costs a
        // slice of the last minute's volatility.
        let recent: Vec<f64> = snap
            .trades
            .iter()
            .filter(|t| t.ts_ms >= ctx.now_ms - p.adverse_window_ms && t.ts_ms <= ctx.now_ms)
            .map(|t| t.price_sol)
            .collect();
        let rising = matches!((recent.first(), recent.last()), (Some(a), Some(b)) if b > a);
        let adverse = if rising { p.adverse_vol_frac * realized_vol(&recent).0 } else { 0.0 };

        let Some(f) = ctx.cost.friction(ctx.clip_lamports, depth, p.lp_fee_rate, p.latency_cost_rate, adverse) else {
            return unavailable("degenerate pool for impact".into(), json!({ "pool_sol": depth }));
        };
        let threshold = p.gate_multiple * f.total();

        let verdict = if rv > p.max_realized_vol {
            Verdict::Fail {
                reason: format!("realized vol {:.2} > cap {:.2}: dumps gap through the stop", rv, p.max_realized_vol),
            }
        } else if expected > threshold {
            Verdict::Pass
        } else {
            Verdict::Fail {
                reason: format!(
                    "expected return {:+.2}% <= F_total {:.2}% x{}",
                    expected * 100.0,
                    f.total() * 100.0,
                    p.gate_multiple
                ),
            }
        };
        PredicateOutput {
            name: self.name(),
            verdict,
            inputs: json!({
                "realized_vol_window": rv,
                "max_realized_vol": p.max_realized_vol,
                "log_returns": returns,
                "move_magnitude": magnitude,
                "buy_volume_sol": buy,
                "sell_volume_sol": sell,
                "net_flow_share": flow,
                "expected_return": expected,
                "friction": f,
                "f_total": f.total(),
                "threshold": threshold,
                "pool_sol": depth,
                "pool_source": source,
                "horizon_minutes": p.horizon_minutes,
                "vol_window_minutes": p.vol_window_minutes,
                "k": p.vol_k,
                "gate_multiple": p.gate_multiple,
            }),
        }
    }
}

/// Recent volume must exceed the preceding window's by a ratio.
///
/// Computed from the tape rather than from `stats-v2`, because the four
/// `stats-v2` windows are captured but their durations are UNVERIFIED — and a
/// "preceding 5 minutes" cannot be recovered from windows of unknown span.
///
/// The rule is on total volume, as designed. Buy and sell volume are recorded
/// separately so the sweep can test a directional variant without re-recording.
pub struct VolumeTrend;

impl Predicate for VolumeTrend {
    fn name(&self) -> &'static str {
        "volume_trend"
    }
    fn evaluate(&self, snap: &CandidateSnapshot, ctx: &GateContext) -> PredicateOutput {
        let p = &ctx.params;
        let w = (p.volume_window_minutes * MS_PER_MINUTE) as i64;
        let recent_start = ctx.now_ms - w;
        let prior_start = ctx.now_ms - 2 * w;

        let Some(first) = snap.trades.first() else {
            return PredicateOutput {
                name: self.name(),
                verdict: Verdict::Unavailable { why: "no trades observed".into() },
                inputs: json!({}),
            };
        };
        if first.ts_ms > prior_start {
            let observed_s = (ctx.now_ms - first.ts_ms) / 1000;
            return PredicateOutput {
                name: self.name(),
                verdict: Verdict::Unavailable {
                    why: format!("warm-up: {observed_s}s of history, need {}s", 2 * w / 1000),
                },
                inputs: json!({ "observed_seconds": observed_s }),
            };
        }

        let (mut recent, mut prior) = (0.0, 0.0);
        let (mut recent_buy, mut recent_sell) = (0.0, 0.0);
        for t in &snap.trades {
            if t.ts_ms > ctx.now_ms || !t.size_sol.is_finite() || t.size_sol < 0.0 {
                continue;
            }
            if t.ts_ms >= recent_start {
                recent += t.size_sol;
                if t.is_buy {
                    recent_buy += t.size_sol
                } else {
                    recent_sell += t.size_sol
                }
            } else if t.ts_ms >= prior_start {
                prior += t.size_sol;
            }
        }

        let ratio = if prior > 0.0 { Some(recent / prior) } else { None };
        let verdict = match ratio {
            Some(r) if r >= p.volume_ratio_min => Verdict::Pass,
            Some(r) => Verdict::Fail {
                reason: format!("volume ratio {r:.2} < {}", p.volume_ratio_min),
            },
            // Prior window empty but the token existed: dead-to-active is a
            // rising trend, and dividing by zero is not a reason to reject it.
            None if recent > 0.0 => Verdict::Pass,
            None => Verdict::Fail { reason: "no volume in either window".into() },
        };
        PredicateOutput {
            name: self.name(),
            verdict,
            inputs: json!({
                "recent_volume_sol": recent,
                "prior_volume_sol": prior,
                // JSON cannot hold infinity, so an empty prior window is named.
                "ratio": ratio.map(Value::from).unwrap_or_else(|| Value::from("prior_empty")),
                "recent_buy_volume_sol": recent_buy,
                "recent_sell_volume_sol": recent_sell,
                "ratio_min": p.volume_ratio_min,
                "window_minutes": p.volume_window_minutes,
            }),
        }
    }
}

/// The v1 "narrative" input: who launched this.
///
/// Rug count is the primary signal. Risk level is secondary and its
/// vocabulary is UNVERIFIED against a live payload, so only a value containing
/// "high" is treated as disqualifying and the raw string is always recorded.
pub struct CreatorRisk;

impl Predicate for CreatorRisk {
    fn name(&self) -> &'static str {
        "creator_risk"
    }
    fn evaluate(&self, snap: &CandidateSnapshot, ctx: &GateContext) -> PredicateOutput {
        let max = ctx.params.max_creator_rugs;
        let level = snap.creator_risk_level.clone();
        let inputs = json!({
            "creator_rug_count": snap.creator_rug_count,
            "creator_risk_level": level,
            "max_creator_rugs": max,
        });
        let verdict = match snap.creator_rug_count {
            None => Verdict::Unavailable { why: "no creator analysis".into() },
            Some(n) if n >= max => Verdict::Fail { reason: format!("creator has {n} prior rugs") },
            Some(_) => match &level {
                Some(l) if l.to_ascii_lowercase().contains("high") => {
                    Verdict::Fail { reason: format!("creator risk level {l:?}") }
                }
                _ => Verdict::Pass,
            },
        };
        PredicateOutput { name: self.name(), verdict, inputs }
    }
}

/// Top-10 holder concentration. A crude bundle proxy that is free at t=0.
///
/// Units are PERCENT. A value outside 0-100 is treated as implausible rather
/// than compared, because the likeliest cause is a fraction arriving where a
/// percent was expected — and `0.9` read as a percent would sail through a
/// 50% ceiling that `90%` should have failed.
///
/// UNVERIFIED: whether Axiom's figure excludes the liquidity pool's own
/// holding. The holder table's row 0 is the pool (`isLiquidityPool: 1`).
pub struct Concentration;

impl Predicate for Concentration {
    fn name(&self) -> &'static str {
        "concentration"
    }
    fn evaluate(&self, snap: &CandidateSnapshot, ctx: &GateContext) -> PredicateOutput {
        let max = ctx.params.max_top10_pct;
        let inputs = json!({
            "top10_holders_pct": snap.top10_holders_pct,
            "bundlers_hold_pct": snap.bundlers_hold_pct,
            "insiders_hold_pct": snap.insiders_hold_pct,
            "snipers_hold_pct": snap.snipers_hold_pct,
            "dev_holds_pct": snap.dev_holds_pct,
            "max_top10_pct": max,
        });
        let verdict = match snap.top10_holders_pct {
            None => Verdict::Unavailable { why: "no holder data".into() },
            Some(v) if !v.is_finite() || !(0.0..=100.0).contains(&v) => Verdict::Unavailable {
                why: format!("implausible top-10 value {v} (expected a percent 0-100)"),
            },
            Some(v) if v > max => Verdict::Fail {
                reason: format!("top-10 holders own {v:.1}% > {max}%"),
            },
            Some(_) => Verdict::Pass,
        };
        PredicateOutput { name: self.name(), verdict, inputs }
    }
}

/// Re-entry cap and cooldown for one mint.
///
/// Journal-backed, so it is never `Unavailable` — the journal is the source of
/// truth for what this bot has done.
pub struct Reentry;

impl Predicate for Reentry {
    fn name(&self) -> &'static str {
        "reentry"
    }
    fn evaluate(&self, _snap: &CandidateSnapshot, ctx: &GateContext) -> PredicateOutput {
        let p = &ctx.params;
        // UTC day boundary: absolute, because the counter survives restarts.
        let day_start = ctx.now_ms - ctx.now_ms.rem_euclid(MS_PER_DAY);
        let today = ctx.mint_entries_ms.iter().filter(|t| **t >= day_start).count();
        let cooldown_ms = (p.reentry_cooldown_minutes * MS_PER_MINUTE) as i64;
        let since_exit = ctx.mint_last_exit_ms.map(|e| ctx.now_ms - e);

        let verdict = if today >= p.max_entries_per_mint_per_day {
            Verdict::Fail {
                reason: format!(
                    "{today} entries today, max {}",
                    p.max_entries_per_mint_per_day
                ),
            }
        } else if let Some(s) = since_exit.filter(|s| *s < cooldown_ms) {
            Verdict::Fail {
                reason: format!(
                    "exited {}s ago, cooldown {}s",
                    s / 1000,
                    cooldown_ms / 1000
                ),
            }
        } else {
            Verdict::Pass
        };
        PredicateOutput {
            name: self.name(),
            verdict,
            inputs: json!({
                "entries_today_utc": today,
                "max_entries_per_day": p.max_entries_per_mint_per_day,
                "ms_since_last_exit": since_exit,
                "cooldown_ms": cooldown_ms,
            }),
        }
    }
}

/// One holder must not be able to cross the stop on their own.
///
/// The hard stop is an instruction to sell at a price, and it can only be
/// honoured if someone is there to sell to. On the 2026-09-21 tape the stops
/// set at -25% realized a mean -34.3%, because a single seller moved the
/// price through the level inside one print. This refuses the pool instead of
/// asking the stop to do something it cannot.
///
/// Reconstructed from the tape's own prints (`crate::tape::holders`), so it
/// sees only supply that traded through the pool while the bot was watching.
/// That makes it **reject-only**: a high reading is evidence and blocks, a low
/// reading is not a clearance and is never treated as one.
pub struct HolderConcentration;

impl Predicate for HolderConcentration {
    fn name(&self) -> &'static str {
        "holder_concentration"
    }
    fn evaluate(&self, snap: &CandidateSnapshot, ctx: &GateContext) -> PredicateOutput {
        let p = &ctx.params;
        let inputs = json!({
            "top_holder_dump": snap.top_holder_dump,
            "top5_dump": snap.top5_dump,
            "launch_bundle_share": snap.launch_bundle_share,
            "holder_wallets": snap.holder_wallets,
            "max_top_holder_dump": p.max_top_holder_dump,
            "max_top5_dump": p.max_top5_dump,
            "max_launch_bundle_share": p.max_launch_bundle_share,
            "seen_supply_only": true,
        });
        let verdict = match (snap.top_holder_dump, snap.launch_bundle_share) {
            (None, _) | (_, None) => Verdict::Unavailable { why: "no holder reconstruction for this pair".into() },
            (Some(dump), Some(bundle)) if dump > p.max_top_holder_dump => Verdict::Fail {
                reason: format!(
                    "top holder could move the price {:.0}% > {:.0}% (bundle {:.0}%)",
                    dump * 100.0,
                    p.max_top_holder_dump * 100.0,
                    bundle * 100.0
                ),
            },
            (Some(_), Some(_)) if snap.top5_dump.is_some_and(|d| d > p.max_top5_dump) => Verdict::Fail {
                reason: format!(
                    "top 5 holders could move the price {:.0}% > {:.0}%",
                    snap.top5_dump.unwrap_or_default() * 100.0,
                    p.max_top5_dump * 100.0
                ),
            },
            (Some(_), Some(bundle)) if bundle > p.max_launch_bundle_share => Verdict::Fail {
                reason: format!(
                    "launch cohort still holds {:.0}% > {:.0}% of the supply",
                    bundle * 100.0,
                    p.max_launch_bundle_share * 100.0
                ),
            },
            _ => Verdict::Pass,
        };
        PredicateOutput { name: self.name(), verdict, inputs }
    }
}

// ─── Gate ────────────────────────────────────────────────────────────────────

pub struct Gate {
    slots: Vec<(Box<dyn Predicate>, UnavailablePolicy)>,
}

impl Gate {
    /// The short gate, all Strict: the design's six predicates, plus
    /// `fresh_mark` (entries consistent with the exit rails) and
    /// `liquidity_locked` (no pool whose liquidity can be pulled).
    ///
    /// Six rather than the full ten because the build was reordered so dry-run
    /// and paper trading happen before the heavier signals exist.
    pub fn short_gate() -> Self {
        Self {
            slots: vec![
                (Box::new(Liquidity), UnavailablePolicy::Strict),
                (Box::new(LiquidityLocked), UnavailablePolicy::Strict),
                (Box::new(HolderConcentration), UnavailablePolicy::Strict),
                (Box::new(FreshMark), UnavailablePolicy::Strict),
                (Box::new(VolumeTrend), UnavailablePolicy::Strict),
                (Box::new(ExpectedMove), UnavailablePolicy::Strict),
                (Box::new(CreatorRisk), UnavailablePolicy::Strict),
                (Box::new(Concentration), UnavailablePolicy::Strict),
                (Box::new(Reentry), UnavailablePolicy::Strict),
            ],
        }
    }

    /// Override one predicate's policy — typically to make a data source that
    /// never existed for historical mints permissive during a replay.
    ///
    /// Panics on an unknown name: a typo here would otherwise silently leave
    /// the intended predicate strict.
    pub fn with_policy(mut self, name: &str, policy: UnavailablePolicy) -> Self {
        let slot = self
            .slots
            .iter_mut()
            .find(|(p, _)| p.name() == name)
            .unwrap_or_else(|| panic!("no predicate named {name:?}"));
        slot.1 = policy;
        self
    }

    /// Remove one predicate. The parameter sweep evaluates the gate once per
    /// setting and applies `reentry` per run, because re-entry depends on that
    /// run's own trades while everything else depends only on the tape.
    ///
    /// Panics on an unknown name, like [`Self::with_policy`].
    pub fn without(mut self, name: &str) -> Self {
        let before = self.slots.len();
        self.slots.retain(|(p, _)| p.name() != name);
        assert!(self.slots.len() < before, "no predicate named {name:?} to remove");
        self
    }

    pub fn predicate_names(&self) -> Vec<&'static str> {
        self.slots.iter().map(|(p, _)| p.name()).collect()
    }

    /// One line per predicate, for the startup banner.
    pub fn describe(&self) -> Vec<String> {
        self.slots
            .iter()
            .map(|(p, pol)| format!("{:<14} unavailable={}", p.name(), pol.as_str()))
            .collect()
    }

    /// Run every predicate. Never short-circuits, so the trace always carries
    /// every input even when the first predicate already failed.
    pub fn evaluate(&self, snap: &CandidateSnapshot, ctx: &GateContext) -> GateResult {
        GateResult {
            outputs: self
                .slots
                .iter()
                .map(|(p, pol)| (p.evaluate(snap, ctx), *pol))
                .collect(),
        }
    }
}

pub struct GateResult {
    pub outputs: Vec<(PredicateOutput, UnavailablePolicy)>,
}

impl GateResult {
    fn blocks(o: &PredicateOutput, pol: UnavailablePolicy) -> bool {
        match o.verdict {
            Verdict::Pass => false,
            Verdict::Fail { .. } => true,
            Verdict::Unavailable { .. } => pol == UnavailablePolicy::Strict,
        }
    }

    pub fn entered(&self) -> bool {
        !self.outputs.iter().any(|(o, pol)| Self::blocks(o, *pol))
    }

    pub fn blockers(&self) -> Vec<&'static str> {
        self.outputs
            .iter()
            .filter(|(o, pol)| Self::blocks(o, *pol))
            .map(|(o, _)| o.name)
            .collect()
    }

    /// Predicates that could not run, whatever their policy. Surfaced so a
    /// partial gate is impossible to mistake for a full one.
    pub fn inactive(&self) -> Vec<&'static str> {
        self.outputs
            .iter()
            .filter(|(o, _)| matches!(o.verdict, Verdict::Unavailable { .. }))
            .map(|(o, _)| o.name)
            .collect()
    }

    /// `Entered`, or `RejectedBy(<first blocker>)`.
    ///
    /// A rejection caused by MISSING data is suffixed `:unavailable`, so the
    /// rejection breakdown distinguishes "failed the check" from "could not
    /// check". Blending those two would make a dead data source look like a
    /// strict gate.
    pub fn verdict_string(&self) -> String {
        match self.outputs.iter().find(|(o, pol)| Self::blocks(o, *pol)) {
            None => "Entered".into(),
            Some((o, _)) => match o.verdict {
                Verdict::Unavailable { .. } => format!("RejectedBy({}:unavailable)", o.name),
                _ => format!("RejectedBy({})", o.name),
            },
        }
    }

    /// The decision trace, assembled from predicate outputs rather than
    /// written by hand.
    pub fn inputs_json(&self) -> String {
        let mut map = serde_json::Map::new();
        for (o, pol) in &self.outputs {
            map.insert(
                o.name.to_string(),
                json!({
                    "verdict": o.verdict.tag(),
                    "detail": o.verdict.detail(),
                    "unavailable_policy": pol.as_str(),
                    "inputs": o.inputs,
                }),
            );
        }
        Value::Object(map).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::sol_to_lamports;

    const NOW: i64 = 1_789_953_445_000;
    const MIN: i64 = 60_000;

    fn ctx() -> GateContext {
        GateContext {
            cost: CostModel::default(),
            clip_lamports: sol_to_lamports(0.25),
            now_ms: NOW,
            params: GateParams::default(),
            mint_entries_ms: vec![],
            mint_last_exit_ms: None,
        }
    }

    /// Evenly spaced prints ending at NOW and starting `span_ms` earlier.
    fn path(span_ms: i64, prices: &[f64], size: f64) -> Vec<TradePoint> {
        let n = prices.len() as i64;
        prices
            .iter()
            .enumerate()
            .map(|(i, p)| TradePoint {
                ts_ms: NOW - span_ms + span_ms * i as i64 / (n - 1).max(1),
                price_sol: *p,
                size_sol: size,
                is_buy: i % 2 == 0,
            })
            .collect()
    }

    /// The DONATED pair as captured: liquidity 99.267 SOL, top-10 23.78%.
    fn donated() -> CandidateSnapshot {
        CandidateSnapshot {
            pair_address: "851G7eJBavuNfn3QcU951tDZkQZK17XPLE2jCzuqtEEs".into(),
            mint: "CBLgLg4rjkqqwXuZjR1WAqWet2vR68Vne32J2bFLpump".into(),
            pool_sol_reserve: Some(99.267),
            liquidity_sol: Some(99.267),
            trades: vec![],
            creator_rug_count: Some(0),
            creator_risk_level: Some("low".into()),
            top10_holders_pct: Some(23.782256725545),
            bundlers_hold_pct: Some(0.1737587338861729),
            insiders_hold_pct: Some(3.719394606008798),
            snipers_hold_pct: Some(0.0),
            dev_holds_pct: Some(0.0),
            lp_burned_pct: Some(100.0),
            ..Default::default()
        }
    }

    fn eval(p: &dyn Predicate, s: &CandidateSnapshot) -> Verdict {
        p.evaluate(s, &ctx()).verdict
    }

    // ── Liquidity ────────────────────────────────────────────────────────────

    #[test]
    fn liquidity_passes_fails_and_reports_missing() {
        assert_eq!(eval(&Liquidity, &donated()), Verdict::Pass);

        let mut thin = donated();
        thin.pool_sol_reserve = Some(12.0);
        thin.liquidity_sol = Some(12.0);
        assert!(matches!(eval(&Liquidity, &thin), Verdict::Fail { .. }));

        let mut none = donated();
        none.pool_sol_reserve = None;
        none.liquidity_sol = None;
        assert!(matches!(eval(&Liquidity, &none), Verdict::Unavailable { .. }));
    }

    #[test]
    fn liquidity_prefers_the_streamed_reserve_and_says_so() {
        let mut s = donated();
        s.pool_sol_reserve = Some(30.0);
        s.liquidity_sol = Some(5.0); // stale
        let out = Liquidity.evaluate(&s, &ctx());
        assert_eq!(out.verdict, Verdict::Pass);
        assert_eq!(out.inputs["source"], "t:pair[9]");

        s.pool_sol_reserve = None;
        let out = Liquidity.evaluate(&s, &ctx());
        assert_eq!(out.inputs["source"], "clipboard-pair-info");
    }

    #[test]
    fn liquidity_ignores_nonsense_values_rather_than_trusting_them() {
        let mut s = donated();
        s.pool_sol_reserve = Some(f64::NAN);
        s.liquidity_sol = Some(-3.0);
        assert!(matches!(eval(&Liquidity, &s), Verdict::Unavailable { .. }));
    }

    // ── Realized volatility ──────────────────────────────────────────────────

    #[test]
    fn realized_vol_matches_the_closed_form() {
        // Alternating +/-1%: every log return has magnitude ln(1.01).
        let prices: Vec<f64> = (0..11).map(|i| if i % 2 == 0 { 1.0 } else { 1.01 }).collect();
        let (rv, n) = realized_vol(&prices);
        assert_eq!(n, 10);
        let r = (1.01_f64).ln();
        let expected = (10.0 * r * r).sqrt();
        assert!((rv - expected).abs() < 1e-12, "rv {rv} vs {expected}");
    }

    #[test]
    fn realized_vol_of_a_flat_path_is_zero() {
        assert_eq!(realized_vol(&[1e-6; 20]), (0.0, 19));
    }

    #[test]
    fn realized_vol_skips_non_positive_prices_instead_of_taking_ln_of_zero() {
        let (rv, n) = realized_vol(&[1.0, 0.0, 1.0, -1.0, 1.0]);
        assert!(rv.is_finite());
        assert_eq!(n, 0, "every window touches a non-positive price");
    }

    // ── Expected move ────────────────────────────────────────────────────────

    /// Prints alternating between two prices, `buy_every` of every 4 a buy.
    fn choppy(high: f64, buys_of_4: usize) -> Vec<TradePoint> {
        let prices: Vec<f64> = (0..30).map(|i| if i % 2 == 0 { 1.0e-6 } else { high }).collect();
        let mut t = path(6 * MIN, &prices, 0.1);
        for (i, p) in t.iter_mut().enumerate() {
            p.is_buy = i % 4 < buys_of_4;
        }
        t
    }

    #[test]
    fn a_flat_token_cannot_clear_its_costs() {
        let mut s = donated();
        s.trades = path(6 * MIN, &[1.0e-6; 30], 0.1);
        match eval(&ExpectedMove, &s) {
            Verdict::Fail { reason } => assert!(reason.contains("expected return"), "{reason}"),
            v => panic!("flat token should fail, got {v:?}"),
        }
    }

    #[test]
    fn a_volatile_token_that_is_being_bought_clears_its_costs() {
        let mut s = donated();
        s.trades = choppy(1.05e-6, 3);
        let out = ExpectedMove.evaluate(&s, &ctx());
        assert_eq!(out.verdict, Verdict::Pass, "inputs: {}", out.inputs);
        assert!(out.inputs["expected_return"].as_f64().unwrap() > out.inputs["f_total"].as_f64().unwrap());
    }

    /// The bug the 2026-09-21 tape exposed: volatility has no sign, so a pool
    /// being dumped scored as well as one being bought, and the dumps cost
    /// 61% of the simulated loss. The same swings under net selling now fail.
    #[test]
    fn the_same_volatility_under_net_selling_fails() {
        let mut s = donated();
        s.trades = choppy(1.05e-6, 3);
        let bought = ExpectedMove.evaluate(&s, &ctx());
        s.trades = choppy(1.05e-6, 1);
        let sold = ExpectedMove.evaluate(&s, &ctx());
        assert_eq!(bought.inputs["move_magnitude"], sold.inputs["move_magnitude"], "identical swings");
        assert!(sold.inputs["expected_return"].as_f64().unwrap() < 0.0, "net selling: negative E[R]");
        assert!(matches!(sold.verdict, Verdict::Fail { .. }), "inputs: {}", sold.inputs);
    }

    /// Balanced flow carries no direction, however violent the swings.
    #[test]
    fn swings_with_balanced_flow_expect_almost_nothing() {
        let mut s = donated();
        s.trades = choppy(1.05e-6, 2);
        let out = ExpectedMove.evaluate(&s, &ctx());
        assert!(out.inputs["net_flow_share"].as_f64().unwrap().abs() < 0.05, "inputs: {}", out.inputs);
        assert!(matches!(out.verdict, Verdict::Fail { .. }));
    }

    #[test]
    fn a_pool_above_the_volatility_cap_is_refused_however_hard_it_is_bought() {
        let mut s = donated();
        s.trades = choppy(1.3e-6, 4);
        let out = ExpectedMove.evaluate(&s, &ctx());
        assert!(out.inputs["realized_vol_window"].as_f64().unwrap() > 0.53);
        match out.verdict {
            Verdict::Fail { reason } => assert!(reason.contains("cap"), "{reason}"),
            v => panic!("should hit the cap, got {v:?}"),
        }
    }

    /// `F_total` in the trace carries every term, latency included.
    #[test]
    fn the_threshold_is_the_full_friction() {
        let mut s = donated();
        s.trades = choppy(1.05e-6, 3);
        let out = ExpectedMove.evaluate(&s, &ctx());
        let f = &out.inputs["friction"];
        for term in ["tx_fees", "lp_fees", "impact_entry", "impact_exit", "tip_entry", "tip_exit", "latency"] {
            assert!(f.get(term).is_some(), "{term} missing: {f}");
        }
        assert_eq!(f["latency"].as_f64(), Some(GateParams::default().latency_cost_rate));
        assert_eq!(out.inputs["threshold"], out.inputs["f_total"], "gate_multiple 1: E[R] > F_total exactly");
    }

    /// The same volatility that clears a deep pool can fail a thin one,
    /// because impact raises the bar. This is why the threshold is per-pool.
    #[test]
    fn a_thin_pool_raises_the_bar_for_the_same_volatility() {
        let prices: Vec<f64> =
            (0..30).map(|i| if i % 2 == 0 { 1.0e-6 } else { 1.025e-6 }).collect();

        let mut deep = donated();
        deep.pool_sol_reserve = Some(500.0);
        deep.trades = path(6 * MIN, &prices, 0.1);
        let mut thin = deep.clone();
        thin.pool_sol_reserve = Some(20.0);

        let d = ExpectedMove.evaluate(&deep, &ctx());
        let t = ExpectedMove.evaluate(&thin, &ctx());
        let (dt, tt) = (d.inputs["threshold"].as_f64().unwrap(), t.inputs["threshold"].as_f64().unwrap());
        assert!(tt > dt, "thin threshold {tt} should exceed deep {dt}");
        assert_eq!(
            d.inputs["expected_return"], t.inputs["expected_return"],
            "volatility is identical; only the bar moved"
        );
    }

    #[test]
    fn expected_move_waits_for_a_full_window() {
        let mut s = donated();
        // Only 3 minutes of history against a 5-minute window.
        s.trades = path(3 * MIN, &[1.0e-6; 30], 0.1);
        match eval(&ExpectedMove, &s) {
            Verdict::Unavailable { why } => assert!(why.contains("warm-up"), "{why}"),
            v => panic!("should be warming up, got {v:?}"),
        }
    }

    #[test]
    fn expected_move_needs_enough_prints() {
        let mut s = donated();
        s.trades = path(6 * MIN, &[1.0e-6, 1.1e-6, 1.0e-6], 0.1);
        assert!(matches!(eval(&ExpectedMove, &s), Verdict::Unavailable { .. }));
    }

    #[test]
    fn expected_move_without_a_pool_is_unavailable() {
        let mut s = donated();
        s.pool_sol_reserve = None;
        s.liquidity_sol = None;
        s.trades = path(6 * MIN, &[1.0e-6; 30], 0.1);
        assert!(matches!(eval(&ExpectedMove, &s), Verdict::Unavailable { .. }));
    }

    // ── Volume trend ─────────────────────────────────────────────────────────

    fn two_windows(prior_size: f64, recent_size: f64) -> Vec<TradePoint> {
        let mut t = Vec::new();
        for i in 0..10 {
            t.push(TradePoint {
                ts_ms: NOW - 10 * MIN + i * 25_000,
                price_sol: 1e-6,
                size_sol: prior_size,
                is_buy: true,
            });
        }
        for i in 0..10 {
            t.push(TradePoint {
                ts_ms: NOW - 5 * MIN + i * 25_000,
                price_sol: 1e-6,
                size_sol: recent_size,
                is_buy: i % 3 != 0,
            });
        }
        t
    }

    #[test]
    fn rising_volume_passes_and_flat_volume_fails() {
        let mut s = donated();
        s.trades = two_windows(0.1, 0.3);
        assert_eq!(eval(&VolumeTrend, &s), Verdict::Pass);

        s.trades = two_windows(0.1, 0.15);
        assert!(matches!(eval(&VolumeTrend, &s), Verdict::Fail { .. }));
    }

    #[test]
    fn volume_trend_records_direction_for_the_sweep() {
        let mut s = donated();
        s.trades = two_windows(0.1, 0.3);
        let out = VolumeTrend.evaluate(&s, &ctx());
        let buy = out.inputs["recent_buy_volume_sol"].as_f64().unwrap();
        let sell = out.inputs["recent_sell_volume_sol"].as_f64().unwrap();
        assert!(buy > 0.0 && sell > 0.0);
        assert!((buy + sell - out.inputs["recent_volume_sol"].as_f64().unwrap()).abs() < 1e-12);
    }

    #[test]
    fn empty_prior_window_with_new_volume_is_a_rise_not_a_crash() {
        let mut s = donated();
        s.trades = two_windows(0.0, 0.3);
        let out = VolumeTrend.evaluate(&s, &ctx());
        assert_eq!(out.verdict, Verdict::Pass);
        assert_eq!(out.inputs["ratio"], "prior_empty");
    }

    #[test]
    fn no_volume_at_all_fails() {
        let mut s = donated();
        s.trades = two_windows(0.0, 0.0);
        assert!(matches!(eval(&VolumeTrend, &s), Verdict::Fail { .. }));
    }

    #[test]
    fn volume_trend_needs_two_full_windows() {
        let mut s = donated();
        s.trades = path(7 * MIN, &[1e-6; 20], 0.1);
        assert!(matches!(eval(&VolumeTrend, &s), Verdict::Unavailable { .. }));
    }

    // ── Creator risk ─────────────────────────────────────────────────────────

    #[test]
    fn creator_risk_uses_rug_count_first() {
        assert_eq!(eval(&CreatorRisk, &donated()), Verdict::Pass);

        let mut serial = donated();
        serial.creator_rug_count = Some(2);
        assert!(matches!(eval(&CreatorRisk, &serial), Verdict::Fail { .. }));

        let mut none = donated();
        none.creator_rug_count = None;
        assert!(matches!(eval(&CreatorRisk, &none), Verdict::Unavailable { .. }));
    }

    #[test]
    fn a_high_risk_level_fails_case_insensitively() {
        for lvl in ["High", "HIGH", "very high"] {
            let mut s = donated();
            s.creator_risk_level = Some(lvl.into());
            assert!(matches!(eval(&CreatorRisk, &s), Verdict::Fail { .. }), "{lvl}");
        }
    }

    // ── Concentration ────────────────────────────────────────────────────────

    #[test]
    fn concentration_on_the_captured_token_passes() {
        assert_eq!(eval(&Concentration, &donated()), Verdict::Pass);
        let mut heavy = donated();
        heavy.top10_holders_pct = Some(71.0);
        assert!(matches!(eval(&Concentration, &heavy), Verdict::Fail { .. }));
    }

    #[test]
    fn concentration_rejects_values_that_cannot_be_percents() {
        for bad in [150.0, -1.0, f64::NAN] {
            let mut s = donated();
            s.top10_holders_pct = Some(bad);
            assert!(matches!(eval(&Concentration, &s), Verdict::Unavailable { .. }), "{bad}");
        }
    }

    #[test]
    fn concentration_records_the_precomputed_rigging_figures() {
        let out = Concentration.evaluate(&donated(), &ctx());
        assert_eq!(out.inputs["bundlers_hold_pct"], 0.1737587338861729);
        assert_eq!(out.inputs["insiders_hold_pct"], 3.719394606008798);
    }

    // ── Re-entry ─────────────────────────────────────────────────────────────

    #[test]
    fn reentry_caps_entries_per_utc_day() {
        // NOW is ~77 minutes into its UTC day, so every entry below is
        // unambiguously "today". (An entry 90 minutes back would be yesterday
        // and correctly not count — this test originally tripped on exactly
        // that boundary, which is what the next test covers deliberately.)
        let day_start = NOW - NOW.rem_euclid(MS_PER_DAY);
        assert!(NOW - 40 * MIN > day_start, "test assumes 40 minutes of today exist");

        let mut c = ctx();
        c.mint_entries_ms = vec![NOW - 30 * MIN];
        assert_eq!(Reentry.evaluate(&donated(), &c).verdict, Verdict::Pass);

        c.mint_entries_ms = vec![NOW - 40 * MIN, NOW - 30 * MIN];
        assert!(matches!(Reentry.evaluate(&donated(), &c).verdict, Verdict::Fail { .. }));
    }

    #[test]
    fn yesterdays_entries_do_not_count_against_today() {
        let mut c = ctx();
        let day_start = NOW - NOW.rem_euclid(MS_PER_DAY);
        c.mint_entries_ms = vec![day_start - 1, day_start - 5_000];
        assert_eq!(Reentry.evaluate(&donated(), &c).verdict, Verdict::Pass);
    }

    #[test]
    fn reentry_enforces_the_cooldown() {
        let mut c = ctx();
        c.mint_last_exit_ms = Some(NOW - 5 * MIN);
        assert!(matches!(Reentry.evaluate(&donated(), &c).verdict, Verdict::Fail { .. }));
        c.mint_last_exit_ms = Some(NOW - 11 * MIN);
        assert_eq!(Reentry.evaluate(&donated(), &c).verdict, Verdict::Pass);
    }

    // ── Holder concentration ─────────────────────────────────────────────────

    /// The stop cannot be honoured against a seller big enough to cross it in
    /// one print, so the entry refuses the pool instead.
    #[test]
    fn a_holder_who_could_cross_the_stop_blocks_the_entry() {
        let mut s = donated();
        s.holder_wallets = Some(40);
        s.launch_bundle_share = Some(0.1);

        s.top_holder_dump = Some(0.10);
        assert_eq!(eval(&HolderConcentration, &s), Verdict::Pass, "a holder worth 10% of the pool is survivable");

        s.top_holder_dump = Some(0.40);
        match eval(&HolderConcentration, &s) {
            Verdict::Fail { reason } => assert!(reason.contains("top holder"), "{reason}"),
            v => panic!("should refuse, got {v:?}"),
        }
    }

    /// Many wallets filled at launch and still hold the supply: a bundle, even
    /// though no single wallet is large.
    #[test]
    fn a_launch_bundle_blocks_even_when_no_single_wallet_is_large() {
        let mut s = donated();
        s.holder_wallets = Some(30);
        s.top_holder_dump = Some(0.05);
        s.launch_bundle_share = Some(0.80);
        match eval(&HolderConcentration, &s) {
            Verdict::Fail { reason } => assert!(reason.contains("launch cohort"), "{reason}"),
            v => panic!("should refuse, got {v:?}"),
        }
    }

    /// Reject-only: it sees just the supply that traded on the tape, so a
    /// missing reconstruction is "could not check", never "checked and fine".
    #[test]
    fn no_reconstruction_is_unavailable_not_a_pass() {
        let mut s = donated();
        s.top_holder_dump = None;
        s.launch_bundle_share = None;
        assert!(matches!(eval(&HolderConcentration, &s), Verdict::Unavailable { .. }));
    }

    // ── Gate ─────────────────────────────────────────────────────────────────

    fn tradable() -> CandidateSnapshot {
        let mut s = donated();
        let mut t = two_windows(0.1, 0.3);
        // Make the recent window, which is net bought, volatile enough to
        // clear F_total.
        for (i, p) in t.iter_mut().enumerate() {
            p.price_sol = if i % 2 == 0 { 1.0e-6 } else { 1.12e-6 };
        }
        // A print at NOW: a candidate whose last trade is 75 s old is not
        // clean, because the exit rails would force it straight back out.
        t.push(TradePoint { ts_ms: NOW, price_sol: 1.0e-6, size_sol: 0.3, is_buy: true });
        s.trades = t;
        // Holders spread out, no whale and no launch bundle.
        s.holder_wallets = Some(40);
        s.top_holder_dump = Some(0.05);
        s.launch_bundle_share = Some(0.10);
        s
    }

    #[test]
    fn a_clean_candidate_enters() {
        let r = Gate::short_gate().evaluate(&tradable(), &ctx());
        assert!(r.entered(), "blockers: {:?}\n{}", r.blockers(), r.inputs_json());
        assert_eq!(r.verdict_string(), "Entered");
        assert!(r.inactive().is_empty());
    }

    /// Every predicate runs even when the first one fails, so the trace is
    /// always complete.
    #[test]
    fn the_gate_never_short_circuits() {
        let mut s = tradable();
        s.pool_sol_reserve = Some(1.0);
        s.liquidity_sol = Some(1.0);
        let gate = Gate::short_gate();
        let r = gate.evaluate(&s, &ctx());
        assert!(!r.entered());
        assert_eq!(r.outputs.len(), gate.predicate_names().len());
        assert_eq!(r.verdict_string(), "RejectedBy(liquidity)");
    }

    /// The structural guarantee: every predicate appears in the trace.
    #[test]
    fn every_predicate_appears_in_the_trace() {
        let gate = Gate::short_gate();
        let r = gate.evaluate(&tradable(), &ctx());
        let v: Value = serde_json::from_str(&r.inputs_json()).unwrap();
        for name in gate.predicate_names() {
            assert!(v.get(name).is_some(), "{name} missing from trace");
            assert!(v[name].get("inputs").is_some(), "{name} has no inputs");
        }
    }

    #[test]
    fn missing_data_rejection_is_labelled_differently_from_a_failed_check() {
        let mut s = tradable();
        s.creator_rug_count = None;
        let r = Gate::short_gate().evaluate(&s, &ctx());
        assert_eq!(r.verdict_string(), "RejectedBy(creator_risk:unavailable)");
        assert_eq!(r.inactive(), vec!["creator_risk"]);
    }

    /// Permissive: recorded as inactive, does not block. This is how a replay
    /// over historical mints runs without creator data.
    #[test]
    fn permissive_policy_lets_a_missing_source_through_but_still_reports_it() {
        let mut s = tradable();
        s.creator_rug_count = None;
        let r = Gate::short_gate()
            .with_policy("creator_risk", UnavailablePolicy::Permissive)
            .evaluate(&s, &ctx());
        assert!(r.entered());
        assert_eq!(r.inactive(), vec!["creator_risk"], "still reported as inactive");
        let v: Value = serde_json::from_str(&r.inputs_json()).unwrap();
        assert_eq!(v["creator_risk"]["verdict"], "unavailable");
        assert_eq!(v["creator_risk"]["unavailable_policy"], "permissive");
    }

    #[test]
    #[should_panic(expected = "no predicate named")]
    fn a_typo_in_a_policy_override_panics_instead_of_silently_doing_nothing() {
        let _ = Gate::short_gate().with_policy("creator_rsik", UnavailablePolicy::Permissive);
    }

    #[test]
    fn fresh_mark_refuses_a_pool_that_has_gone_quiet() {
        let mut snap = donated();
        snap.trades = path(5 * MIN, &[1e-6, 1e-6], 0.1);
        assert_eq!(eval(&FreshMark, &snap), Verdict::Pass, "last print at NOW");

        snap.trades.last_mut().unwrap().ts_ms = NOW - 8_000;
        assert_eq!(eval(&FreshMark, &snap), Verdict::Pass, "10 s at the fill is the limit, inclusive");
        snap.trades.last_mut().unwrap().ts_ms = NOW - 8_001;
        assert!(matches!(eval(&FreshMark, &snap), Verdict::Fail { .. }));

        snap.trades.clear();
        assert!(matches!(eval(&FreshMark, &snap), Verdict::Unavailable { .. }));
    }

    /// Regression: the gate judged the mark's age at the decision, the exit
    /// rails at the fill. A print 9 s old passed, was 11 s old once the 2 s
    /// order landed, and `StaleMark` sold it at once: 3 of 45 simulated
    /// trades on the first multi-session tape were that guaranteed round trip.
    #[test]
    fn fresh_mark_judges_the_age_the_order_will_land_at() {
        let mut snap = donated();
        snap.trades = path(5 * MIN, &[1e-6, 1e-6], 0.1);
        snap.trades.last_mut().unwrap().ts_ms = NOW - 9_000;
        assert!(matches!(eval(&FreshMark, &snap), Verdict::Fail { .. }), "9 s now is 11 s at a 2 s fill");

        let mut c = ctx();
        c.params.fill_latency_ms = 0;
        assert_eq!(FreshMark.evaluate(&snap, &c).verdict, Verdict::Pass, "with no delay 9 s is fresh");
    }

    #[test]
    fn without_removes_exactly_one_predicate() {
        let names = Gate::short_gate().without("reentry").predicate_names();
        assert!(!names.contains(&"reentry"));
        assert_eq!(names.len(), Gate::short_gate().predicate_names().len() - 1);
    }

    #[test]
    #[should_panic(expected = "no predicate named")]
    fn without_panics_on_a_typo() {
        let _ = Gate::short_gate().without("rentry");
    }

    #[test]
    fn liquidity_locked_needs_every_lp_token_burned() {
        let mut snap = donated();
        assert_eq!(eval(&LiquidityLocked, &snap), Verdict::Pass);
        snap.lp_burned_pct = Some(11.0);
        assert!(matches!(eval(&LiquidityLocked, &snap), Verdict::Fail { .. }), "11% burned: the rest can be pulled");
        snap.lp_burned_pct = None;
        assert!(matches!(eval(&LiquidityLocked, &snap), Verdict::Unavailable { .. }));
    }

    #[test]
    fn describe_lists_every_predicate_and_its_policy() {
        let lines = Gate::short_gate().describe();
        assert_eq!(lines.len(), 9);
        assert!(lines.iter().all(|l| l.contains("unavailable=strict")));
    }
}
