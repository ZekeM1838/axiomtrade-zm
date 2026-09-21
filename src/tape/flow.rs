//! Order flow, folded once into fixed time buckets.
//!
//! Every windowed signal the gate and the study read — volume, net flow,
//! volatility, their rates of change — is a sum over recent prints. Computed
//! straight from the prints, each one rescans the window, and the gate is
//! evaluated every 5 s per pair. Folding a pair's prints into 10-second
//! buckets once turns each of those scans into a handful of additions, which
//! is what makes a parameter sweep over several signals affordable.
//!
//! # Arrival time, and closed buckets only
//!
//! Buckets are indexed by **arrival** (`recv_ms`), like everything else that
//! feeds a decision: a print the bot had not received cannot inform it. And a
//! query only ever sees buckets that had **closed** by the instant asked
//! about. The bucket in progress is always partially filled, and including it
//! would make every rate read low for reasons that have nothing to do with
//! the market.
//!
//! # Empty buckets are kept
//!
//! A pair that went quiet for two minutes has twelve empty buckets, not a
//! gap in the index. Silence is a fact about the market — it is what the
//! stale-mark rule reacts to — and keeping it explicit also makes lookup a
//! subtraction rather than a search.
//!
//! # What a bucket does not hold
//!
//! No per-bucket wallet sets: distinct-wallet counts need the prints
//! themselves, and paying for a `HashSet` per bucket on every pair would cost
//! more than the scans this exists to avoid. See [`super::holders`] for the
//! wallet-level view.

use super::decode::{Side, Trade};

/// Default bucket width. Short enough that a 10 s stale window is a single
/// bucket, long enough that a typical pair has several prints in one.
pub const BUCKET_MS: i64 = 10_000;

/// Half-life of the fast leg of the acceleration reading. A TUNING KNOB.
pub const FAST_HALFLIFE_MS: i64 = 10_000;
/// Half-life of the slow leg. The gap between the two is the acceleration.
pub const SLOW_HALFLIFE_MS: i64 = 60_000;
/// Window the flow readings look back over. A TUNING KNOB.
pub const FLOW_WINDOW_MS: i64 = 60_000;
/// SOL of volume per bucket on the volume clock. A TUNING KNOB: too small and
/// every bucket is one trade, too large and a pair never fills one.
pub const TOXICITY_BUCKET_SOL: f64 = 1.0;

/// One closed interval of flow.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Bucket {
    /// Arrival time this bucket opened at, aligned to `bucket_ms`.
    pub start_ms: i64,
    pub buy_sol: f64,
    pub sell_sol: f64,
    pub trades: usize,
    /// Pool SOL reserve at the last print in this bucket, 0 if it was empty.
    /// Reserve and summed flow should move together; where they do not, an LP
    /// event or a missed print is the reason.
    pub pool_sol_close: f64,
    /// Last price in this bucket, 0 if it was empty.
    pub last_price: f64,
}

impl Bucket {
    pub fn volume_sol(&self) -> f64 {
        self.buy_sol + self.sell_sol
    }
    pub fn net_sol(&self) -> f64 {
        self.buy_sol - self.sell_sol
    }
}

/// A pair's prints, bucketed. Build once, query many times.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FlowBook {
    bucket_ms: i64,
    /// Start of the first bucket, aligned.
    origin_ms: i64,
    /// Contiguous, including empty buckets.
    buckets: Vec<Bucket>,
}

