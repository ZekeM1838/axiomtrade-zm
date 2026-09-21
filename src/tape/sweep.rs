//! Parameter sweep: many rule variants over one tape, judged out of sample.
//!
//! Phase 0.6 of the design. The question it answers is the Phase 0 gate:
//! **does any parameter set clear measured round-trip cost on data it was not
//! chosen on?**
//!
//! # The protocol, and why it is strict
//!
//! Every variant is simulated over the whole tape. Variants are **ranked on
//! the training period only**. The verdict then reads ONE number: the
//! held-out result of the single best training variant.
//!
//! Scanning hundreds of variants reliably finds some that look profitable by
//! chance, and the best of them looks best partly because it was lucky. That
//! is the self-deception this design exists to prevent, moved one layer up.
//! The held-out period was never used to choose anything, so it is the only
//! honest read. "How many variants were positive held out" is printed too,
//! but it is not the verdict: picking the best held-out number after the fact
//! is the same mistake again.
//!
//! # Speed
//!
//! Most of the cost is the gate re-reading history every step. Everything the
//! gate decides except re-entry depends only on the tape and the gate's own
//! settings, so it is computed once per gate setting and shared by every exit
//! variant in that group. Re-entry depends on each run's own trades and is
//! applied per run. Groups run in parallel.

use super::replay::PairTape;
use super::sim::{simulate_all, split_at, summarize, Coverage, SimConfig, SimSummary};
use crate::cost::sol_to_lamports;
use crate::strategy::exit::ExitParams;
use crate::strategy::gate::{
    CandidateSnapshot, Gate, GateContext, GateParams, Predicate, Reentry, UnavailablePolicy, Verdict,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// A partial-profit trigger so high it never fires: "no partial".
pub const NO_PARTIAL: f64 = 1.0e6;

/// One combination of rules.
#[derive(Debug, Clone)]
pub struct Variant {
    pub gate: GateParams,
    pub exit: ExitParams,
    pub clip_sol: f64,
    pub hard_stop: f64,
}

impl Variant {
    pub fn label(&self) -> String {
        let partial = if self.exit.partial_trigger >= NO_PARTIAL {
            "no partial".to_string()
        } else {
            format!("partial +{:.0}%", self.exit.partial_trigger * 100.0)
        };
        format!(
            "gate x{:.1} vol x{:.1} liq {:.0} clip {:.2} | stop -{:.0}% trail {:.0}/{:.0} {partial}",
            self.gate.gate_multiple,
            self.gate.volume_ratio_min,
            self.gate.min_liquidity_sol,
            self.clip_sol,
            self.hard_stop * 100.0,
            self.exit.trail_activation * 100.0,
            self.exit.trail_distance * 100.0,
        )
    }

    /// Everything the cached gate decision depends on. Clip is in it because
    /// the expected-move threshold is priced at the clip's own cost.
    fn gate_key(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.gate.gate_multiple, self.gate.volume_ratio_min, self.gate.min_liquidity_sol, self.clip_sol
        )
    }

    fn config(&self, base: &SimConfig) -> SimConfig {
        let clip = sol_to_lamports(self.clip_sol);
        let mut c = base.clone();
        c.clip_lamports = clip;
        c.risk.clip_lamports = clip;
        c.risk.max_position_lamports = clip;
        c.risk.hard_stop_fraction = self.hard_stop;
        c.exit = self.exit.clone();
        c
    }
}

/// The values each dimension takes. The grid is their cartesian product.
#[derive(Debug, Clone)]
pub struct Axes {
    pub gate_multiple: Vec<f64>,
    pub volume_ratio_min: Vec<f64>,
    pub min_liquidity_sol: Vec<f64>,
    pub clip_sol: Vec<f64>,
    pub hard_stop: Vec<f64>,
    /// `(activation, distance)`.
    pub trail: Vec<(f64, f64)>,
    pub partial_trigger: Vec<f64>,
}

