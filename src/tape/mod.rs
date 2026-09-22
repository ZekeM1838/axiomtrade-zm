//! Read-only WebSocket tape recorder.
//!
//! # This module cannot place an order
//!
//! That is a structural property, not a promise. It imports no trading client
//! and no executor. The only bytes it ever sends are `{"action":"join",...}`
//! subscription frames, and [`OutboundFrame`] is the sole type that can be
//! written to the socket — it has one variant and that variant is a join.
//! There is no code path from here to a transaction.
//!
//! This is a **module boundary, not a project-level stance**. The bot trades;
//! execution lives in `src/exec/` and arrives at Phase 1 step 8, after the
//! risk rails. A tape recorder that could also submit orders would be a worse
//! recorder and a worse executor, so the two never share a type.
//!
//! # Why record raw
//!
//! Every frame is persisted **unparsed**. The decode is the part most likely
//! to be wrong: the `t:<pair>` array positions were inferred and only then
//! verified against pool-reserve deltas, and two data models in this repo
//! turned out to be fabricated outright. A recorder that stored only its
//! interpretation would let a decoder bug destroy the tape permanently.
//!
//! # Why record at all, and why now
//!
//! The Phase 0 parameter sweep can only evaluate rules against history that
//! exists. Axiom streams that history for free, but only going forward — every
//! hour not recording is an hour the sweep will never see.

pub mod decode;
pub mod flow;
pub mod holders;
pub mod price;
pub mod replay;
pub mod signal_mode;
pub mod sim;
pub mod socket;
pub mod sweep;

use crate::journal::{Journal, TapeFrame};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Rooms observed on `wss://socket8.axiom.trade`.
///
/// Non-Solana chains namespace their rooms as `<chain>|<room>` (e.g.
/// `bnb-v2|b:0x…`); Solana rooms are bare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomKind {
    /// `t:<pair>` — per-trade prints. The tape.
    Trade,
    /// `stats-v2:<pair>` — 4 windows of [buys, sells, buyVol, sellVol, netVol].
    Stats,
    /// `td:<pair>` — dev / first-buyer tuples.
    TopDev,
    /// `smart_money_tx:<pair>`
    SmartMoney,
    /// `kol_tx:<pair>`
    Kol,
    /// `new_pairs` — token launches.
    NewPairs,
    /// `migrations` — bonding-curve migrations.
    Migrations,
    /// `block_hash` — recent blockhash, pushed for client-side tx building.
    BlockHash,
    /// `sol-price`, `sol-slot`, `sol-priority-fee-v3`, `jito-bribe-fee`.
    /// Bare scalars, no timestamps.
    Scalar,
    /// `price:<pair>` — **synthetic, written by the recorder, not a room.**
    /// One REST spot price per pair, for mark confirmation (TODOS #9).
    PairPrice,
    /// `user-tx:<uuid>` — this account's own transactions.
    UserTx,
    /// Anything unrecognised. Recorded anyway — an unknown room is data, not
    /// an error, and silently dropping it is the bug this repo already has.
    Other,
}

impl RoomKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoomKind::Trade => "trade",
            RoomKind::Stats => "stats",
            RoomKind::TopDev => "topdev",
            RoomKind::SmartMoney => "smart_money",
            RoomKind::Kol => "kol",
            RoomKind::NewPairs => "new_pairs",
            RoomKind::Migrations => "migrations",
            RoomKind::BlockHash => "block_hash",
            RoomKind::Scalar => "scalar",
            RoomKind::PairPrice => "pair_price",
            RoomKind::UserTx => "user_tx",
            RoomKind::Other => "other",
        }
    }
}