impl FlowBook {
    /// Fold `trades` — `(recv_ms, trade)` ascending — into buckets.
    pub fn build(trades: &[(i64, Trade)], bucket_ms: i64) -> Self {
        let bucket_ms = bucket_ms.max(1);
        let Some((first, _)) = trades.first() else {
            return Self { bucket_ms, origin_ms: 0, buckets: Vec::new() };
        };
        let origin_ms = first.div_euclid(bucket_ms) * bucket_ms;
        let last = trades.last().map_or(origin_ms, |(r, _)| *r);
        let count = ((last - origin_ms) / bucket_ms + 1).max(1) as usize;

        let mut buckets: Vec<Bucket> = (0..count)
            .map(|i| Bucket { start_ms: origin_ms + i as i64 * bucket_ms, ..Bucket::default() })
            .collect();
        for (recv, t) in trades {
            let i = ((recv - origin_ms) / bucket_ms) as usize;
            let Some(b) = buckets.get_mut(i) else { continue };
            if t.size_sol.is_finite() && t.size_sol > 0.0 {
                match t.side {
                    Side::Buy => b.buy_sol += t.size_sol,
                    Side::Sell => b.sell_sol += t.size_sol,
                }
            }
            b.trades += 1;
            if t.pool_sol_reserve > 0.0 {
                b.pool_sol_close = t.pool_sol_reserve;
            }
            if t.price_sol > 0.0 {
                b.last_price = t.price_sol;
            }
        }
        Self { bucket_ms, origin_ms, buckets }
    }