impl Axes {
    /// 864 variants in 72 gate groups.
    ///
    /// Clip size is a dimension because the fixed fee is ~0.006 SOL a side:
    /// 8.4% of a 0.25 SOL round trip, ~3.5% of a 1 SOL one, while impact
    /// grows the other way. It is here to measure that trade-off, **not** as
    /// a recommendation to risk more per trade.
    pub fn standard() -> Self {
        Self {
            gate_multiple: vec![1.0, 1.5, 2.0, 3.0],
            volume_ratio_min: vec![1.5, 2.0, 3.0],
            min_liquidity_sol: vec![20.0, 50.0],
            clip_sol: vec![0.25, 0.5, 1.0],
            hard_stop: vec![0.15, 0.25],
            trail: vec![(0.15, 0.10), (0.25, 0.15), (0.40, 0.20)],
            partial_trigger: vec![0.40, NO_PARTIAL],
        }
    }

    /// A handful, for a fast check that everything runs.
    pub fn quick() -> Self {
        Self {
            gate_multiple: vec![1.5, 2.0],
            volume_ratio_min: vec![2.0],
            min_liquidity_sol: vec![20.0],
            clip_sol: vec![0.25, 1.0],
            hard_stop: vec![0.25],
            trail: vec![(0.25, 0.15)],
            partial_trigger: vec![0.40],
        }
    }