/// Classify a room name and extract its pair address, if it has one.
///
/// Chain-namespaced rooms (`bnb-v2|…`) classify as [`RoomKind::Other`]: this
/// bot is Solana-only and recording BNB rooms would be noise.
pub fn classify(room: &str) -> (RoomKind, Option<String>) {
    if room.contains('|') {
        return (RoomKind::Other, None);
    }
    match room {
        "new_pairs" => return (RoomKind::NewPairs, None),
        "migrations" => return (RoomKind::Migrations, None),
        "block_hash" => return (RoomKind::BlockHash, None),
        "sol-price" | "sol-slot" | "sol-priority-fee-v3" | "jito-bribe-fee" => {
            return (RoomKind::Scalar, None)
        }
        _ => {}
    }

    // Suffix-style rooms: `<pair>-dex-paid`, `<pair>_refresh`, `<pair>-wallet_funding`.
    for suffix in ["-dex-paid", "_refresh", "-wallet_funding"] {
        if let Some(pair) = room.strip_suffix(suffix) {
            return (RoomKind::Other, Some(pair.to_string()));
        }
    }

    // Prefix-style rooms: `<prefix>:<id>`.
    let Some((prefix, id)) = room.split_once(':') else {
        return (RoomKind::Other, None);
    };
    let kind = match prefix {
        "t" => RoomKind::Trade,
        "stats-v2" => RoomKind::Stats,
        "td" => RoomKind::TopDev,
        "smart_money_tx" => RoomKind::SmartMoney,
        "kol_tx" => RoomKind::Kol,
        "user-tx" => RoomKind::UserTx,
        "price" => RoomKind::PairPrice,
        _ => RoomKind::Other,
    };
    // `user-tx:` carries an account UUID, not a pair. Never store it as one.
    let pair = if kind == RoomKind::UserTx { None } else { Some(id.to_string()) };
    (kind, pair)
}

/// Pull the newest server timestamp out of a frame's content, if it has one.
///
/// A `t:<pair>` frame is a batch of trades, each a positional array with
/// `ts_ms` at index 2. The frame's event time is the newest trade in it — the
/// point at which the frame is current.
///
/// Returns `None` for rooms with no timestamp, which is most of them: every
/// scalar room and `block_hash` publish bare values. Callers must not treat
/// `None` as "now".
pub fn extract_event_ms(kind: &RoomKind, content: &Value) -> Option<i64> {
    if *kind != RoomKind::Trade {
        return None;
    }
    let rows = content.as_array()?;
    rows.iter()
        .filter_map(|row| row.as_array()?.get(2)?.as_i64())
        .filter(|ms| plausible_epoch_ms(*ms))
        .max()
}

/// Guard against reading a non-timestamp column as a timestamp.
///
/// 13-digit epoch milliseconds, roughly 2001-09 through 2286-11. A 10-digit
/// epoch-seconds value or a token amount will not pass.
fn plausible_epoch_ms(ms: i64) -> bool {
    (1_000_000_000_000..10_000_000_000_000).contains(&ms)
}

/// The only thing this module can send. One variant, and it is a subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundFrame {
    Join { room: String },
}

impl OutboundFrame {
    pub fn to_json(&self) -> String {
        match self {
            OutboundFrame::Join { room } => {
                // Shape confirmed against a live session:
                //   {"action":"join","room":"user-tx:…"}
                serde_json::json!({ "action": "join", "room": room }).to_string()
            }
        }
    }
}

