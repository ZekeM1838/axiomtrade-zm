//! Replay recorded tape through the decoder and the entry gate.
//!
//! This is the backbone of the Phase 0 sweep: given frames the recorder wrote,
//! reconstruct what the bot would have known about each pair at each instant,
//! and ask the gate what it would have done.
//!
//! # Point-in-time correctness
//!
//! The single property that makes a replay worth anything: **at time T the
//! gate sees only frames with `recv_ms <= T`.** A snapshot built from data
//! that arrived after the decision is the classic way a backtest lies, and it
//! lies in the flattering direction. Every snapshot here is built by
//! filtering on `recv_ms`, and there is a test that fails if a future frame
//! leaks in.
//!
//! `recv_ms` (local receipt) is the right clock for this, not the payload's
//! server `ts_ms`: the question is what the bot could have *known*, and it
//! knows a frame when it arrives.
//!
//! # What this does not do
//!
//! It does not simulate fills. A gate verdict of `Entered` here means "the
//! bot would have tried to enter", not "the bot would have been filled at this
//! price". Fill simulation — with the measured cost curve and the pool
//! reserves — is a separate layer, and adverse selection is precisely the gap
//! between the two that the transfer test exists to measure.

use super::decode::{decode_frame, PoolEvent, PoolEventKind, Trade};
use super::{classify, RoomKind};
use crate::strategy::gate::{CandidateSnapshot, Gate, GateContext, GateResult, TradePoint};
use serde_json::Value;
use std::collections::BTreeMap;

/// One stored frame as the replayer needs it.
#[derive(Debug, Clone)]
pub struct StoredFrame {
    pub room: String,
    pub recv_ms: i64,
    pub content: String,
}

/// Decoded tape for one pair, ordered by arrival.
#[derive(Debug, Clone, Default)]
pub struct PairTape {
    pub pair_address: String,
    /// `(recv_ms, trade)`, ascending by `recv_ms`.
    pub trades: Vec<(i64, Trade)>,
    /// Frames whose content failed to decode. Counted, never silently dropped.
    pub decode_errors: usize,
    /// `(recv_ms, event)`: liquidity added or removed, ascending by `recv_ms`.
    pub pool_events: Vec<(i64, PoolEvent)>,
    /// From this pair's `new_pairs` record, if one was recorded. Set by the
    /// caller after decoding; the trade rooms do not carry it.
    pub lp_burned_pct: Option<f64>,
    /// `(recv_ms, spot price)` from the recorder's REST mark confirmations
    /// (`price:<pair>` frames), ascending. Empty on tape recorded before the
    /// recorder polled for them. See [`crate::tape::price`].
    pub confirmations: Vec<(i64, f64)>,
    /// The prints folded into fixed buckets, built once by
    /// [`build_pair_tapes`]. A tape assembled by hand has an empty book until
    /// [`PairTape::rebuild_flow`] is called, and every query on an empty book
    /// answers `None` rather than a zero that would read as a measurement.
    pub flow: super::flow::FlowBook,
}

impl PairTape {
    /// Everything the bot could have known about this pair at `as_of_ms`.
    ///
    /// Filters on RECEIPT time. A trade that happened before `as_of_ms` but
    /// arrived after it is excluded, because the bot could not have seen it.
    pub fn snapshot_at(&self, as_of_ms: i64) -> CandidateSnapshot {
        let known: Vec<&Trade> = self
            .trades
            .iter()
            .filter(|(recv, _)| *recv <= as_of_ms)
            .map(|(_, t)| t)
            .collect();

        let pool_sol_reserve = known.last().map(|t| t.pool_sol_reserve).filter(|v| *v > 0.0);

        // Who is holding, from the same prints (`crate::tape::holders`).
        let holders = super::holders::profile(&self.trades, as_of_ms, super::holders::BUNDLE_WINDOW_MS);
        let seen = holders.holders > 0;

        CandidateSnapshot {
            pair_address: self.pair_address.clone(),
            pool_sol_reserve,
            lp_burned_pct: self.lp_burned_pct,
            top_holder_dump: seen.then_some(holders.top_holder_dump),
            top5_dump: seen.then_some(holders.top5_dump),
            launch_bundle_share: seen.then_some(holders.launch_bundle_share),
            holder_wallets: seen.then_some(holders.holders),
            trades: known
                .iter()
                .map(|t| TradePoint {
                    // The gate reasons about market time, so it gets the
                    // server's event time. Knowability was already enforced by
                    // the recv_ms filter above.
                    ts_ms: t.ts_ms,
                    price_sol: t.price_sol,
                    size_sol: t.size_sol,
                    is_buy: t.side == super::decode::Side::Buy,
                })
                .collect(),
            ..Default::default()
        }
    }