    pub fn bucket_ms(&self) -> i64 {
        self.bucket_ms
    }
    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
    }
    pub fn len(&self) -> usize {
        self.buckets.len()
    }

    /// Buckets that had CLOSED by `as_of_ms`, within `window_ms` before it.
    ///
    /// Empty when the book is empty or nothing has closed yet — the caller
    /// reports "no reading", never a zero that looks like a measurement.
    pub fn window(&self, as_of_ms: i64, window_ms: i64) -> &[Bucket] {
        if self.buckets.is_empty() || window_ms <= 0 {
            return &[];
        }
        // The last bucket wholly in the past: its close is at or before `as_of`.
        let closed_end = (as_of_ms - self.origin_ms).div_euclid(self.bucket_ms);
        if closed_end <= 0 {
            return &[];
        }
        let hi = (closed_end as usize).min(self.buckets.len());
        let span = (window_ms / self.bucket_ms).max(1) as usize;
        &self.buckets[hi.saturating_sub(span)..hi]
    }

    /// Net SOL bought per second over the window. `None` when nothing closed.
    pub fn net_flow_rate(&self, as_of_ms: i64, window_ms: i64) -> Option<f64> {
        let w = self.window(as_of_ms, window_ms);
        (!w.is_empty()).then(|| {
            let secs = (w.len() as i64 * self.bucket_ms) as f64 / 1000.0;
            w.iter().map(Bucket::net_sol).sum::<f64>() / secs
        })
    }

    /// Total SOL traded per second over the window.
    pub fn volume_rate(&self, as_of_ms: i64, window_ms: i64) -> Option<f64> {
        let w = self.window(as_of_ms, window_ms);
        (!w.is_empty()).then(|| {
            let secs = (w.len() as i64 * self.bucket_ms) as f64 / 1000.0;
            w.iter().map(Bucket::volume_sol).sum::<f64>() / secs
        })
    }

    /// Exponentially weighted net flow rate, newest bucket weighted most.
    ///
    /// The smoothing that makes a rate-of-change usable: a plain difference of
    /// two adjacent buckets is dominated by how many prints happened to land
    /// in each. `halflife_ms` is where a bucket's weight halves.
    pub fn ewma_net_rate(&self, as_of_ms: i64, window_ms: i64, halflife_ms: i64) -> Option<f64> {
        let w = self.window(as_of_ms, window_ms);
        if w.is_empty() {
            return None;
        }
        let secs = self.bucket_ms as f64 / 1000.0;
        let decay = 0.5_f64.powf(self.bucket_ms as f64 / halflife_ms.max(1) as f64);
        let (mut num, mut den, mut weight) = (0.0, 0.0, 1.0);
        for b in w.iter().rev() {
            num += weight * b.net_sol() / secs;
            den += weight;
            weight *= decay;
        }
        (den > 0.0).then(|| num / den)
    }

    /// The pool's SOL reserve at the last closed bucket that saw a print.
    pub fn pool_sol_at(&self, as_of_ms: i64, window_ms: i64) -> Option<f64> {
        self.window(as_of_ms, window_ms).iter().rev().map(|b| b.pool_sol_close).find(|v| *v > 0.0)
    }

    /// Buy-flow acceleration: the fast EWMA of net flow minus the slow one,
    /// as a fraction of the pool's own depth, per second.
    ///
    /// Two things this is not. It is not a second difference of adjacent
    /// buckets — with a handful of prints per bucket that measures which
    /// bucket the prints landed in, not the market. And it is not raw SOL: a
    /// 2 SOL/s acceleration means one thing in a 20 SOL pool and nothing in a
    /// 500 SOL one, and `pool_sol` is already the strongest single signal in
    /// the model, so an un-normalised reading would mostly re-learn depth.
    ///
    /// Positive means buying is building faster than it has been.
    pub fn buy_flow_acceleration(
        &self,
        as_of_ms: i64,
        window_ms: i64,
        fast_halflife_ms: i64,
        slow_halflife_ms: i64,
    ) -> Option<f64> {
        let fast = self.ewma_net_rate(as_of_ms, window_ms, fast_halflife_ms)?;
        let slow = self.ewma_net_rate(as_of_ms, window_ms, slow_halflife_ms)?;
        let pool = self.pool_sol_at(as_of_ms, window_ms).filter(|p| *p > 0.0)?;
        Some((fast - slow) / pool)
    }

    /// Order-flow toxicity on a VOLUME clock: the mean one-sidedness of each
    /// `bucket_sol` of volume, `|buy - sell| / (buy + sell)`, signed by the
    /// direction of the flow.
    ///
    /// A volume clock rather than a time clock because the event rate across
    /// these pairs varies by orders of magnitude: a minute of a dead pool and
    /// a minute of a live one are not comparable units, but a SOL of volume is
    /// the same everywhere. 0 is balanced two-way flow; +1 is pure buying.
    pub fn volume_clock_toxicity(&self, as_of_ms: i64, window_ms: i64, bucket_sol: f64) -> Option<f64> {
        let w = self.window(as_of_ms, window_ms);
        if w.is_empty() || !(bucket_sol > 0.0) {
            return None;
        }
        let (mut buy, mut sell, mut readings, mut sum) = (0.0, 0.0, 0usize, 0.0);
        for b in w {
            buy += b.buy_sol;
            sell += b.sell_sol;
            while buy + sell >= bucket_sol {
                // Close one volume bucket, keeping the remainder for the next.
                let total = buy + sell;
                let share = bucket_sol / total;
                let (bb, ss) = (buy * share, sell * share);
                sum += (bb - ss) / bucket_sol;
                readings += 1;
                buy -= bb;
                sell -= ss;
            }
        }
        (readings > 0).then(|| sum / readings as f64)
    }

    /// How far the pool's SOL reserve moved against what the prints say should
    /// have moved it, as a fraction of the pool.
    ///
    /// On a constant-product pool the reserve changes by exactly the net SOL
    /// of each swap — verified on this tape. So a gap means something the
    /// prints do not show: an LP add or remove, or prints that never arrived.
    /// Either way the other flow readings over that window are built on
    /// incomplete data, which is worth knowing before trusting them.
    pub fn reserve_flow_gap(&self, as_of_ms: i64, window_ms: i64) -> Option<f64> {
        let w = self.window(as_of_ms, window_ms);
        let first = w.iter().position(|b| b.pool_sol_close > 0.0)?;
        let last = w.iter().rposition(|b| b.pool_sol_close > 0.0)?;
        if last <= first {
            return None;
        }
        let opened = w[first].pool_sol_close;
        let closed = w[last].pool_sol_close;
        // Flow after the opening reading is what moved the reserve to its close.
        let flowed: f64 = w[first + 1..=last].iter().map(Bucket::net_sol).sum();
        (opened > 0.0).then(|| ((closed - opened) - flowed).abs() / opened)
    }

    /// Prints per second over the window.
    pub fn trade_rate(&self, as_of_ms: i64, window_ms: i64) -> Option<f64> {
        let w = self.window(as_of_ms, window_ms);
        (!w.is_empty()).then(|| {
            let secs = (w.len() as i64 * self.bucket_ms) as f64 / 1000.0;
            w.iter().map(|b| b.trades as f64).sum::<f64>() / secs
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_789_953_000_000;

    fn trade(recv: i64, side: Side, size_sol: f64, pool: f64) -> (i64, Trade) {
        (
            recv,
            Trade {
                signature: format!("s{recv}"),
                wallet: format!("w{}", recv % 7),
                ts_ms: recv,
                side,
                price_sol: 1e-6,
                price_usd: 1.12e-4,
                size_sol,
                size_usd: size_sol * 112.0,
                tokens: size_sol / 1e-6,
                pool_sol_reserve: pool,
                pool_token_reserve: 1.0e8,
                venue_id: 1,
                priority_fee_sol: 0.00002,
                unknown_11: 0.0,
            },
        )
    }

    /// One buy per second for a minute, then the book is read at the minute.
    fn steady(secs: i64, size: f64) -> Vec<(i64, Trade)> {
        (0..secs).map(|s| trade(T0 + s * 1000, Side::Buy, size, 100.0)).collect()
    }

    #[test]
    fn buckets_are_aligned_contiguous_and_keep_the_silence() {
        // Prints at 0 s and 65 s: the six buckets between them are empty and kept.
        let trades = vec![trade(T0, Side::Buy, 1.0, 100.0), trade(T0 + 65_000, Side::Buy, 2.0, 101.0)];
        let fb = FlowBook::build(&trades, BUCKET_MS);
        assert_eq!(fb.len(), 7, "0-10s .. 60-70s inclusive");
        assert_eq!(fb.buckets[0].buy_sol, 1.0);
        assert_eq!(fb.buckets[6].buy_sol, 2.0);
        assert!(fb.buckets[1..6].iter().all(|b| b.trades == 0 && b.volume_sol() == 0.0));
        assert_eq!(fb.buckets[1].start_ms - fb.buckets[0].start_ms, BUCKET_MS);
    }

    /// The property the whole tape rests on: a query at T sees nothing that
    /// arrived after T, and not the bucket still being filled at T.
    #[test]
    fn a_query_sees_only_buckets_that_closed_before_it() {
        let fb = FlowBook::build(&steady(60, 1.0), BUCKET_MS);
        // At 35 s: buckets [0,10), [10,20), [20,30) have closed; [30,40) has not.
        let w = fb.window(T0 + 35_000, 60_000);
        assert_eq!(w.len(), 3);
        assert_eq!(w.last().unwrap().start_ms, T0 + 20_000);
        assert!(w.iter().all(|b| b.start_ms + BUCKET_MS <= T0 + 35_000));

        // Before the first bucket closes there is no reading at all.
        assert!(fb.window(T0 + 5_000, 60_000).is_empty());
        assert_eq!(fb.net_flow_rate(T0 + 5_000, 60_000), None);
    }

    #[test]
    fn rates_are_per_second_over_the_closed_window() {
        // One 2 SOL buy a second: 2 SOL/s of net flow, 1 print/s.
        let fb = FlowBook::build(&steady(60, 2.0), BUCKET_MS);
        let at = T0 + 60_000;
        assert!((fb.net_flow_rate(at, 30_000).unwrap() - 2.0).abs() < 1e-9);
        assert!((fb.volume_rate(at, 30_000).unwrap() - 2.0).abs() < 1e-9);
        assert!((fb.trade_rate(at, 30_000).unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(fb.pool_sol_at(at, 30_000), Some(100.0));
    }

    #[test]
    fn selling_makes_net_flow_negative_while_volume_stays_positive() {
        let trades: Vec<(i64, Trade)> = (0..30)
            .map(|s| trade(T0 + s * 1000, if s % 3 == 0 { Side::Buy } else { Side::Sell }, 1.0, 100.0))
            .collect();
        let fb = FlowBook::build(&trades, BUCKET_MS);
        let at = T0 + 30_000;
        assert!(fb.net_flow_rate(at, 30_000).unwrap() < 0.0);
        assert!((fb.volume_rate(at, 30_000).unwrap() - 1.0).abs() < 1e-9);
    }

    /// The smoothing that makes an acceleration usable: steady flow has none,
    /// and a burst shows up as the fast reading pulling above the slow one.
    #[test]
    fn the_ewma_matches_a_steady_rate_and_leads_a_burst() {
        let at = T0 + 60_000;
        let steady_book = FlowBook::build(&steady(60, 1.0), BUCKET_MS);
        let e = steady_book.ewma_net_rate(at, 60_000, 20_000).unwrap();
        assert!((e - 1.0).abs() < 1e-9, "steady flow: ewma equals the rate, got {e}");

        // Quiet for 40 s, then four times the flow.
        let mut bursty: Vec<(i64, Trade)> = (0..40).map(|s| trade(T0 + s * 1000, Side::Buy, 1.0, 100.0)).collect();
        bursty.extend((40..60).map(|s| trade(T0 + s * 1000, Side::Buy, 4.0, 100.0)));
        let fb = FlowBook::build(&bursty, BUCKET_MS);
        let fast = fb.ewma_net_rate(at, 60_000, 10_000).unwrap();
        let slow = fb.ewma_net_rate(at, 60_000, 60_000).unwrap();
        assert!(fast > slow, "a burst lifts the fast reading first: fast {fast}, slow {slow}");
        assert!(fast > 2.0, "fast reading should approach the burst's 4 SOL/s, got {fast}");
    }

    // ── The three axes ───────────────────────────────────────────────────────

    /// Steady flow is not acceleration; a burst is, and it is measured
    /// against the pool it lands in.
    #[test]
    fn acceleration_is_zero_on_steady_flow_and_scales_with_pool_depth() {
        let at = T0 + 60_000;
        let steady_book = FlowBook::build(&steady(60, 1.0), BUCKET_MS);
        let flat = steady_book
            .buy_flow_acceleration(at, FLOW_WINDOW_MS, FAST_HALFLIFE_MS, SLOW_HALFLIFE_MS)
            .unwrap();
        assert!(flat.abs() < 1e-9, "steady buying is not accelerating, got {flat}");

        // The same burst in a thin pool and a deep one.
        let burst = |pool: f64| -> f64 {
            let mut t: Vec<(i64, Trade)> = (0..40).map(|s| trade(T0 + s * 1000, Side::Buy, 1.0, pool)).collect();
            t.extend((40..60).map(|s| trade(T0 + s * 1000, Side::Buy, 5.0, pool)));
            FlowBook::build(&t, BUCKET_MS)
                .buy_flow_acceleration(at, FLOW_WINDOW_MS, FAST_HALFLIFE_MS, SLOW_HALFLIFE_MS)
                .unwrap()
        };
        let thin = burst(20.0);
        let deep = burst(500.0);
        assert!(thin > 0.0 && deep > 0.0, "a burst accelerates: {thin}, {deep}");
        assert!(thin > deep * 10.0, "the same burst matters more in a thin pool: {thin} vs {deep}");
    }

    #[test]
    fn selling_accelerates_negative() {
        let at = T0 + 60_000;
        let mut t: Vec<(i64, Trade)> = (0..40).map(|s| trade(T0 + s * 1000, Side::Buy, 1.0, 100.0)).collect();
        t.extend((40..60).map(|s| trade(T0 + s * 1000, Side::Sell, 5.0, 100.0)));
        let a = FlowBook::build(&t, BUCKET_MS)
            .buy_flow_acceleration(at, FLOW_WINDOW_MS, FAST_HALFLIFE_MS, SLOW_HALFLIFE_MS)
            .unwrap();
        assert!(a < 0.0, "a wave of selling is negative acceleration, got {a}");
    }

    /// One-sided flow reads toxic; balanced two-way flow does not. The clock
    /// is volume, so a busy pair and a quiet one are measured in the same unit.
    #[test]
    fn toxicity_is_one_sidedness_per_sol_of_volume() {
        let at = T0 + 60_000;
        let all_buys = FlowBook::build(&steady(60, 1.0), BUCKET_MS)
            .volume_clock_toxicity(at, FLOW_WINDOW_MS, TOXICITY_BUCKET_SOL)
            .unwrap();
        assert!((all_buys - 1.0).abs() < 1e-9, "pure buying is +1, got {all_buys}");

        let alternating: Vec<(i64, Trade)> = (0..60)
            .map(|s| trade(T0 + s * 1000, if s % 2 == 0 { Side::Buy } else { Side::Sell }, 1.0, 100.0))
            .collect();
        let balanced = FlowBook::build(&alternating, BUCKET_MS)
            .volume_clock_toxicity(at, FLOW_WINDOW_MS, TOXICITY_BUCKET_SOL)
            .unwrap();
        assert!(balanced.abs() < 0.2, "two-way flow is near zero, got {balanced}");

        let sells: Vec<(i64, Trade)> = (0..60).map(|s| trade(T0 + s * 1000, Side::Sell, 1.0, 100.0)).collect();
        let dumped = FlowBook::build(&sells, BUCKET_MS)
            .volume_clock_toxicity(at, FLOW_WINDOW_MS, TOXICITY_BUCKET_SOL)
            .unwrap();
        assert!((dumped + 1.0).abs() < 1e-9, "pure selling is -1, got {dumped}");
    }

    /// The reserve and the prints agree on a clean tape, and disagree by
    /// exactly what an unseen LP move took out.
    #[test]
    fn reserve_gap_is_zero_when_the_prints_explain_the_reserve() {
        let at = T0 + 60_000;
        // Each buy raises the reserve by its own size: a consistent tape.
        let consistent: Vec<(i64, Trade)> =
            (0..60).map(|s| trade(T0 + s * 1000, Side::Buy, 1.0, 100.0 + s as f64)).collect();
        let gap = FlowBook::build(&consistent, BUCKET_MS).reserve_flow_gap(at, FLOW_WINDOW_MS).unwrap();
        assert!(gap < 1e-9, "prints explain the reserve exactly, got {gap}");

        // Same prints, but 30 SOL left the pool without one: an LP removal.
        let mut pulled = consistent.clone();
        for (i, (_, t)) in pulled.iter_mut().enumerate() {
            if i >= 30 {
                t.pool_sol_reserve -= 30.0;
            }
        }
        let pulled_gap = FlowBook::build(&pulled, BUCKET_MS).reserve_flow_gap(at, FLOW_WINDOW_MS).unwrap();
        assert!(pulled_gap > 0.2, "30 SOL out of a ~130 SOL pool is a visible gap, got {pulled_gap}");
    }

    #[test]
    fn an_empty_book_answers_none_rather_than_zero() {
        let fb = FlowBook::build(&[], BUCKET_MS);
        assert!(fb.is_empty());
        assert_eq!(fb.net_flow_rate(T0, 60_000), None);
        assert_eq!(fb.volume_rate(T0, 60_000), None);
        assert_eq!(fb.ewma_net_rate(T0, 60_000, 10_000), None);
        assert_eq!(fb.pool_sol_at(T0, 60_000), None);
        assert_eq!(fb.buy_flow_acceleration(T0, 60_000, 10_000, 60_000), None);
        assert_eq!(fb.volume_clock_toxicity(T0, 60_000, 1.0), None);
        assert_eq!(fb.reserve_flow_gap(T0, 60_000), None);
        assert!(fb.window(T0, 60_000).is_empty());
    }

    #[test]
    fn a_window_shorter_than_a_bucket_still_reads_the_last_closed_one() {
        let fb = FlowBook::build(&steady(60, 1.0), BUCKET_MS);
        assert_eq!(fb.window(T0 + 35_000, 1_000).len(), 1);
        assert_eq!(fb.window(T0 + 35_000, 0).len(), 0);
    }
}
