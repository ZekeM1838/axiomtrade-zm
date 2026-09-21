//! Feature study: which signals, known at a moment, separate entries that
//! would have made money from entries that would not?
//!
//! The sweep showed every setting of the current gate losing, with the entry
//! settings barely mattering: the entry signal does not select winners. This
//! looks for signals that might, before any of them becomes a gate rule.
//!
//! # Method
//!
//! On every pair, every `every_ms`, at moments where the bot could actually
//! enter (its mark is fresh, the pool still has liquidity, and the recorder
//! was running), compute the signals from what had arrived by then, and
//! simulate ONE trade entered right there with the real exit rules, fees,
//! delay and impact. That trade's net return is the outcome.
//!
//! Each numeric signal is cut into fifths using TRAINING-period cut points
//! only, and the average outcome of each fifth is reported for training and
//! held-out time separately. A signal worth building on shows the same shape
//! in both periods. A fifth that is profitable in BOTH periods is the
//! strongest evidence this can give.
//!
//! # Honest limits
//!
//! - Samples on one pair a minute apart overlap in time and are correlated,
//!   so the effective sample size is smaller than the count. Distinct pairs
//!   per cell are reported for that reason.
//! - ~25 signals x 5 fifths is many comparisons; a lone good cell is expected
//!   by chance. Consistency across the two periods is the filter.
//! - A pattern here is a hypothesis for the sweep, not a verdict. The sweep's
//!   train-then-held-out protocol still decides.

use super::features::{compute, Features, KolTrade, PairMeta};
use crate::cost::CostModel;
use crate::strategy::gate::{Gate, GateContext, GateParams};
use crate::tape::replay::PairTape;
use crate::tape::sim::{simulate_entry_at, Coverage, SimConfig};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq)]
pub struct StudyParams {
    /// Spacing of decision moments on each pair.
    pub every_ms: i64,
    /// First decision moment after a pair's first print.
    pub min_age_ms: i64,
    /// Only moments where the last print is at most this old when the order
    /// lands: the bot's own `fresh_mark` rule. An entry anywhere else is
    /// force-exited at once.
    pub max_mark_age_ms: i64,
    /// The longest window any signal reads; it must lie in recorded time.
    pub lookback_ms: i64,
}

impl Default for StudyParams {
    fn default() -> Self {
        Self { every_ms: 60_000, min_age_ms: 60_000, max_mark_age_ms: 10_000, lookback_ms: 5 * 60_000 }
    }
}

/// Horizons the forward price path is read at.
pub const FORWARD_HORIZONS_MS: [i64; 4] = [30_000, 60_000, 120_000, 300_000];

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub pair: String,
    pub t: i64,
    pub features: Features,
    /// Net return of a trade entered at `t`, fraction of cost basis.
    pub net_pct: f64,
    /// The same trade before friction: the left-hand side of `E[R] > F_total`.
    pub gross_pct: f64,
    /// The pool's price at `t + h` over its price at `t`, for each of
    /// [`FORWARD_HORIZONS_MS`], with no costs and no exit rules. **Outcome
    /// data, never a feature**: it is the future, and the gate must never see
    /// it. `-1.0` where liquidity was pulled before the horizon, `None` where
    /// the recorder was not running to see it.
    pub forward: Vec<Option<f64>>,
    pub exit_reason: &'static str,
}

/// Every decision moment on every pair, with its outcome.
pub fn collect(
    tapes: &BTreeMap<String, PairTape>,
    metas: &HashMap<String, PairMeta>,
    kols: &HashMap<String, Vec<KolTrade>>,
    cfg: &SimConfig,
    cov: &Coverage,
    p: &StudyParams,
    threads: usize,
) -> Vec<Sample> {
    let pairs: Vec<&PairTape> = tapes.values().collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let out = Mutex::new(Vec::new());
    let no_kol: Vec<KolTrade> = Vec::new();

    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(tape) = pairs.get(i) else { break };
                let found = sample_pair(tape, metas.get(&tape.pair_address), kols.get(&tape.pair_address).unwrap_or(&no_kol), cfg, cov, p);
                out.lock().expect("samples lock").extend(found);
            });
        }
    });
    let mut v = out.into_inner().expect("samples lock");
    v.sort_by(|a, b| (a.t, &a.pair).cmp(&(b.t, &b.pair)));
    v
}