/// Global rooms worth recording from the moment the socket opens.
pub fn default_global_rooms() -> Vec<String> {
    [
        "new_pairs",
        "migrations",
        "block_hash",
        "sol-price",
        "sol-slot",
        "sol-priority-fee-v3",
        "jito-bribe-fee",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Per-pair rooms to join when a new pair is discovered.
pub fn pair_rooms(pair: &str) -> Vec<String> {
    vec![
        format!("t:{pair}"),
        format!("stats-v2:{pair}"),
        format!("td:{pair}"),
        format!("smart_money_tx:{pair}"),
    ]
}

/// Buffers frames and flushes them in batches.
///
/// Batched because a per-frame fsync would dominate: `sol-priority-fee-v3`
/// alone runs at ~9.6 Hz before any pair subscriptions.
pub struct TapeWriter {
    journal: Journal,
    buf: Vec<TapeFrame>,
    flush_at: usize,
    pub total_written: u64,
}

impl TapeWriter {
    pub fn new(journal: Journal, flush_at: usize) -> Self {
        Self { journal, buf: Vec::with_capacity(flush_at), flush_at, total_written: 0 }
    }

    /// Record one inbound frame. `raw` is stored verbatim.
    pub fn record(
        &mut self,
        room: &str,
        content: &Value,
        raw: &str,
        recv_ms: i64,
    ) -> Result<(), crate::journal::JournalError> {
        let (kind, pair) = classify(room);
        self.buf.push(TapeFrame {
            room: room.to_string(),
            room_kind: kind.as_str().to_string(),
            pair_address: pair,
            recv_ms,
            event_ms: extract_event_ms(&kind, content),
            content: raw.to_string(),
        });
        if self.buf.len() >= self.flush_at {
            self.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<usize, crate::journal::JournalError> {
        if self.buf.is_empty() {
            return Ok(0);
        }
        let n = self.journal.append_tape_frames(&self.buf)?;
        self.buf.clear();
        self.total_written += n as u64;
        Ok(n)
    }

    pub fn pending(&self) -> usize {
        self.buf.len()
    }

    pub fn journal(&self) -> &Journal {
        &self.journal
    }
}

/// Bounded set of pairs being actively followed.
///
/// Capped because `new_pairs` is a firehose: the first recorded tape saw 44
/// launches in one minute. The cap alone was not enough, though: it filled
/// in six minutes and every later launch was ignored, while the pairs holding
/// the slots had gone quiet after ~3.5 minutes on average. So a pair with no
/// activity for `idle_ms` gives up its slot to the next launch.
///
/// An evicted pair stays joined on the socket (there is no confirmed leave
/// frame, and [`OutboundFrame`] can only join). A dead pair sends nothing, so
/// this costs nothing, and if it revives its frames are still recorded. It is
/// never re-joined.
pub struct PairSubscriptions {
    /// pair -> last activity (local ms).
    active: HashMap<String, i64>,
    /// Every pair ever joined, so none is joined twice.
    joined: HashSet<String>,
    cap: usize,
    idle_ms: i64,
    evicted: u64,
}

impl PairSubscriptions {
    pub fn new(cap: usize, idle_ms: i64) -> Self {
        Self { active: HashMap::new(), joined: HashSet::new(), cap, idle_ms, evicted: 0 }
    }

    /// Rooms to join for a newly discovered pair, or empty if it was joined
    /// before or every slot is held by a pair active within `idle_ms`.
    pub fn admit(&mut self, pair: &str, now_ms: i64) -> Vec<String> {
        if self.joined.contains(pair) {
            return Vec::new();
        }
        if self.active.len() >= self.cap {
            let idle_ms = self.idle_ms;
            let before = self.active.len();
            self.active.retain(|_, last| now_ms - *last <= idle_ms);
            self.evicted += (before - self.active.len()) as u64;
            if self.active.len() >= self.cap {
                return Vec::new();
            }
        }
        self.active.insert(pair.to_string(), now_ms);
        self.joined.insert(pair.to_string());
        pair_rooms(pair)
    }

    /// A frame arrived for this pair. Only pairs still holding a slot are
    /// refreshed; an evicted pair does not win its slot back.
    pub fn touch(&mut self, pair: &str, now_ms: i64) {
        if let Some(last) = self.active.get_mut(pair) {
            *last = (*last).max(now_ms);
        }
    }

    /// Pairs currently holding a slot: what a reconnect must re-join.
    pub fn active_pairs(&self) -> Vec<String> {
        self.active.keys().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.active.len()
    }
    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }
    pub fn at_cap(&self) -> bool {
        self.active.len() >= self.cap
    }
    pub fn joined_total(&self) -> usize {
        self.joined.len()
    }
    pub fn evicted_total(&self) -> u64 {
        self.evicted
    }
}

/// Pull a pair address out of a `new_pairs` frame.
///
/// The field name is unverified against a live payload, so several spellings
/// are tried and `None` is returned rather than guessing. A `None` here means
/// "did not recognise", never "no pair".
pub fn pair_from_new_pairs(content: &Value) -> Option<String> {
    let obj = content.as_object()?;
    for key in ["pairAddress", "pair_address", "pair"] {
        if let Some(v) = obj.get(key).and_then(|v| v.as_str()) {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_pair_scoped_rooms_and_extracts_the_pair() {
        let pair = "851G7eJBavuNfn3QcU951tDZkQZK17XPLE2jCzuqtEEs";
        for (room, want) in [
            (format!("t:{pair}"), RoomKind::Trade),
            (format!("stats-v2:{pair}"), RoomKind::Stats),
            (format!("td:{pair}"), RoomKind::TopDev),
            (format!("smart_money_tx:{pair}"), RoomKind::SmartMoney),
            (format!("kol_tx:{pair}"), RoomKind::Kol),
        ] {
            let (kind, got) = classify(&room);
            assert_eq!(kind, want, "room {room}");
            assert_eq!(got.as_deref(), Some(pair), "pair not extracted from {room}");
        }
    }

    #[test]
    fn classifies_global_rooms_with_no_pair() {
        for (room, want) in [
            ("new_pairs", RoomKind::NewPairs),
            ("migrations", RoomKind::Migrations),
            ("block_hash", RoomKind::BlockHash),
            ("sol-price", RoomKind::Scalar),
            ("sol-slot", RoomKind::Scalar),
            ("sol-priority-fee-v3", RoomKind::Scalar),
            ("jito-bribe-fee", RoomKind::Scalar),
        ] {
            let (kind, pair) = classify(room);
            assert_eq!(kind, want, "room {room}");
            assert_eq!(pair, None, "global room {room} must not yield a pair");
        }
    }

    /// `user-tx:` carries an account UUID. Storing it in `pair_address` would
    /// both corrupt pair queries and scatter an account identifier through the
    /// tape.
    #[test]
    fn user_tx_uuid_is_never_stored_as_a_pair() {
        let (kind, pair) = classify("user-tx:00000000-0000-4000-8000-000000000001");
        assert_eq!(kind, RoomKind::UserTx);
        assert_eq!(pair, None, "a UUID must never be recorded as a pair address");
    }

    #[test]
    fn chain_namespaced_rooms_are_not_mistaken_for_solana() {
        let (kind, pair) = classify("bnb-v2|b:0x138d81c5c721f8bc84b7e180b07cc70025da68e5");
        assert_eq!(kind, RoomKind::Other);
        assert_eq!(pair, None, "a BNB address must never land in pair_address");

        let (kind, _) = classify("bnb-v2|user-tx:00000000-0000-4000-8000-000000000001");
        assert_eq!(kind, RoomKind::Other);
    }

    #[test]
    fn suffix_style_rooms_yield_their_pair() {
        for suffix in ["-dex-paid", "_refresh", "-wallet_funding"] {
            let (_, pair) = classify(&format!("851G7{suffix}"));
            assert_eq!(pair.as_deref(), Some("851G7"), "suffix {suffix}");
        }
    }

    /// A `t:` frame is a batch; its event time is the newest trade in it.
    #[test]
    fn event_ms_is_the_newest_trade_in_the_batch() {
        let content = json!([
            ["sig1", "w", 1789953445100i64, 0, 1.0e-6],
            ["sig2", "w", 1789953445423i64, 1, 1.1e-6],
            ["sig3", "w", 1789953445200i64, 0, 1.2e-6],
        ]);
        assert_eq!(extract_event_ms(&RoomKind::Trade, &content), Some(1789953445423));
    }

    /// Rooms without timestamps must return None, never a fabricated "now".
    #[test]
    fn rooms_without_timestamps_return_none() {
        assert_eq!(extract_event_ms(&RoomKind::Scalar, &json!(112.725)), None);
        assert_eq!(extract_event_ms(&RoomKind::BlockHash, &json!("AfWDnuUg")), None);
        assert_eq!(extract_event_ms(&RoomKind::NewPairs, &json!({"pairAddress":"X"})), None);
    }

    /// Index 2 of a trade row is a timestamp. If a malformed frame puts a
    /// token amount or an epoch-seconds value there, it must be rejected
    /// rather than recorded as a date in 1970 or the year 50000.
    #[test]
    fn implausible_timestamps_are_rejected() {
        let epoch_seconds = json!([["s", "w", 1789953445i64, 0]]);
        assert_eq!(extract_event_ms(&RoomKind::Trade, &epoch_seconds), None);

        let token_amount = json!([["s", "w", 19256810000000000i64, 0]]);
        assert_eq!(extract_event_ms(&RoomKind::Trade, &token_amount), None);

        let zero = json!([["s", "w", 0i64, 0]]);
        assert_eq!(extract_event_ms(&RoomKind::Trade, &zero), None);
    }

    #[test]
    fn malformed_trade_frames_do_not_panic() {
        for bad in [json!(null), json!("nope"), json!([]), json!([[]]), json!([["only-one"]])] {
            assert_eq!(extract_event_ms(&RoomKind::Trade, &bad), None);
        }
    }

    /// The safety property: the only thing this module can emit is a join.
    #[test]
    fn the_only_outbound_frame_is_a_subscription() {
        let f = OutboundFrame::Join { room: "t:851G7".into() };
        let v: Value = serde_json::from_str(&f.to_json()).unwrap();
        assert_eq!(v["action"], "join");
        assert_eq!(v["room"], "t:851G7");
        assert_eq!(
            v.as_object().unwrap().len(),
            2,
            "a join frame carries exactly action and room; anything else is a new capability"
        );
    }

    #[test]
    fn subscriptions_are_deduped_and_capped() {
        let mut subs = PairSubscriptions::new(2, 180_000);
        assert_eq!(subs.admit("A", 0).len(), 4, "a new pair yields its four rooms");
        assert!(subs.admit("A", 0).is_empty(), "already subscribed");
        assert_eq!(subs.admit("B", 0).len(), 4);
        assert!(subs.at_cap());
        assert!(subs.admit("C", 1_000).is_empty(), "cap must hold while every slot is live");
        assert_eq!(subs.len(), 2);
    }

    /// The failure the first tape exposed: the cap filled in six minutes and
    /// every later launch was ignored while dead pairs held the slots.
    #[test]
    fn a_quiet_pair_gives_its_slot_to_the_next_launch() {
        let mut subs = PairSubscriptions::new(2, 180_000);
        subs.admit("DEAD", 0);
        subs.admit("LIVE", 0);
        subs.touch("LIVE", 170_000);
        assert_eq!(subs.admit("NEW", 200_000).len(), 4, "DEAD idle 200 s > 180 s: evicted");
        assert_eq!(subs.evicted_total(), 1);
        let mut active = subs.active_pairs();
        active.sort();
        assert_eq!(active, vec!["LIVE", "NEW"]);

        subs.touch("DEAD", 210_000);
        assert!(!subs.active_pairs().contains(&"DEAD".to_string()), "an evicted pair does not win its slot back");
        assert!(subs.admit("DEAD", 400_000).is_empty(), "never joined twice");
        assert_eq!(subs.joined_total(), 3);
    }

    #[test]
    fn new_pairs_field_name_is_tried_not_guessed() {
        assert_eq!(pair_from_new_pairs(&json!({"pairAddress": "P"})).as_deref(), Some("P"));
        assert_eq!(pair_from_new_pairs(&json!({"pair_address": "P"})).as_deref(), Some("P"));
        // Unrecognised shape returns None rather than inventing a pair.
        assert_eq!(pair_from_new_pairs(&json!({"somethingElse": "P"})), None);
        assert_eq!(pair_from_new_pairs(&json!({"pairAddress": ""})), None);
        assert_eq!(pair_from_new_pairs(&json!("not an object")), None);
    }

    #[test]
    fn writer_buffers_then_flushes_and_stores_raw() {
        let j = Journal::open_in_memory().unwrap();
        let mut w = TapeWriter::new(j, 3);
        let raw = r#"{"room":"sol-price","content":112.725}"#;

        for _ in 0..2 {
            w.record("sol-price", &json!(112.725), raw, 1).unwrap();
        }
        assert_eq!(w.pending(), 2);
        assert_eq!(w.journal().tape_frame_count().unwrap(), 0, "not flushed yet");

        w.record("sol-price", &json!(112.725), raw, 1).unwrap();
        assert_eq!(w.pending(), 0, "should auto-flush at the threshold");
        assert_eq!(w.journal().tape_frame_count().unwrap(), 3);
        assert_eq!(w.total_written, 3);
    }

    #[test]
    fn writer_flush_is_a_noop_when_empty() {
        let j = Journal::open_in_memory().unwrap();
        let mut w = TapeWriter::new(j, 10);
        assert_eq!(w.flush().unwrap(), 0);
    }

    #[test]
    fn default_room_set_is_all_global() {
        for r in default_global_rooms() {
            let (_, pair) = classify(&r);
            assert_eq!(pair, None, "{r} should be a global room");
        }
    }
}