    /// When liquidity was first pulled from this pool, as the bot would have
    /// learned it (arrival time). After that the pair's price means nothing.
    pub fn liquidity_removed_at(&self) -> Option<i64> {
        self.pool_events
            .iter()
            .find(|(_, e)| e.kind == PoolEventKind::LiquidityRemoved)
            .map(|(recv, _)| *recv)
    }

    /// Fold this tape's prints into [`FlowBook`](super::flow::FlowBook)
    /// buckets. Call after the trades are in place and sorted.
    pub fn rebuild_flow(&mut self) {
        self.flow = super::flow::FlowBook::build(&self.trades, super::flow::BUCKET_MS);
    }

    pub fn first_recv_ms(&self) -> Option<i64> {
        self.trades.first().map(|(r, _)| *r)
    }
    pub fn last_recv_ms(&self) -> Option<i64> {
        self.trades.last().map(|(r, _)| *r)
    }
}

/// Group `t:<pair>` frames by pair and decode them.
///
/// Non-trade rooms are ignored here — they carry no prints. Frames that fail
/// to parse or decode are counted against their pair rather than discarded
/// without trace.
pub fn build_pair_tapes(frames: &[StoredFrame]) -> BTreeMap<String, PairTape> {
    let mut out: BTreeMap<String, PairTape> = BTreeMap::new();

    for f in frames {
        let (kind, pair) = classify(&f.room);
        if kind != RoomKind::Trade && kind != RoomKind::PairPrice {
            continue;
        }
        let Some(pair) = pair else { continue };
        let tape = out.entry(pair.clone()).or_insert_with(|| PairTape {
            pair_address: pair,
            ..Default::default()
        });

        // The recorder stores the whole envelope; the trades are in `content`.
        let content = match serde_json::from_str::<Value>(&f.content) {
            Ok(v) => v.get("content").cloned().unwrap_or(v),
            Err(_) => {
                tape.decode_errors += 1;
                continue;
            }
        };

        if kind == RoomKind::PairPrice {
            match crate::tape::price::price_from_content(&content) {
                Some(p) => tape.confirmations.push((f.recv_ms, p)),
                None => tape.decode_errors += 1,
            }
            continue;
        }

        match decode_frame(&kind, &content) {
            Ok(decoded) => {
                tape.decode_errors += decoded.errors.len();
                tape.trades.extend(decoded.trades.into_iter().map(|t| (f.recv_ms, t)));
                tape.pool_events.extend(decoded.pool_events.into_iter().map(|e| (f.recv_ms, e)));
            }
            Err(_) => tape.decode_errors += 1,
        }
    }

    for tape in out.values_mut() {
        // Stable sort keeps same-frame trades in their original order.
        tape.trades.sort_by_key(|(recv, _)| *recv);
        tape.pool_events.sort_by_key(|(recv, _)| *recv);
        tape.confirmations.sort_by_key(|(recv, _)| *recv);
        tape.rebuild_flow();
    }
    out
}

/// One gate decision during a replay.
#[derive(Debug, Clone)]
pub struct ReplayDecision {
    pub pair_address: String,
    pub as_of_ms: i64,
    pub verdict: String,
    pub entered: bool,
    pub inactive: Vec<&'static str>,
    pub inputs_json: String,
}

/// Summary of a replay across all pairs.
#[derive(Debug, Clone, Default)]
pub struct ReplaySummary {
    pub pairs: usize,
    pub evaluations: usize,
    pub entries: usize,
    /// verdict → count. The rejection breakdown, for this replay.
    ///
    /// Attributes each rejection to its FIRST blocker in registry order only.
    /// See `blocker_counts` for every cause.
    pub verdicts: BTreeMap<String, usize>,
    /// predicate → how many evaluations it blocked, counting EVERY blocker,
    /// not just the first.
    ///
    /// `verdicts` alone hides secondary causes: if `volume_trend` fails first,
    /// the breakdown blames it even when `creator_risk` would have blocked the
    /// same evaluation anyway. A sweep needs both views to know which
    /// predicates actually constrain the result.
    pub blocker_counts: BTreeMap<&'static str, usize>,
    /// predicate → how many evaluations it could not run. A predicate that was
    /// inactive for every evaluation contributed nothing to the result, and the
    /// summary has to say so or the sweep will overstate what it tested.
    pub inactive_counts: BTreeMap<&'static str, usize>,
    pub decode_errors: usize,
}