fn sample_pair(
    tape: &PairTape,
    meta: Option<&PairMeta>,
    kol: &[KolTrade],
    cfg: &SimConfig,
    cov: &Coverage,
    p: &StudyParams,
) -> Vec<Sample> {
    let (Some(first), Some(last)) = (tape.first_recv_ms(), tape.last_recv_ms()) else { return Vec::new() };
    let removed = tape.liquidity_removed_at();
    let mut out = Vec::new();
    let mut t = first + p.min_age_ms;
    while t <= last {
        if removed.is_some_and(|r| r <= t) {
            break;
        }
        let known = tape.trades.partition_point(|(recv, _)| *recv <= t);
        // Fresh when the order lands, as the gate's `fresh_mark` judges it.
        let fresh = known > 0 && t + cfg.sim.latency_ms - tape.trades[known - 1].0 <= p.max_mark_age_ms;
        if fresh && cov.covers((t - p.lookback_ms).max(first), t + cfg.sim.latency_ms) {
            if let Some(trade) = simulate_entry_at(tape, t, cfg, cov).filter(|tr| !tr.cut_by_gap) {
                let entry_px = tape.trades[known - 1].1.price_sol;
                let removed = tape.liquidity_removed_at();
                let forward = FORWARD_HORIZONS_MS
                    .iter()
                    .map(|&h| {
                        let at = t + h;
                        if removed.is_some_and(|r| r <= at) {
                            return Some(-1.0);
                        }
                        if !cov.covers(t, at) {
                            return None;
                        }
                        let i = tape.trades.partition_point(|(recv, _)| *recv <= at);
                        (i > 0 && entry_px > 0.0).then(|| tape.trades[i - 1].1.price_sol / entry_px - 1.0)
                    })
                    .collect();
                out.push(Sample {
                    pair: tape.pair_address.clone(),
                    t,
                    features: compute(tape, meta, kol, t),
                    net_pct: trade.net_pct(),
                    gross_pct: trade.gross_pct(),
                    forward,
                    exit_reason: trade.final_reason(),
                });
            }
        }
        t += p.every_ms;
    }
    out
}

/// Outcomes in one cell of the table.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cell {
    pub n: usize,
    pub pairs: usize,
    pub mean_net_pct: f64,
    pub win_rate: f64,
}