    pub fn len(&self) -> usize {
        self.gate_multiple.len()
            * self.volume_ratio_min.len()
            * self.min_liquidity_sol.len()
            * self.clip_sol.len()
            * self.hard_stop.len()
            * self.trail.len()
            * self.partial_trigger.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn variants(&self, base_gate: &GateParams, base_exit: &ExitParams) -> Vec<Variant> {
        let mut out = Vec::with_capacity(self.len());
        for &gm in &self.gate_multiple {
            for &vr in &self.volume_ratio_min {
                for &liq in &self.min_liquidity_sol {
                    for &clip in &self.clip_sol {
                        for &stop in &self.hard_stop {
                            for &(act, dist) in &self.trail {
                                for &partial in &self.partial_trigger {
                                    let gate = GateParams {
                                        gate_multiple: gm,
                                        volume_ratio_min: vr,
                                        min_liquidity_sol: liq,
                                        ..base_gate.clone()
                                    };
                                    let exit = ExitParams {
                                        trail_activation: act,
                                        trail_distance: dist,
                                        partial_trigger: partial,
                                        ..base_exit.clone()
                                    };
                                    out.push(Variant { gate, exit, clip_sol: clip, hard_stop: stop });
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct VariantResult {
    pub variant: Variant,
    pub train: SimSummary,
    pub holdout: SimSummary,
}

/// pair -> decision instant -> the gate's trace inputs, for every instant the
/// gate (without re-entry) said enter.
type Passes = HashMap<String, HashMap<i64, String>>;

/// The gate as a replay sees it: creator and holder data do not exist in the
/// tape, so those two run permissive (and every report says so).
fn tape_gate() -> Gate {
    Gate::short_gate()
        .with_policy("creator_risk", UnavailablePolicy::Permissive)
        .with_policy("concentration", UnavailablePolicy::Permissive)
}

/// Where the gate, minus re-entry, would enter. Evaluated on exactly the
/// instants the simulator asks about: `start + k * step`, where the lookback
/// and the fill are both recorded time.
fn gate_passes(tapes: &BTreeMap<String, PairTape>, cov: &Coverage, v: &Variant, base: &SimConfig) -> Passes {
    let gate = tape_gate().without("reentry");
    let clip = sol_to_lamports(v.clip_sol);
    let mut out = HashMap::new();
    for (pair, tape) in tapes {
        let (Some(start), Some(end)) = (tape.first_recv_ms(), tape.last_recv_ms()) else { continue };
        let removed = tape.liquidity_removed_at();
        let mut hits = HashMap::new();
        let mut t = start;
        while t <= end {
            if removed.is_some_and(|r| r <= t) {
                break;
            }
            if cov.covers(t - base.sim.lookback_ms, t + base.sim.latency_ms) {
                let ctx = GateContext {
                    cost: base.cost,
                    clip_lamports: clip,
                    now_ms: t,
                    params: v.gate.clone(),
                    mint_entries_ms: Vec::new(),
                    mint_last_exit_ms: None,
                };
                let r = gate.evaluate(&tape.snapshot_at(t), &ctx);
                if r.entered() {
                    hits.insert(t, r.inputs_json());
                }
            }
            t += base.sim.step_ms;
        }
        if !hits.is_empty() {
            out.insert(pair.clone(), hits);
        }
    }
    out
}

fn run_variant(
    tapes: &BTreeMap<String, PairTape>,
    cov: &Coverage,
    v: &Variant,
    base: &SimConfig,
    split_ms: i64,
    passes: &Passes,
) -> VariantResult {
    let cfg = v.config(base);
    let (cost, clip) = (cfg.cost, cfg.clip_lamports);
    let mut policy = |tape: &PairTape, now: i64, entries: &[i64], last_exit: Option<i64>| -> Option<String> {
        let inputs = passes.get(&tape.pair_address)?.get(&now)?;
        let ctx = GateContext {
            cost,
            clip_lamports: clip,
            now_ms: now,
            params: v.gate.clone(),
            mint_entries_ms: entries.to_vec(),
            mint_last_exit_ms: last_exit,
        };
        let reentry = Reentry.evaluate(&CandidateSnapshot::default(), &ctx);
        matches!(reentry.verdict, Verdict::Pass).then(|| inputs.clone())
    };
    let trades = simulate_all(tapes, &mut policy, &cfg, cov);
    let (train, holdout) = split_at(&trades, split_ms);
    VariantResult { variant: v.clone(), train: summarize(&train), holdout: summarize(&holdout) }
}

/// Simulate every variant. `progress(done, total)` is called per gate group.
pub fn run_sweep(
    tapes: &BTreeMap<String, PairTape>,
    cov: &Coverage,
    variants: &[Variant],
    base: &SimConfig,
    split_ms: i64,
    threads: usize,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Vec<VariantResult> {
    let mut by_gate: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, v) in variants.iter().enumerate() {
        by_gate.entry(v.gate_key()).or_default().push(i);
    }
    let groups: Vec<Vec<usize>> = by_gate.into_values().collect();
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<VariantResult>>> = Mutex::new(vec![None; variants.len()]);

    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            s.spawn(|| loop {
                let g = next.fetch_add(1, Ordering::Relaxed);
                let Some(members) = groups.get(g) else { break };
                let passes = gate_passes(tapes, cov, &variants[members[0]], base);
                for &i in members {
                    let r = run_variant(tapes, cov, &variants[i], base, split_ms, &passes);
                    results.lock().expect("results lock")[i] = Some(r);
                }
                progress(done.fetch_add(1, Ordering::Relaxed) + 1, groups.len());
            });
        }
    });

    results.into_inner().expect("results lock").into_iter().map(|r| r.expect("every variant ran")).collect()
}

/// Variants with enough training trades, best training expectancy first.
///
/// Ranked by mean net return on cost basis, not SOL per trade: a 1 SOL clip's
/// losses are bigger in SOL even when smaller as a share of what was put in,
/// and the clip is one of the dimensions being compared. Within a variant the
/// clip is fixed, so the sign is the same either way.
pub fn rank_by_training(results: &[VariantResult], min_train_trades: usize) -> Vec<&VariantResult> {
    let mut ranked: Vec<&VariantResult> = results.iter().filter(|r| r.train.trades >= min_train_trades).collect();
    ranked.sort_by(|a, b| {
        b.train.mean_net_pct.partial_cmp(&a.train.mean_net_pct).unwrap_or(std::cmp::Ordering::Equal)
    });
    ranked
}

/// The Phase 0 gate, answered.
#[derive(Debug, Clone, PartialEq)]
pub struct Phase0Verdict {
    pub variants: usize,
    /// Variants with enough training trades to be ranked at all.
    pub eligible: usize,
    pub positive_in_training: usize,
    /// Positive in BOTH periods. Context only, never the verdict.
    pub positive_in_both: usize,
    /// The best training variant's label, if any was eligible.
    pub chosen: Option<String>,
    pub passes: bool,
    pub reason: String,
}

pub fn phase0_verdict(results: &[VariantResult], min_train_trades: usize, min_holdout_trades: usize) -> Phase0Verdict {
    let ranked = rank_by_training(results, min_train_trades);
    let positive_in_training = ranked.iter().filter(|r| r.train.mean_net_pct > 0.0).count();
    let positive_in_both = ranked
        .iter()
        .filter(|r| r.train.mean_net_pct > 0.0 && r.holdout.trades > 0 && r.holdout.mean_net_pct > 0.0)
        .count();
    let base = Phase0Verdict {
        variants: results.len(),
        eligible: ranked.len(),
        positive_in_training,
        positive_in_both,
        chosen: ranked.first().map(|r| r.variant.label()),
        passes: false,
        reason: String::new(),
    };
    let Some(best) = ranked.first() else {
        return Phase0Verdict {
            reason: format!("no variant had {min_train_trades}+ training trades. Record more tape."),
            ..base
        };
    };
    let (t, h) = (&best.train, &best.holdout);
    let reason = if t.mean_net_pct <= 0.0 {
        format!(
            "even the best training variant loses money in training ({:+.4} SOL/trade). No setting clears cost.",
            t.mean_net_lamports / 1e9
        )
    } else if h.trades < min_holdout_trades {
        format!(
            "the best training variant made {:+.4} SOL/trade in training, but the held-out period has only {} \
             trade(s) (< {min_holdout_trades}). Cannot confirm yet: record more tape.",
            t.mean_net_lamports / 1e9,
            h.trades
        )
    } else if h.mean_net_pct <= 0.0 {
        format!(
            "the best training variant ({:+.4} SOL/trade) loses out of sample ({:+.4} SOL/trade over {} trades). \
             Its training result was luck.",
            t.mean_net_lamports / 1e9,
            h.mean_net_lamports / 1e9,
            h.trades
        )
    } else {
        return Phase0Verdict {
            passes: true,
            reason: format!(
                "the best training variant also profits out of sample: {:+.4} SOL/trade over {} held-out trades. \
                 Necessary, not sufficient: the next test is paper trading, then the small real-money transfer test.",
                h.mean_net_lamports / 1e9,
                h.trades
            ),
            ..base
        };
    };
    Phase0Verdict { reason, ..base }
}

/// One row per variant.
pub fn to_csv(results: &[VariantResult]) -> String {
    let mut s = String::from(
        "gate_multiple,volume_ratio_min,min_liquidity_sol,clip_sol,hard_stop_pct,trail_activation_pct,\
         trail_distance_pct,partial_trigger_pct,train_trades,train_wins,train_mean_net_sol,train_mean_net_pct,\
         train_total_sol,holdout_trades,holdout_wins,holdout_mean_net_sol,holdout_mean_net_pct,holdout_total_sol\n",
    );
    for r in results {
        let v = &r.variant;
        let partial = if v.exit.partial_trigger >= NO_PARTIAL { String::from("off") } else { format!("{:.0}", v.exit.partial_trigger * 100.0) };
        s.push_str(&format!(
            "{},{},{},{},{:.0},{:.0},{:.0},{},{},{},{:.6},{:.2},{:.6},{},{},{:.6},{:.2},{:.6}\n",
            v.gate.gate_multiple,
            v.gate.volume_ratio_min,
            v.gate.min_liquidity_sol,
            v.clip_sol,
            v.hard_stop * 100.0,
            v.exit.trail_activation * 100.0,
            v.exit.trail_distance * 100.0,
            partial,
            r.train.trades,
            r.train.wins,
            r.train.mean_net_lamports / 1e9,
            r.train.mean_net_pct * 100.0,
            r.train.net_total_lamports as f64 / 1e9,
            r.holdout.trades,
            r.holdout.wins,
            r.holdout.mean_net_lamports / 1e9,
            r.holdout.mean_net_pct * 100.0,
            r.holdout.net_total_lamports as f64 / 1e9,
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::CostModel;
    use crate::risk::liveness::LivenessParams;
    use crate::risk::rails::RiskParams;
    use crate::tape::decode::{Side as TSide, Trade};
    use crate::tape::sim::{gate_policy, SimParams};

    const T0: i64 = 1_789_953_000_000;
    const MIN: i64 = 60_000;

    fn print(ts: i64, price: f64, size: f64) -> (i64, Trade) {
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
                size_sol: size,
                size_usd: size * 112.0,
                tokens: size / price,
                pool_sol_reserve: 99.0,
                pool_token_reserve: 99.0 / price,
                venue_id: 1,
                priority_fee_sol: 0.00002,
                unknown_11: 0.0,
            },
        )
    }

    /// Ten quiet minutes, then five busy volatile ones the gate will like,
    /// then a slide into the hard stop.
    fn gate_friendly_tape() -> PairTape {
        let mut trades = Vec::new();
        for i in 0..30 {
            trades.push(print(T0 + i * 20_000, 1.0e-6, 0.1));
        }
        for i in 0..30 {
            let p = if i % 2 == 0 { 1.0e-6 } else { 1.08e-6 };
            trades.push(print(T0 + 10 * MIN + i * 10_000, p, 0.4));
        }
        for i in 0..60 {
            trades.push(print(T0 + 15 * MIN + i * 5_000, 1.0e-6 * (1.0 - 0.006 * i as f64), 0.2));
        }
        PairTape { pair_address: "PAIR".into(), trades, lp_burned_pct: Some(100.0), ..Default::default() }
    }

    fn base() -> SimConfig {
        SimConfig {
            clip_lamports: 250_000_000,
            cost: CostModel::default(),
            risk: RiskParams::default(),
            exit: ExitParams::default(),
            liveness: LivenessParams::default(),
            sim: SimParams { adverse_vol_frac: 0.0, lookback_ms: 10 * MIN, ..SimParams::default() },
        }
    }

    fn one_variant(gate_multiple: f64) -> Variant {
        Variant {
            gate: GateParams { gate_multiple, ..GateParams::default() },
            exit: ExitParams::default(),
            clip_sol: 0.25,
            hard_stop: 0.25,
        }
    }

    fn tapes() -> BTreeMap<String, PairTape> {
        BTreeMap::from([("PAIR".to_string(), gate_friendly_tape())])
    }

    fn cov() -> Coverage {
        Coverage::whole((T0, T0 + 30 * MIN))
    }

    /// The cache must not change a single decision: the sweep's run of the
    /// default variant equals a direct simulation with the full gate.
    #[test]
    fn the_cached_gate_reproduces_a_direct_simulation_exactly() {
        let v = one_variant(2.0);
        let direct = {
            let gate = tape_gate();
            let mut policy = gate_policy(&gate, base().cost, 250_000_000, v.gate.clone());
            simulate_all(&tapes(), &mut policy, &v.config(&base()), &cov())
        };
        assert!(!direct.is_empty(), "the fixture must produce at least one trade");

        let passes = gate_passes(&tapes(), &cov(), &v, &base());
        let swept = run_variant(&tapes(), &cov(), &v, &base(), i64::MAX, &passes);
        let direct_refs: Vec<_> = direct.iter().collect();
        assert_eq!(swept.train, summarize(&direct_refs));
    }

    #[test]
    fn a_stricter_gate_takes_fewer_trades() {
        let loose = one_variant(1.0);
        let strict = one_variant(1_000.0);
        let r = run_sweep(&tapes(), &cov(), &[loose, strict], &base(), i64::MAX, 2, &|_, _| {});
        assert!(r[0].train.trades >= 1);
        assert_eq!(r[1].train.trades, 0, "an unreachable threshold enters nothing");
    }

    #[test]
    fn the_standard_grid_is_the_documented_size_with_unique_labels() {
        let axes = Axes::standard();
        let vs = axes.variants(&GateParams::default(), &ExitParams::default());
        assert_eq!(vs.len(), 864);
        assert_eq!(axes.len(), 864);
        let labels: std::collections::HashSet<_> = vs.iter().map(Variant::label).collect();
        assert_eq!(labels.len(), 864, "every variant is distinguishable in the report");
        let groups: std::collections::HashSet<_> = vs.iter().map(Variant::gate_key).collect();
        assert_eq!(groups.len(), 72, "the gate is evaluated 72 times, not 864");
    }

    fn result(train_trades: usize, train_mean: f64, hold_trades: usize, hold_mean: f64) -> VariantResult {
        let summary = |trades, mean: f64| SimSummary {
            trades,
            mean_net_lamports: mean,
            mean_net_pct: mean / 258_455_000.0,
            ..SimSummary::default()
        };
        VariantResult { variant: one_variant(2.0), train: summary(train_trades, train_mean), holdout: summary(hold_trades, hold_mean) }
    }

    #[test]
    fn ranking_uses_training_only_and_ignores_thin_variants() {
        let rs = [result(3, 9e6, 5, 1e6), result(20, 1e6, 5, -1e6), result(20, 2e6, 5, 5e6)];
        let ranked = rank_by_training(&rs, 10);
        assert_eq!(ranked.len(), 2, "3 training trades is too few to rank");
        assert_eq!(ranked[0].train.mean_net_lamports, 2e6);
    }

    /// A bigger clip loses more SOL at a smaller percentage. Ranking must
    /// compare returns on what was put in, or it always favours small clips.
    #[test]
    fn ranking_compares_returns_not_sol_across_clip_sizes() {
        let small = VariantResult {
            variant: Variant { clip_sol: 0.25, ..one_variant(2.0) },
            train: SimSummary { trades: 20, mean_net_lamports: -30e6, mean_net_pct: -0.12, ..SimSummary::default() },
            holdout: SimSummary::default(),
        };
        let big = VariantResult {
            variant: Variant { clip_sol: 1.0, ..one_variant(2.0) },
            train: SimSummary { trades: 20, mean_net_lamports: -60e6, mean_net_pct: -0.06, ..SimSummary::default() },
            holdout: SimSummary::default(),
        };
        let rs = [small, big];
        assert_eq!(rank_by_training(&rs, 10)[0].variant.clip_sol, 1.0);
    }

    #[test]
    fn the_verdict_reads_only_the_best_training_variant_held_out() {
        // Best in training loses out of sample, even though another variant
        // is positive in both: that one is not the verdict.
        let rs = [result(20, 3e6, 8, -2e6), result(20, 1e6, 8, 4e6)];
        let v = phase0_verdict(&rs, 10, 5);
        assert!(!v.passes);
        assert!(v.reason.contains("luck"), "{}", v.reason);
        assert_eq!(v.positive_in_both, 1);

        let v = phase0_verdict(&[result(20, 3e6, 8, 2e6)], 10, 5);
        assert!(v.passes, "{}", v.reason);

        let v = phase0_verdict(&[result(20, 3e6, 2, 2e6)], 10, 5);
        assert!(!v.passes && v.reason.contains("Cannot confirm"), "{}", v.reason);

        let v = phase0_verdict(&[result(20, -3e6, 8, 2e6)], 10, 5);
        assert!(!v.passes && v.reason.contains("No setting clears cost"), "{}", v.reason);

        let v = phase0_verdict(&[result(4, 3e6, 8, 2e6)], 10, 5);
        assert!(!v.passes && v.reason.contains("Record more tape"), "{}", v.reason);
    }

    #[test]
    fn csv_has_one_row_per_variant() {
        let rs = [result(20, 3e6, 8, 2e6), result(12, -1e6, 3, -2e6)];
        let csv = to_csv(&rs);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].split(',').count(), lines[1].split(',').count());
    }
}
