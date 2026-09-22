//! A measured `E[R]`: what a candidate is expected to pay, from what similar
//! entries actually paid.
//!
//! The entry rule is `E[R] > F_total`. The cost side has been measured since
//! the fee fit; the return side was, until this module, the wrong quantity —
//! `vol_k · σ · √(horizon/window) · flow`, a guess at the SIZE of a move with
//! a sign bolted on. On the 2026-09-21 tape that estimator had a correlation
//! of 0.01 with the signed return it was predicting, and -0.52 with net P&L.
//!
//! This replaces it with an average of outcomes: entries that looked like this
//! one, in the TRAINING period, returned this much before friction.
//!
//! # How it is fitted
//!
//! 1. Every signal is scored by its training-period spread — top fifth's mean
//!    gross return minus bottom fifth's — with a floor on samples at each end.
//! 2. The best `signals` of them are kept. **This selection uses training data
//!    only.** It is still a selection among ~30 candidates, so a lucky signal
//!    is expected; the held-out period is what catches it.
//! 3. Their training quantiles become cut points, and every joint cell holds
//!    the mean gross return of the training entries that fell in it.
//! 4. A cell's estimate is shrunk toward the training baseline by its own
//!    sample count: `(n·mean + k·baseline) / (n + k)`. A cell of three lucky
//!    entries is pulled most of the way back to the population average, which
//!    is the honest thing to do with three entries.
//!
//! # What it cannot fix
//!
//! Samples a minute apart on one pair overlap in time, so the effective sample
//! size is far below the count, and the tape has offered on the order of
//! twenty INDEPENDENT gate opportunities. A model fitted here can be honest
//! about its own uncertainty, and it still cannot manufacture evidence that
//! the tape does not contain. The verdict it returns is meant to be read as
//! "not yet" far more often than "yes".

use super::features::Features;
use super::study::Sample;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub struct ExpectancyParams {
    /// How many signals the model conditions on. Two gives ~25 cells, which a
    /// few thousand correlated samples can just about populate.
    pub signals: usize,
    pub buckets: usize,
    /// Shrinkage strength, in samples. A cell needs `k` of its own before it
    /// is trusted half way against the baseline.
    pub shrink_k: f64,
    /// Samples required at each end before a signal's spread is scored.
    pub min_end: usize,
}