impl Cell {
    fn of(samples: &[&Sample]) -> Cell {
        if samples.is_empty() {
            return Cell::default();
        }
        let n = samples.len();
        Cell {
            n,
            pairs: samples.iter().map(|s| s.pair.as_str()).collect::<HashSet<_>>().len(),
            mean_net_pct: samples.iter().map(|s| s.net_pct).sum::<f64>() / n as f64,
            win_rate: samples.iter().filter(|s| s.net_pct > 0.0).count() as f64 / n as f64,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bucket {
    /// Exclusive lower bound (none for the first bucket).
    pub above: Option<f64>,
    /// Inclusive upper bound (none for the last bucket).
    pub up_to: Option<f64>,
    pub train: Cell,
    pub holdout: Cell,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NumericReport {
    pub feature: &'static str,
    pub buckets: Vec<Bucket>,
    /// Top bucket's mean minus the bottom's, per period.
    pub train_spread: Option<f64>,
    pub holdout_spread: Option<f64>,
}

impl NumericReport {
    /// Same direction in both periods, each at least `min_spread`, with every
    /// end bucket holding at least `min_n` samples in both periods.
    pub fn consistent(&self, min_spread: f64, min_n: usize) -> bool {
        let ends_ok = [self.buckets.first(), self.buckets.last()]
            .iter()
            .flatten()
            .all(|b| b.train.n >= min_n && b.holdout.n >= min_n);
        match (self.train_spread, self.holdout_spread) {
            (Some(a), Some(b)) => ends_ok && a.signum() == b.signum() && a.abs() >= min_spread && b.abs() >= min_spread,
            _ => false,
        }
    }

    /// Buckets profitable after all costs in BOTH periods, each with `min_n`+ samples.
    pub fn profitable_buckets(&self, min_n: usize) -> Vec<&Bucket> {
        self.buckets
            .iter()
            .filter(|b| b.train.n >= min_n && b.holdout.n >= min_n && b.train.mean_net_pct > 0.0 && b.holdout.mean_net_pct > 0.0)
            .collect()
    }
}

/// Cut points at the training period's quantiles: the LAST value of each
/// fifth, so buckets are `<= cut` and even-sized. Ties collapse, and a cut at
/// the maximum is dropped, so no bucket is empty by construction.
fn cut_points(values: &mut [f64], buckets: usize) -> Vec<f64> {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let Some(&max) = values.last() else { return Vec::new() };
    let mut cuts: Vec<f64> = (1..buckets)
        .filter_map(|k| values.get((values.len() * k / buckets).saturating_sub(1)).copied())
        .filter(|c| *c < max)
        .collect();
    cuts.dedup_by(|a, b| a == b);
    cuts
}

pub fn numeric_report(samples: &[Sample], feature: &'static str, split_ms: i64, buckets: usize) -> NumericReport {
    let mut train_values: Vec<f64> =
        samples.iter().filter(|s| s.t < split_ms).filter_map(|s| s.features.get(feature)).collect();
    let cuts = cut_points(&mut train_values, buckets);
    let bucket_of = |v: f64| cuts.iter().position(|c| v <= *c).unwrap_or(cuts.len());

    let mut members: Vec<(Vec<&Sample>, Vec<&Sample>)> = vec![(Vec::new(), Vec::new()); cuts.len() + 1];
    for s in samples {
        if let Some(v) = s.features.get(feature) {
            let (train, hold) = &mut members[bucket_of(v)];
            if s.t < split_ms { train.push(s) } else { hold.push(s) }
        }
    }
    let out: Vec<Bucket> = members
        .iter()
        .enumerate()
        .map(|(i, (train, hold))| Bucket {
            above: i.checked_sub(1).map(|j| cuts[j]),
            up_to: cuts.get(i).copied(),
            train: Cell::of(train),
            holdout: Cell::of(hold),
        })
        .collect();
    let spread = |get: fn(&Bucket) -> &Cell| {
        let (lo, hi) = (out.first().map(get)?, out.last().map(get)?);
        (out.len() > 1 && lo.n > 0 && hi.n > 0).then(|| hi.mean_net_pct - lo.mean_net_pct)
    };
    NumericReport {
        feature,
        train_spread: spread(|b| &b.train),
        holdout_spread: spread(|b| &b.holdout),
        buckets: out,
    }
}

/// Category -> (training cell, held-out cell).
pub fn categorical_report(samples: &[Sample], feature: &str, split_ms: i64) -> BTreeMap<String, (Cell, Cell)> {
    let mut groups: BTreeMap<String, (Vec<&Sample>, Vec<&Sample>)> = BTreeMap::new();
    for s in samples {
        if let Some(c) = s.features.category(feature) {
            let (train, hold) = groups.entry(c.to_string()).or_default();
            if s.t < split_ms { train.push(s) } else { hold.push(s) }
        }
    }
    groups.into_iter().map(|(k, (a, b))| (k, (Cell::of(&a), Cell::of(&b)))).collect()
}

pub fn baseline(samples: &[Sample], split_ms: i64) -> (Cell, Cell) {
    let train: Vec<&Sample> = samples.iter().filter(|s| s.t < split_ms).collect();
    let hold: Vec<&Sample> = samples.iter().filter(|s| s.t >= split_ms).collect();
    (Cell::of(&train), Cell::of(&hold))
}

/// Samples the CURRENT gate would actually admit: `snap` rebuilt at `s.t`
/// from the same tape, evaluated with no re-entry history (this is a
/// marginal-feature study, not a backtest of entry cadence). A single-feature
/// quintile spread over every fresh, covered moment can look strong purely
/// because it correlates with what the gate already selects for (age,
/// survival, liquidity); restricting to what the gate would have admitted
/// removes that confound before a new feature or interaction is judged.
pub fn gate_eligible(
    samples: &[Sample],
    tapes: &BTreeMap<String, PairTape>,
    gate: &Gate,
    params: &GateParams,
    clip_lamports: u64,
    cost: CostModel,
) -> Vec<Sample> {
    samples
        .iter()
        .filter(|s| {
            let Some(tape) = tapes.get(&s.pair) else { return false };
            let ctx = GateContext {
                cost,
                clip_lamports,
                now_ms: s.t,
                params: params.clone(),
                mint_entries_ms: Vec::new(),
                mint_last_exit_ms: None,
            };
            gate.evaluate(&tape.snapshot_at(s.t), &ctx).entered()
        })
        .cloned()
        .collect()
}

/// One quadrant of a two-feature grid: above/at-or-below each feature's own
/// TRAINING median.
#[derive(Debug, Clone, PartialEq)]
pub struct InteractionCell {
    pub a_above: bool,
    pub b_above: bool,
    pub train: Cell,
    pub holdout: Cell,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InteractionReport {
    pub feature_a: &'static str,
    pub feature_b: &'static str,
    pub a_median: f64,
    pub b_median: f64,
    /// Four quadrants: (a_above, b_above) x { false, true } x { false, true }.
    pub cells: Vec<InteractionCell>,
}

impl InteractionReport {
    /// Quadrants profitable after all costs in BOTH periods, each with at
    /// least `min_n`. A single variable's quintiles already produce many
    /// false leads (see `NumericReport::consistent`'s caveat); a pairwise
    /// grid multiplies the comparisons again, so this is a hypothesis for the
    /// sweep to confirm, never a rule on its own.
    pub fn profitable_quadrants(&self, min_n: usize) -> Vec<&InteractionCell> {
        self.cells
            .iter()
            .filter(|c| c.train.n >= min_n && c.holdout.n >= min_n && c.train.mean_net_pct > 0.0 && c.holdout.mean_net_pct > 0.0)
            .collect()
    }
}

/// Split `feature_a` and `feature_b` each at their own training-period
/// median (coarser than [`numeric_report`]'s fifths on purpose: a joint grid
/// starts thinner per cell than either marginal, and the population here is
/// already the scarce resource). `None` if either feature has no training
/// values to take a median from.
pub fn interaction_report(samples: &[Sample], feature_a: &'static str, feature_b: &'static str, split_ms: i64) -> Option<InteractionReport> {
    let median = |feature: &'static str| -> Option<f64> {
        let mut v: Vec<f64> = samples.iter().filter(|s| s.t < split_ms).filter_map(|s| s.features.get(feature)).collect();
        if v.is_empty() {
            return None;
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        Some(v[v.len() / 2])
    };
    let a_median = median(feature_a)?;
    let b_median = median(feature_b)?;

    let mut groups: HashMap<(bool, bool), (Vec<&Sample>, Vec<&Sample>)> = HashMap::new();
    for s in samples {
        let (Some(a), Some(b)) = (s.features.get(feature_a), s.features.get(feature_b)) else { continue };
        let key = (a > a_median, b > b_median);
        let entry = groups.entry(key).or_default();
        if s.t < split_ms { entry.0.push(s) } else { entry.1.push(s) }
    }
    let cells = [(false, false), (false, true), (true, false), (true, true)]
        .into_iter()
        .map(|key| {
            let (train, hold) = groups.get(&key).map_or((Vec::new(), Vec::new()), |(t, h)| (t.clone(), h.clone()));
            InteractionCell { a_above: key.0, b_above: key.1, train: Cell::of(&train), holdout: Cell::of(&hold) }
        })
        .collect();
    Some(InteractionReport { feature_a, feature_b, a_median, b_median, cells })
}

/// One row per sample: every signal, then the outcome.
pub fn to_csv(samples: &[Sample]) -> String {
    let Some(first) = samples.first() else { return String::new() };
    let mut s = String::from("pair,t_ms");
    for (name, _) in &first.features.numeric {
        s.push(',');
        s.push_str(name);
    }
    for (name, _) in &first.features.categorical {
        s.push(',');
        s.push_str(name);
    }
    s.push_str(",gross_pct");
    for h in FORWARD_HORIZONS_MS {
        s.push_str(&format!(",fwd_{}s", h / 1000));
    }
    s.push_str(",net_pct,exit_reason\n");
    for x in samples {
        s.push_str(&format!("{},{}", x.pair, x.t));
        for (_, v) in &x.features.numeric {
            s.push(',');
            if let Some(v) = v {
                s.push_str(&format!("{v:.6}"));
            }
        }
        for (_, v) in &x.features.categorical {
            s.push(',');
            s.push_str(&v.replace(',', " "));
        }
        s.push_str(&format!(",{:.4}", x.gross_pct * 100.0));
        for f in &x.forward {
            s.push(',');
            if let Some(v) = f {
                s.push_str(&format!("{:.4}", v * 100.0));
            }
        }
        s.push_str(&format!(",{:.4},{}\n", x.net_pct * 100.0, x.exit_reason));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t: i64, pair: &str, x: f64, net: f64) -> Sample {
        Sample {
            pair: pair.into(),
            t,
            features: Features { numeric: vec![("x", Some(x))], categorical: vec![("c", if x > 5.0 { "hi" } else { "lo" }.into())] },
            net_pct: net,
            // Friction of roughly 15% of the clip, so a fixture's gross sits
            // where a real trade's does relative to its net.
            gross_pct: net + 0.15,
            forward: vec![None; FORWARD_HORIZONS_MS.len()],
            exit_reason: "hard_stop",
        }
    }

    /// Outcome rises with x in both periods; cut points come from training.
    fn fixture() -> Vec<Sample> {
        let mut v = Vec::new();
        for i in 0..100 {
            let x = (i % 10) as f64;
            v.push(sample(i, &format!("P{}", i % 7), x, (x - 7.0) / 100.0));
        }
        for i in 0..50 {
            let x = (i % 10) as f64;
            v.push(sample(1_000 + i, &format!("Q{}", i % 5), x, (x - 7.5) / 100.0));
        }
        v
    }

    #[test]
    fn buckets_are_cut_on_training_and_the_spread_is_reported_per_period() {
        let r = numeric_report(&fixture(), "x", 1_000, 5);
        assert_eq!(r.buckets.len(), 5);
        assert!(r.train_spread.unwrap() > 0.0 && r.holdout_spread.unwrap() > 0.0);
        assert!(r.consistent(0.02, 5));
        // Only the top fifth (x = 8, 9) is profitable in both periods.
        let good = r.profitable_buckets(5);
        assert_eq!(good.len(), 1);
        assert_eq!(good[0].above, Some(7.0));
    }

    #[test]
    fn a_signal_that_flips_between_periods_is_not_consistent() {
        let mut v = fixture();
        for s in v.iter_mut().filter(|s| s.t >= 1_000) {
            s.net_pct = -s.net_pct;
        }
        assert!(!numeric_report(&v, "x", 1_000, 5).consistent(0.02, 5));
    }

    #[test]
    fn cells_count_distinct_pairs_and_wins() {
        let v = fixture();
        let (train, hold) = baseline(&v, 1_000);
        assert_eq!((train.n, hold.n), (100, 50));
        assert_eq!((train.pairs, hold.pairs), (7, 5));
        assert!((train.win_rate - 0.2).abs() < 1e-9, "x = 8, 9 win: 20%");
    }

    #[test]
    fn categories_split_by_period() {
        let r = categorical_report(&fixture(), "c", 1_000);
        assert_eq!(r.len(), 2);
        let (train_hi, hold_hi) = &r["hi"];
        assert!(train_hi.mean_net_pct > r["lo"].0.mean_net_pct);
        assert!(hold_hi.n > 0);
    }

    #[test]
    fn repeated_values_collapse_into_fewer_buckets_instead_of_empty_ones() {
        let v: Vec<Sample> = (0..100).map(|i| sample(i, "P", if i < 80 { 0.0 } else { 1.0 }, 0.0)).collect();
        let r = numeric_report(&v, "x", 1_000, 5);
        assert_eq!(r.buckets.len(), 2, "one cut at 0.0: zeros, then the rest");
    }

    // ── gate_eligible ───────────────────────────────────────────────────────

    fn trade_at(ts: i64, pool_sol: f64) -> (i64, crate::tape::decode::Trade) {
        use crate::tape::decode::{Side, Trade};
        (
            ts,
            Trade {
                signature: format!("s{ts}"),
                // Spread across wallets: one wallet holding every print would
                // (correctly) trip `holder_concentration`.
                wallet: format!("w{}", ts % 17),
                ts_ms: ts,
                side: Side::Buy,
                price_sol: 1e-6,
                price_usd: 1e-6 * 112.0,
                size_sol: 0.1,
                size_usd: 11.2,
                tokens: 100_000.0,
                pool_sol_reserve: pool_sol,
                pool_token_reserve: 1.0e8,
                venue_id: 1,
                priority_fee_sol: 0.00002,
                unknown_11: 0.0,
            },
        )
    }

    #[test]
    fn gate_eligible_filters_out_samples_the_gate_would_reject() {
        let tape = PairTape {
            pair_address: "PAIR".into(),
            trades: vec![trade_at(0, 5.0), trade_at(100, 50.0)],
            ..PairTape::default()
        };
        let tapes = BTreeMap::from([(tape.pair_address.clone(), tape)]);
        let samples = vec![
            sample(50, "PAIR", 1.0, 0.0),  // reads the 5.0 SOL print: below the floor
            sample(200, "PAIR", 1.0, 0.0), // reads the 50.0 SOL print: above it
        ];
        let gate = Gate::short_gate()
            .without("liquidity_locked")
            .without("fresh_mark")
            .without("volume_trend")
            .without("expected_move")
            .without("creator_risk")
            .without("concentration")
            .without("holder_concentration")
            .without("reentry");
        let params = GateParams { min_liquidity_sol: 20.0, ..GateParams::default() };
        let out = gate_eligible(&samples, &tapes, &gate, &params, 250_000_000, CostModel::default());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].t, 200);
    }

    // ── interaction_report ──────────────────────────────────────────────────

    fn sample2(t: i64, pair: &str, x: f64, y: f64, net: f64) -> Sample {
        Sample {
            pair: pair.into(),
            t,
            features: Features { numeric: vec![("x", Some(x)), ("y", Some(y))], categorical: vec![] },
            net_pct: net,
            // Friction of roughly 15% of the clip, so a fixture's gross sits
            // where a real trade's does relative to its net.
            gross_pct: net + 0.15,
            forward: vec![None; FORWARD_HORIZONS_MS.len()],
            exit_reason: "hard_stop",
        }
    }

    /// Profitable only where both features sit above their own median;
    /// neither marginal quintile alone would show it, since the other three
    /// quadrants drag each single-feature average negative.
    fn interaction_fixture() -> Vec<Sample> {
        let net = |x: f64, y: f64, scale: f64| if x > 4.0 && y > 4.0 { scale } else { -scale };
        let mut v = Vec::new();
        for i in 0..200 {
            let (x, y) = ((i % 10) as f64, ((i / 10) % 10) as f64);
            v.push(sample2(i, &format!("P{}", i % 11), x, y, net(x, y, 0.05)));
        }
        for i in 0..100 {
            let (x, y) = ((i % 10) as f64, ((i / 10) % 10) as f64);
            v.push(sample2(2_000 + i, &format!("Q{}", i % 7), x, y, net(x, y, 0.04)));
        }
        v
    }

    #[test]
    fn interaction_report_finds_the_quadrant_profitable_in_both_periods() {
        let r = interaction_report(&interaction_fixture(), "x", "y", 2_000).unwrap();
        assert_eq!(r.cells.len(), 4);
        let good = r.profitable_quadrants(5);
        assert_eq!(good.len(), 1, "only x>median AND y>median should clear zero in both periods");
        assert!(good[0].a_above && good[0].b_above);
    }

    #[test]
    fn interaction_report_is_none_without_training_values_for_a_feature() {
        let v = vec![sample2(5_000, "P", 1.0, 2.0, 0.0)]; // t >= split_ms: no training rows
        assert!(interaction_report(&v, "x", "y", 1_000).is_none());
    }
}