/// Step through each pair's tape and evaluate the gate every `step_ms`.
///
/// Only verdict **transitions** are returned as decisions, matching how the
/// live bot writes traces: a candidate failing the same check every five
/// seconds is one fact, not seven hundred. Every evaluation still counts in
/// the summary.
///
/// `make_ctx` builds the gate context for a given instant, so the caller
/// controls clip size, cost model and re-entry state.
pub fn replay<F>(
    tapes: &BTreeMap<String, PairTape>,
    gate: &Gate,
    step_ms: i64,
    mut make_ctx: F,
) -> (Vec<ReplayDecision>, ReplaySummary)
where
    F: FnMut(&str, i64) -> GateContext,
{
    assert!(step_ms > 0, "step_ms must be positive");
    let mut decisions = Vec::new();
    let mut summary = ReplaySummary { pairs: tapes.len(), ..Default::default() };

    for (pair, tape) in tapes {
        summary.decode_errors += tape.decode_errors;
        let (Some(start), Some(end)) = (tape.first_recv_ms(), tape.last_recv_ms()) else {
            continue;
        };

        let mut last_verdict: Option<String> = None;
        let mut t = start;
        while t <= end {
            let snap = tape.snapshot_at(t);
            let ctx = make_ctx(pair, t);
            let result: GateResult = gate.evaluate(&snap, &ctx);
            let verdict = result.verdict_string();

            summary.evaluations += 1;
            *summary.verdicts.entry(verdict.clone()).or_default() += 1;
            for name in result.inactive() {
                *summary.inactive_counts.entry(name).or_default() += 1;
            }
            for name in result.blockers() {
                *summary.blocker_counts.entry(name).or_default() += 1;
            }

            if last_verdict.as_deref() != Some(verdict.as_str()) {
                if result.entered() {
                    summary.entries += 1;
                }
                decisions.push(ReplayDecision {
                    pair_address: pair.clone(),
                    as_of_ms: t,
                    entered: result.entered(),
                    inactive: result.inactive(),
                    inputs_json: result.inputs_json(),
                    verdict: verdict.clone(),
                });
                last_verdict = Some(verdict);
            }
            t += step_ms;
        }
    }
    (decisions, summary)
}

/// How long pairs go between prints.
///
/// Answers a question the design cannot settle from first principles: how
/// often does a healthy pair go quiet for longer than the `StaleMark` limit?
/// With no mark-confirmation source wired, `StaleMark` exits a held position
/// after 10 s without a print, and every one of those exits costs a full
/// round trip. `per_pair_hour` is the rate it would fire at.
///
/// Measured on the server's event clock, between DISTINCT timestamps: several
/// prints in one block are one moment, not zero-length gaps that would drag
/// the percentiles down. Only gaps between two prints count — the stretch
/// after a pair's last print is not observable as a gap.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GapProfile {
    pub threshold_ms: i64,
    pub pairs: usize,
    pub gaps: usize,
    pub p50_ms: Option<i64>,
    pub p90_ms: Option<i64>,
    pub p99_ms: Option<i64>,
    pub max_ms: Option<i64>,
    pub over_threshold: usize,
    pub pairs_with_gap_over: usize,
    /// Sum over pairs of first-to-last print, the time the gaps were drawn from.
    pub observed_ms: i64,
}

impl GapProfile {
    /// Gaps over the threshold per hour of observed pair time.
    pub fn per_pair_hour(&self) -> Option<f64> {
        (self.observed_ms > 0).then(|| self.over_threshold as f64 / (self.observed_ms as f64 / 3_600_000.0))
    }
}