impl Default for ExpectancyParams {
    fn default() -> Self {
        Self { signals: 2, buckets: 5, shrink_k: 25.0, min_end: 30 }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub n: usize,
    pub pairs: usize,
    /// Mean gross return of the training entries in this cell.
    pub raw_gross: f64,
    /// The same, shrunk toward the baseline: what the model predicts.
    pub expected_gross: f64,
}

/// One candidate's estimate.
#[derive(Debug, Clone, PartialEq)]
pub struct Estimate {
    pub expected_gross: f64,
    /// Training entries behind it. 0 means the baseline was all there was.
    pub n: usize,
    /// Which cell, for the trace: `"realized_vol_5m=2,top_holder_dump=0"`.
    pub cell: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExpectancyModel {
    pub signals: Vec<&'static str>,
    /// Per signal, its training cut points. `buckets - 1` of them.
    pub cuts: Vec<Vec<f64>>,
    pub cells: BTreeMap<Vec<usize>, Cell>,
    /// Mean gross return of every training entry: the fallback, and what
    /// thin cells are shrunk toward.
    pub baseline_gross: f64,
    pub train_n: usize,
    pub params: ExpectancyParams,
    /// Each kept signal's training spread, for the report.
    pub chosen_spreads: Vec<(&'static str, f64)>,
}

fn bucket_of(value: f64, cuts: &[f64]) -> usize {
    cuts.iter().take_while(|c| value > **c).count()
}

fn quantile_cuts(values: &mut [f64], buckets: usize) -> Vec<f64> {
    values.sort_by(|a, b| a.total_cmp(b));
    let Some(&max) = values.last() else { return Vec::new() };
    let mut cuts: Vec<f64> = (1..buckets)
        .filter_map(|k| values.get((values.len() * k / buckets).saturating_sub(1)).copied())
        .filter(|c| *c < max)
        .collect();
    cuts.dedup_by(|a, b| a == b);
    cuts
}

impl ExpectancyModel {
    /// Fit on the samples decided before `split_ms`. Held-out samples are
    /// never read here — not for the cut points, not for choosing signals.
    pub fn fit(samples: &[Sample], split_ms: i64, params: ExpectancyParams) -> Self {
        let train: Vec<&Sample> = samples.iter().filter(|s| s.t < split_ms).collect();
        let baseline_gross = mean(train.iter().map(|s| s.gross_pct)).unwrap_or(0.0);

        // Score every numeric signal by its training spread.
        let names: Vec<&'static str> = train
            .first()
            .map(|s| s.features.numeric.iter().map(|(n, _)| *n).collect())
            .unwrap_or_default();
        let mut scored: Vec<(&'static str, f64, Vec<f64>)> = Vec::new();
        for name in names {
            let mut values: Vec<f64> = train.iter().filter_map(|s| s.features.get(name)).collect();
            if values.len() < params.min_end * params.buckets {
                continue;
            }
            let cuts = quantile_cuts(&mut values.clone(), params.buckets);
            if cuts.is_empty() {
                continue;
            }
            let mut ends: Vec<Vec<f64>> = vec![Vec::new(); cuts.len() + 1];
            for s in &train {
                if let Some(v) = s.features.get(name) {
                    ends[bucket_of(v, &cuts)].push(s.gross_pct);
                }
            }
            let (lo, hi) = (ends.first(), ends.last());
            match (lo, hi) {
                (Some(l), Some(h)) if l.len() >= params.min_end && h.len() >= params.min_end => {
                    let spread = mean(h.iter().copied()).unwrap_or(0.0) - mean(l.iter().copied()).unwrap_or(0.0);
                    scored.push((name, spread, cuts));
                }
                _ => {}
            }
        }
        scored.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()).then_with(|| a.0.cmp(b.0)));
        scored.truncate(params.signals);

        let signals: Vec<&'static str> = scored.iter().map(|(n, _, _)| *n).collect();
        let cuts: Vec<Vec<f64>> = scored.iter().map(|(_, _, c)| c.clone()).collect();
        let chosen_spreads = scored.iter().map(|(n, s, _)| (*n, *s)).collect();

        // Joint cells over the kept signals.
        let mut grouped: BTreeMap<Vec<usize>, Vec<&Sample>> = BTreeMap::new();
        for s in &train {
            if let Some(key) = cell_key(&signals, &cuts, &s.features) {
                grouped.entry(key).or_default().push(s);
            }
        }
        let cells = grouped
            .into_iter()
            .map(|(key, rows)| {
                let n = rows.len();
                let raw = mean(rows.iter().map(|s| s.gross_pct)).unwrap_or(baseline_gross);
                let shrunk = (n as f64 * raw + params.shrink_k * baseline_gross) / (n as f64 + params.shrink_k);
                let pairs = rows.iter().map(|s| s.pair.as_str()).collect::<std::collections::HashSet<_>>().len();
                (key, Cell { n, pairs, raw_gross: raw, expected_gross: shrunk })
            })
            .collect();

        Self { signals, cuts, cells, baseline_gross, train_n: train.len(), params, chosen_spreads }
    }

    /// What this candidate is expected to return before friction.
    ///
    /// A candidate whose signals are missing, or that falls in a cell the
    /// training period never visited, gets the baseline — never an optimistic
    /// guess.
    pub fn expected_return(&self, f: &Features) -> Estimate {
        let Some(key) = cell_key(&self.signals, &self.cuts, f) else {
            return Estimate { expected_gross: self.baseline_gross, n: 0, cell: "unknown".into() };
        };
        let label = self
            .signals
            .iter()
            .zip(&key)
            .map(|(name, b)| format!("{name}={b}"))
            .collect::<Vec<_>>()
            .join(",");
        match self.cells.get(&key) {
            Some(c) => Estimate { expected_gross: c.expected_gross, n: c.n, cell: label },
            None => Estimate { expected_gross: self.baseline_gross, n: 0, cell: label },
        }
    }
}

fn cell_key(signals: &[&'static str], cuts: &[Vec<f64>], f: &Features) -> Option<Vec<usize>> {
    if signals.is_empty() {
        return None;
    }
    signals
        .iter()
        .zip(cuts)
        .map(|(name, c)| f.get(name).map(|v| bucket_of(v, c)))
        .collect()
}

fn mean(xs: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, n) = xs.fold((0.0, 0usize), |(s, n), x| (s + x, n + 1));
    (n > 0).then(|| sum / n as f64)
}

/// What the model would have done to the held-out period.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Verdict {
    pub held_out_n: usize,
    /// Entries whose `E[R]` cleared their own `F_total`.
    pub admitted: usize,
    pub admitted_pairs: usize,
    /// What those admitted entries actually netted, after all friction. This
    /// is the number that decides whether the model is worth anything.
    pub admitted_mean_net: Option<f64>,
    pub admitted_win_rate: Option<f64>,
    /// Everything it refused, for contrast.
    pub refused_mean_net: Option<f64>,
}

/// Run the fitted model over the held-out period. `friction` returns a
/// candidate's `F_total` — the same per-pool figure the gate charges.
pub fn verdict(
    model: &ExpectancyModel,
    samples: &[Sample],
    split_ms: i64,
    friction: impl Fn(&Sample) -> Option<f64>,
) -> Verdict {
    let held: Vec<&Sample> = samples.iter().filter(|s| s.t >= split_ms).collect();
    let (mut admitted, mut refused) = (Vec::new(), Vec::new());
    for s in &held {
        let e = model.expected_return(&s.features);
        match friction(s) {
            Some(f) if e.expected_gross > f => admitted.push(*s),
            _ => refused.push(*s),
        }
    }
    Verdict {
        held_out_n: held.len(),
        admitted: admitted.len(),
        admitted_pairs: admitted.iter().map(|s| s.pair.as_str()).collect::<std::collections::HashSet<_>>().len(),
        admitted_mean_net: mean(admitted.iter().map(|s| s.net_pct)),
        admitted_win_rate: mean(admitted.iter().map(|s| if s.net_pct > 0.0 { 1.0 } else { 0.0 })),
        refused_mean_net: mean(refused.iter().map(|s| s.net_pct)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::learn::features::Features;

    fn sample(t: i64, pair: &str, x: f64, y: f64, gross: f64) -> Sample {
        Sample {
            pair: pair.into(),
            t,
            features: Features { numeric: vec![("x", Some(x)), ("y", Some(y))], categorical: vec![] },
            net_pct: gross - 0.15,
            gross_pct: gross,
            forward: vec![],
            exit_reason: "hard_stop",
        }
    }

    /// `x` separates outcomes and `y` is noise: the fit must keep `x`.
    fn tape() -> Vec<Sample> {
        let mut out = Vec::new();
        for i in 0..400 {
            let x = (i % 10) as f64;
            let y = ((i * 7) % 10) as f64;
            // High x pays, low x does not.
            let gross = if x >= 8.0 { 0.40 } else { -0.05 };
            out.push(sample(i as i64 * 1_000, &format!("p{}", i % 40), x, y, gross));
        }
        out
    }

    #[test]
    fn it_keeps_the_signal_that_separated_outcomes_and_shrinks_thin_cells() {
        let split = 320 * 1_000;
        let m = ExpectancyModel::fit(&tape(), split, ExpectancyParams::default());
        assert_eq!(m.signals.first(), Some(&"x"), "chose {:?}", m.signals);
        assert!(m.train_n > 0);

        // y is a function of x in this fixture, so probe pairs that co-occur.
        let high = m.expected_return(&Features { numeric: vec![("x", Some(9.0)), ("y", Some(3.0))], categorical: vec![] });
        let low = m.expected_return(&Features { numeric: vec![("x", Some(0.0)), ("y", Some(0.0))], categorical: vec![] });
        assert!(high.expected_gross > low.expected_gross, "{high:?} vs {low:?}");
        // Shrinkage: the estimate never reaches the cell's raw mean.
        assert!(high.expected_gross < 0.40, "shrunk toward the baseline, got {}", high.expected_gross);
        assert!(high.n > 0);
    }

    /// A candidate the training period never saw gets the baseline, not a
    /// flattering guess.
    #[test]
    fn an_unseen_candidate_falls_back_to_the_baseline() {
        let m = ExpectancyModel::fit(&tape(), 320 * 1_000, ExpectancyParams::default());
        let missing = m.expected_return(&Features { numeric: vec![("x", None)], categorical: vec![] });
        assert_eq!(missing.expected_gross, m.baseline_gross);
        assert_eq!(missing.n, 0);
    }

    /// The held-out test: admit only what clears friction, and report what
    /// those entries actually did.
    #[test]
    fn the_verdict_reports_what_the_admitted_entries_actually_netted() {
        let split = 320 * 1_000;
        let all = tape();
        let m = ExpectancyModel::fit(&all, split, ExpectancyParams::default());
        let v = verdict(&m, &all, split, |_| Some(0.15));
        assert!(v.held_out_n > 0);
        assert!(v.admitted > 0, "the paying cell clears a 15% bar");
        assert!(v.admitted_mean_net.unwrap() > 0.0, "admitted entries netted {:?}", v.admitted_mean_net);
        assert!(v.refused_mean_net.unwrap() < 0.0);

        // An impossible bar admits nothing, and says so rather than dividing by zero.
        let none = verdict(&m, &all, split, |_| Some(10.0));
        assert_eq!(none.admitted, 0);
        assert_eq!(none.admitted_mean_net, None);
    }

    #[test]
    fn fitting_never_reads_the_held_out_period() {
        let split = 320 * 1_000;
        let mut all = tape();
        let fitted = ExpectancyModel::fit(&all, split, ExpectancyParams::default());
        // Rewrite every held-out outcome; the fit must not change.
        for s in all.iter_mut().filter(|s| s.t >= split) {
            s.gross_pct = 99.0;
            s.net_pct = 99.0;
        }
        assert_eq!(ExpectancyModel::fit(&all, split, ExpectancyParams::default()), fitted);
    }
}
