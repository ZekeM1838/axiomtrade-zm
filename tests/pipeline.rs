//! End-to-end: recorder storage format -> journal -> replayer.
//!
//! Unit tests cover each piece. This covers the seam between them, which is
//! where a silent format mismatch would hide: the recorder stores the whole
//! `{"room":..,"content":..}` envelope verbatim, and the replayer must unwrap
//! `content`. If those two ever disagree, every recorded hour replays as zero
//! trades — with no error, just an empty result.
//!
//! Frames here are fed through `TapeWriter::record` with the exact arguments
//! the recorder binary passes, so this exercises the real write path.

use axiomtrade_rs::cost::{sol_to_lamports, CostModel};
use axiomtrade_rs::journal::Journal;
use axiomtrade_rs::strategy::gate::{Gate, GateContext, GateParams, UnavailablePolicy};
use axiomtrade_rs::tape::replay::{build_pair_tapes, replay, StoredFrame};
use axiomtrade_rs::tape::TapeWriter;
use serde_json::{json, Value};

const T0: i64 = 1_789_953_000_000;
const PAIR: &str = "851G7eJBavuNfn3QcU951tDZkQZK17XPLE2jCzuqtEEs";

fn trade_row(i: i64, ts: i64, price: f64, size: f64) -> Value {
    json!([
        format!("sig{i}"), "wallet", ts, i % 2, price, price * 112.0,
        size, size * 112.0, size / price, 80.0, 2.0e8, 0.0, 1, 0.00002
    ])
}

/// Write frames exactly as the recorder does: parse the raw text, then pass
/// `(room, content, raw, recv_ms)` to `TapeWriter::record`.
fn record_like_the_recorder(w: &mut TapeWriter, room: &str, content: Value, recv_ms: i64) {
    let raw = json!({ "room": room, "content": content }).to_string();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    let room = parsed["room"].as_str().unwrap();
    w.record(room, &parsed["content"], &raw, recv_ms).unwrap();
}

#[test]
fn recorded_trades_survive_the_round_trip_into_the_replayer() {
    let journal = Journal::open_in_memory().unwrap();
    let mut w = TapeWriter::new(journal, 7); // odd batch size: exercise partial flushes

    // 12 minutes of prints, one every 10s, plus noise from other rooms.
    let mut expected_trades = 0;
    for i in 0..72 {
        let t = T0 + i * 10_000;
        record_like_the_recorder(&mut w, &format!("t:{PAIR}"), json!([trade_row(i, t, 1e-6, 0.1)]), t);
        expected_trades += 1;
        record_like_the_recorder(&mut w, "sol-price", json!(112.7), t);
        record_like_the_recorder(&mut w, "block_hash", json!("AfWDnuUgxKMTwWM2"), t);
    }
    w.flush().unwrap();

    // Read back exactly as `trader replay` does.
    let rows = w.journal().read_trade_frames(None, None).unwrap();
    assert_eq!(rows.len(), 72, "only trade-room frames come back");

    let frames: Vec<StoredFrame> = rows
        .into_iter()
        .map(|(room, recv_ms, content)| StoredFrame { room, recv_ms, content })
        .collect();
    let tapes = build_pair_tapes(&frames);

    let tape = tapes.get(PAIR).expect("pair missing after round trip");
    assert_eq!(
        tape.trades.len(),
        expected_trades,
        "every recorded print must decode on the other side"
    );
    assert_eq!(tape.decode_errors, 0, "envelope format drifted between writer and reader");
}

#[test]
fn replay_runs_end_to_end_over_recorded_tape() {
    let journal = Journal::open_in_memory().unwrap();
    let mut w = TapeWriter::new(journal, 50);
    for i in 0..72 {
        let t = T0 + i * 10_000;
        record_like_the_recorder(&mut w, &format!("t:{PAIR}"), json!([trade_row(i, t, 1e-6, 0.1)]), t);
    }
    w.flush().unwrap();

    let frames: Vec<StoredFrame> = w
        .journal()
        .read_trade_frames(None, None)
        .unwrap()
        .into_iter()
        .map(|(room, recv_ms, content)| StoredFrame { room, recv_ms, content })
        .collect();
    let tapes = build_pair_tapes(&frames);

    let gate = Gate::short_gate()
        .with_policy("creator_risk", UnavailablePolicy::Permissive)
        .with_policy("concentration", UnavailablePolicy::Permissive);

    let (_, summary) = replay(&tapes, &gate, 5_000, |_, now| GateContext {
        cost: CostModel::default(),
        clip_lamports: sol_to_lamports(0.25),
        now_ms: now,
        params: GateParams::default(),
        mint_entries_ms: vec![],
        mint_last_exit_ms: None,
    });

    assert_eq!(summary.pairs, 1);
    assert!(summary.evaluations > 100, "12 minutes at 5s steps should be ~140 evaluations");
    assert_eq!(summary.decode_errors, 0);
    // A flat-price tape must never produce a would-enter.
    assert_eq!(summary.entries, 0, "flat price cannot clear an 8%+ round trip");
    // The two tape-less predicates must be reported as never having run.
    assert_eq!(summary.inactive_counts.get("creator_risk"), Some(&summary.evaluations));
    assert_eq!(summary.inactive_counts.get("concentration"), Some(&summary.evaluations));
}