pub fn gap_profile(tapes: &BTreeMap<String, PairTape>, threshold_ms: i64) -> GapProfile {
    let mut all = Vec::new();
    let mut p = GapProfile { threshold_ms, pairs: tapes.len(), ..Default::default() };

    for tape in tapes.values() {
        let mut ts: Vec<i64> = tape.trades.iter().map(|(_, t)| t.ts_ms).collect();
        ts.sort_unstable();
        ts.dedup();
        if let (Some(a), Some(b)) = (ts.first(), ts.last()) {
            p.observed_ms += b - a;
        }
        let mut pair_over = false;
        for w in ts.windows(2) {
            let g = w[1] - w[0];
            if g > threshold_ms {
                p.over_threshold += 1;
                pair_over = true;
            }
            all.push(g);
        }
        p.pairs_with_gap_over += pair_over as usize;
    }

    all.sort_unstable();
    let q = |f: f64| -> Option<i64> {
        (!all.is_empty()).then(|| all[((all.len() - 1) as f64 * f).round() as usize])
    };
    p.gaps = all.len();
    p.p50_ms = q(0.50);
    p.p90_ms = q(0.90);
    p.p99_ms = q(0.99);
    p.max_ms = all.last().copied();
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::{sol_to_lamports, CostModel};
    use crate::strategy::gate::{GateParams, UnavailablePolicy};
    use serde_json::json;

    const T0: i64 = 1_789_953_000_000;
    const PAIR: &str = "851G7eJBavuNfn3QcU951tDZkQZK17XPLE2jCzuqtEEs";

    /// A full-width row in the verified layout.
    fn row(sig: &str, ts: i64, side: i64, price: f64, size: f64, reserve: f64) -> Value {
        json!([sig, "w", ts, side, price, price * 112.0, size, size * 112.0,
               size / price, reserve, 2.0e8, 0.0, 1, 0.00002])
    }

    fn frame(recv_ms: i64, rows: Vec<Value>) -> StoredFrame {
        StoredFrame {
            room: format!("t:{PAIR}"),
            recv_ms,
            content: json!({ "room": format!("t:{PAIR}"), "content": rows }).to_string(),
        }
    }

    fn ctx_at(now: i64) -> GateContext {
        GateContext {
            cost: CostModel::default(),
            clip_lamports: sol_to_lamports(0.25),
            now_ms: now,
            params: GateParams::default(),
            mint_entries_ms: vec![],
            mint_last_exit_ms: None,
        }
    }

    #[test]
    fn frames_group_by_pair_and_ignore_non_trade_rooms() {
        let frames = vec![
            frame(T0, vec![row("a", T0, 0, 1e-6, 0.1, 50.0)]),
            StoredFrame { room: "sol-price".into(), recv_ms: T0, content: "112.7".into() },
            StoredFrame {
                room: "t:OTHERPAIR".into(),
                recv_ms: T0,
                content: json!({"room":"t:OTHERPAIR","content":[row("b", T0, 1, 1e-6, 0.1, 50.0)]}).to_string(),
            },
        ];
        let tapes = build_pair_tapes(&frames);
        assert_eq!(tapes.len(), 2, "two trade pairs, sol-price ignored");
        assert_eq!(tapes[PAIR].trades.len(), 1);
    }

    /// THE property that makes a replay honest.
    ///
    /// A trade with an early server timestamp that ARRIVED late must not be
    /// visible before it arrived. If this leaks, every backtest flatters.
    #[test]
    fn a_snapshot_never_sees_a_frame_that_had_not_arrived() {
        let frames = vec![
            frame(T0, vec![row("early", T0, 0, 1e-6, 0.1, 50.0)]),
            // Server says it happened at T0+1s, but we received it at T0+60s.
            frame(T0 + 60_000, vec![row("late", T0 + 1_000, 0, 2e-6, 0.1, 60.0)]),
        ];
        let tapes = build_pair_tapes(&frames);
        let tape = &tapes[PAIR];

        let before = tape.snapshot_at(T0 + 30_000);
        assert_eq!(before.trades.len(), 1, "the late frame must not be visible yet");
        assert_eq!(before.pool_sol_reserve, Some(50.0));

        let after = tape.snapshot_at(T0 + 60_000);
        assert_eq!(after.trades.len(), 2);
        assert_eq!(after.pool_sol_reserve, Some(60.0), "reserve advances on arrival");
    }

    #[test]
    fn snapshot_uses_the_latest_known_reserve() {
        let frames = vec![
            frame(T0, vec![row("a", T0, 0, 1e-6, 0.1, 40.0)]),
            frame(T0 + 5_000, vec![row("b", T0 + 5_000, 0, 1e-6, 0.1, 45.0)]),
        ];
        let tape = &build_pair_tapes(&frames)[PAIR];
        assert_eq!(tape.snapshot_at(T0 + 1_000).pool_sol_reserve, Some(40.0));
        assert_eq!(tape.snapshot_at(T0 + 9_000).pool_sol_reserve, Some(45.0));
    }

    /// Corrupt frames are counted against their pair, never silently dropped.
    #[test]
    fn decode_failures_are_counted_not_dropped() {
        let frames = vec![
            frame(T0, vec![row("good", T0, 0, 1e-6, 0.1, 50.0), json!(["short"])]),
            StoredFrame { room: format!("t:{PAIR}"), recv_ms: T0 + 1, content: "not json".into() },
        ];
        let tape = &build_pair_tapes(&frames)[PAIR];
        assert_eq!(tape.trades.len(), 1);
        assert_eq!(tape.decode_errors, 2, "one short row + one unparseable frame");
    }

    #[test]
    fn frames_out_of_order_are_sorted_by_arrival() {
        let frames = vec![
            frame(T0 + 5_000, vec![row("second", T0 + 5_000, 0, 1e-6, 0.1, 50.0)]),
            frame(T0, vec![row("first", T0, 0, 1e-6, 0.1, 50.0)]),
        ];
        let tape = &build_pair_tapes(&frames)[PAIR];
        assert_eq!(tape.trades[0].1.signature, "first");
        assert_eq!(tape.trades[1].1.signature, "second");
    }

    /// Only transitions are emitted, but every evaluation is counted. A
    /// candidate that is rejected identically forty times is one decision.
    #[test]
    fn replay_emits_transitions_and_counts_every_evaluation() {
        // Ten minutes of a flat, liquid token — the gate will reject it the
        // same way throughout (warm-up, then no volatility).
        let frames: Vec<StoredFrame> = (0..=120)
            .map(|i| {
                let t = T0 + i * 5_000;
                frame(t, vec![row(&format!("s{i}"), t, (i % 2) as i64, 1e-6, 0.1, 80.0)])
            })
            .collect();
        let tapes = build_pair_tapes(&frames);
        let gate = Gate::short_gate()
            .with_policy("creator_risk", UnavailablePolicy::Permissive)
            .with_policy("concentration", UnavailablePolicy::Permissive);

        let (decisions, summary) = replay(&tapes, &gate, 5_000, |_, t| ctx_at(t));

        assert_eq!(summary.pairs, 1);
        assert_eq!(summary.evaluations, 121, "every step is evaluated");
        assert!(
            decisions.len() < summary.evaluations,
            "transitions ({}) must be far fewer than evaluations ({})",
            decisions.len(),
            summary.evaluations
        );
        let counted: usize = summary.verdicts.values().sum();
        assert_eq!(counted, summary.evaluations, "every evaluation lands in the breakdown");
        assert_eq!(summary.entries, 0, "a flat token must never enter");
    }

    /// Creator and holder data do not exist in the trade tape, so a replay
    /// over tape alone must report those predicates as inactive for EVERY
    /// evaluation. Otherwise the sweep would imply it tested them.
    #[test]
    fn predicates_with_no_tape_source_are_reported_inactive_throughout() {
        let frames: Vec<StoredFrame> = (0..=12)
            .map(|i| {
                let t = T0 + i * 60_000;
                frame(t, vec![row(&format!("s{i}"), t, 0, 1e-6, 0.1, 80.0)])
            })
            .collect();
        let tapes = build_pair_tapes(&frames);
        let gate = Gate::short_gate()
            .with_policy("creator_risk", UnavailablePolicy::Permissive)
            .with_policy("concentration", UnavailablePolicy::Permissive);

        let (_, summary) = replay(&tapes, &gate, 60_000, |_, t| ctx_at(t));
        for name in ["creator_risk", "concentration"] {
            assert_eq!(
                summary.inactive_counts.get(name).copied().unwrap_or(0),
                summary.evaluations,
                "{name} has no tape source and must be inactive on every evaluation"
            );
        }
    }

    /// With strict policies a tape-only replay can never enter: creator and
    /// holder data have no tape source, so they block every evaluation.
    ///
    /// This test originally asserted every VERDICT string was labelled
    /// `:unavailable`. That was false, and usefully so: `volume_trend` really
    /// does fail on flat volume, and it sits earlier in registry order, so the
    /// first-blocker verdict names it. `creator_risk` still blocked every
    /// evaluation — it just never got the credit. `blocker_counts` exists to
    /// expose exactly that.
    #[test]
    fn strict_tape_only_replay_never_enters_and_counts_every_blocker() {
        let frames: Vec<StoredFrame> = (0..=12)
            .map(|i| {
                let t = T0 + i * 60_000;
                frame(t, vec![row(&format!("s{i}"), t, 0, 1e-6, 0.1, 80.0)])
            })
            .collect();
        let tapes = build_pair_tapes(&frames);
        let (_, summary) = replay(&tapes, &Gate::short_gate(), 60_000, |_, t| ctx_at(t));

        assert_eq!(summary.entries, 0, "strict + no creator/holder data => cannot enter");

        // Both tape-less predicates blocked EVERY evaluation...
        for name in ["creator_risk", "concentration"] {
            assert_eq!(
                summary.blocker_counts.get(name).copied().unwrap_or(0),
                summary.evaluations,
                "{name} should block every evaluation"
            );
        }

        // ...even though the first-blocker breakdown does not name them
        // everywhere, because an earlier predicate failed first.
        let named_creator: usize = summary
            .verdicts
            .iter()
            .filter(|(v, _)| v.contains("creator_risk"))
            .map(|(_, n)| *n)
            .sum();
        assert!(
            named_creator < summary.evaluations,
            "first-blocker attribution should under-credit creator_risk; \
             that gap is why blocker_counts exists (verdicts: {:?})",
            summary.verdicts
        );
    }

    #[test]
    #[should_panic(expected = "step_ms must be positive")]
    fn a_zero_step_is_rejected_rather_than_looping_forever() {
        let tapes = BTreeMap::new();
        let _ = replay(&tapes, &Gate::short_gate(), 0, |_, t| ctx_at(t));
    }

    fn pair_frame(pair: &str, recv_ms: i64, rows: Vec<Value>) -> StoredFrame {
        StoredFrame {
            room: format!("t:{pair}"),
            recv_ms,
            content: json!({ "room": format!("t:{pair}"), "content": rows }).to_string(),
        }
    }

    #[test]
    fn gap_profile_measures_quiet_stretches_per_pair() {
        let r = |sig: &str, ts: i64| row(sig, ts, 0, 1e-6, 0.1, 50.0);
        let frames = vec![
            // Pair A: 2 s, then a 15 s silence, then 1 s. Two prints share a
            // block timestamp and must count as one moment.
            pair_frame("A", T0, vec![r("a1", T0), r("a1b", T0)]),
            pair_frame("A", T0 + 2_000, vec![r("a2", T0 + 2_000)]),
            pair_frame("A", T0 + 17_000, vec![r("a3", T0 + 17_000)]),
            pair_frame("A", T0 + 18_000, vec![r("a4", T0 + 18_000)]),
            // Pair B: busy, never quiet past 10 s.
            pair_frame("B", T0, vec![r("b1", T0)]),
            pair_frame("B", T0 + 10_000, vec![r("b2", T0 + 10_000)]),
            // Pair C: a single print, no gap to measure.
            pair_frame("C", T0, vec![r("c1", T0)]),
        ];
        let p = gap_profile(&build_pair_tapes(&frames), 10_000);

        assert_eq!(p.pairs, 3);
        assert_eq!(p.gaps, 4, "A: 2s, 15s, 1s; B: 10s. No zero-length gap from the shared block");
        assert_eq!(p.over_threshold, 1, "exactly 10 s is not over the limit");
        assert_eq!(p.pairs_with_gap_over, 1);
        assert_eq!(p.max_ms, Some(15_000));
        assert_eq!(p.observed_ms, 18_000 + 10_000);
        let rate = p.per_pair_hour().unwrap();
        assert!((rate - 1.0 / (28_000.0 / 3_600_000.0)).abs() < 1e-9);
    }

    #[test]
    fn gap_profile_of_nothing_is_empty_not_a_panic() {
        let p = gap_profile(&BTreeMap::new(), 10_000);
        assert_eq!(p.gaps, 0);
        assert_eq!(p.p50_ms, None);
        assert_eq!(p.per_pair_hour(), None);
    }
}
