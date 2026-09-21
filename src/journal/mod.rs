//! The journal: durable record of positions, fills and decisions.
//!
//! Everything the learning layer ever reads comes from here, so the invariants
//! below are load-bearing rather than stylistic.
//!
//! # Invariants
//!
//! 1. **Money is integer lamports. Token amounts are integer raw units.**
//!    `f64` appears only for `price_sol`, which is a quoted rate (SOL per whole
//!    token, already decimal-adjusted by Axiom), never an accounting quantity.
//!
//! 2. **`pair_address` is on every row.** Axiom is pair-keyed, not mint-keyed:
//!    passing a mint to its data endpoints returns empty. Mint is carried
//!    alongside because `/batched-transactions-from-user-v4` accepts both and
//!    the learning layer wants it.
//!
//! 3. **`origin` is on positions, fills AND traces.** A rejection trace has no
//!    position to inherit it from, and "which condition rejected the most
//!    candidates" is meaningless if a dry-run day blends into live numbers.
//!    It cannot be backfilled once rows exist.
//!
//! 4. **Schema is versioned and the guard refuses to read forward.** Opening a
//!    journal written by a newer binary fails loudly instead of misreading
//!    rows. That is the rollback-safety case: you discover it while trying to
//!    go back from a bad build, which is when you least want a second problem.
//!
//! 5. **Cost basis is average cost, fixed at acquisition.** `avg_cost_per_token`
//!    does not move when part of a position is sold, so the stop level stays
//!    stable across partial exits. FIFO would move it every slice.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Bump when the schema changes, and add a matching entry to [`MIGRATIONS`].
/// An older binary refuses to open a journal written at a higher version.
pub const SCHEMA_VERSION: i64 = 3;

/// Forward-only migrations, applied in order from the journal's current
/// version up to [`SCHEMA_VERSION`].
///
/// There is deliberately no down-migration. The rollback story is the version
/// guard: an older binary refuses to open a newer journal rather than
/// attempting to undo a schema change while holding real positions.
const MIGRATIONS: &[(i64, &str)] = &[(2, V2_TAPE_FRAMES), (3, V3_DAILY_LEDGER)];

#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error(
        "journal schema v{found} is newer than this binary supports (v{supported}). \
         This journal was written by a later build. Upgrade the binary, or start a \
         fresh journal — do NOT downgrade the schema, the rows will be misread."
    )]
    SchemaTooNew { found: i64, supported: i64 },

    #[error("journal is missing its schema_meta row; it may be corrupt or not a journal")]
    SchemaMissing,

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Which executor produced this row. The learning layer reads `Real` only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    Real,
    Paper,
    DryRun,
}

impl Origin {
    pub fn as_str(&self) -> &'static str {
        match self {
            Origin::Real => "Real",
            Origin::Paper => "Paper",
            Origin::DryRun => "DryRun",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "Real" => Some(Origin::Real),
            "Paper" => Some(Origin::Paper),
            "DryRun" => Some(Origin::DryRun),
            _ => None,
        }
    }
}

/// Position lifecycle.
///
/// ```text
///   Opening ──attributed──▶ Open ──partial──▶ Reducing ──full exit──▶ Closed
///      │                      │                   │
///      └── window elapsed ──▶ Unattributed ◀──────┘
///                                  │
///          reconciliation finds ───┴──▶ Orphaned
///          tokens with no journal row
/// ```
///
/// `Unattributed` and `Orphaned` both force flatten-and-alert: without a cost
/// basis no stop level can be computed, so the risk rails cannot protect the
/// position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PositionState {
    Opening,
    Open,
    Reducing,
    Closed,
    Unattributed,
    Orphaned,
}

impl PositionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            PositionState::Opening => "Opening",
            PositionState::Open => "Open",
            PositionState::Reducing => "Reducing",
            PositionState::Closed => "Closed",
            PositionState::Unattributed => "Unattributed",
            PositionState::Orphaned => "Orphaned",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "Opening" => PositionState::Opening,
            "Open" => PositionState::Open,
            "Reducing" => PositionState::Reducing,
            "Closed" => PositionState::Closed,
            "Unattributed" => PositionState::Unattributed,
            "Orphaned" => PositionState::Orphaned,
            _ => return None,
        })
    }

    /// Terminal states never transition again. Re-entering a mint creates a
    /// new `position_id` rather than reviving a closed row.
    pub fn is_terminal(&self) -> bool {
        matches!(self, PositionState::Closed)
    }

    /// States where real tokens are held but no cost basis is known, so the
    /// rails cannot compute a stop. These must flatten immediately.
    pub fn requires_flatten(&self) -> bool {
        matches!(self, PositionState::Unattributed | PositionState::Orphaned)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FillStatus {
    Filled,
    PartiallyFilled,
    /// Every leg failed. Contributes a fee and NO balance delta.
    Failed,
    /// Could not be matched to an order. Excluded from the learning layer
    /// rather than averaged in.
    Unattributed,
}

impl FillStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            FillStatus::Filled => "Filled",
            FillStatus::PartiallyFilled => "PartiallyFilled",
            FillStatus::Failed => "Failed",
            FillStatus::Unattributed => "Unattributed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn as_str(&self) -> &'static str {
        match self {
            Side::Buy => "Buy",
            Side::Sell => "Sell",
        }
    }
    /// Axiom's `t:<pair>` frame encodes side at index [3]: 0 = BUY, 1 = SELL.
    /// Verified against the sign of the pool SOL-reserve delta, 6/6 trades.
    pub fn from_axiom_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(Side::Buy),
            1 => Some(Side::Sell),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TraceKind {
    GateEvaluated,
    StopMoved,
    ExitTriggered,
}

impl TraceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TraceKind::GateEvaluated => "GateEvaluated",
            TraceKind::StopMoved => "StopMoved",
            TraceKind::ExitTriggered => "ExitTriggered",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FillRecord {
    pub fill_id: String,
    pub position_id: Option<String>,
    pub order_id: String,
    /// From Axiom's `/batched-transactions-from-user-v4`, which carries it
    /// directly — no slot-window correlation needed.
    pub signature: Option<String>,
    pub slot: Option<i64>,
    pub ts_ms: i64,
    pub wallet: String,
    pub pair_address: String,
    pub mint: String,
    pub side: Side,
    pub origin: Origin,
    pub status: FillStatus,
    /// Raw token units, signed. Positive on a buy.
    pub tokens_delta: i64,
    /// Lamports, signed. Negative on a buy.
    pub lamports_delta: i64,
    /// Axiom's `f` field. `total_sol` EXCLUDES this.
    pub fee_lamports: i64,
    /// SOL per whole token. Already decimal-adjusted by Axiom.
    pub price_sol: Option<f64>,
    /// How this fill was matched to an order, recorded so attribution is
    /// auditable rather than merely trusted.
    pub attribution_rule: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DecisionTrace {
    pub trace_id: String,
    /// `None` for rejections — they never became a position.
    pub position_id: Option<String>,
    pub origin: Origin,
    pub kind: TraceKind,
    pub pair_address: String,
    pub at_slot: Option<i64>,
    pub at_ms: i64,
    /// `Entered`, or `RejectedBy(<condition>)`, or an exit trigger name.
    pub verdict: String,
    /// Every gate input under its true name and unit. Assembled from the
    /// predicate registry's outputs, so a new condition cannot silently go
    /// unrecorded.
    pub inputs_json: String,
}

/// One raw WebSocket frame, stored verbatim. See [`V2_TAPE_FRAMES`].
#[derive(Debug, Clone)]
pub struct TapeFrame {
    pub room: String,
    /// Parsed room prefix: `trade`, `stats`, `new_pairs`, `migrations`, …
    pub room_kind: String,
    /// Extracted from the room name. `None` for global rooms.
    pub pair_address: Option<String>,
    /// LOCAL receipt time. Use this, and only this, for latency.
    pub recv_ms: i64,
    /// Server timestamp from the payload, when the room carries one.
    pub event_ms: Option<i64>,
    /// The original JSON, unparsed.
    pub content: String,
}

pub struct Journal {
    conn: Connection,
}

impl Journal {
    /// Open or create a journal, enforcing the schema-version guard.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, JournalError> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// In-memory journal, for tests.
    pub fn open_in_memory() -> Result<Self, JournalError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, JournalError> {
        // WAL so a reader never blocks the writer. Journal writes are buffered
        // off the main loop, but WAL also keeps an fsync from stalling a reader.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        let existing: Option<i64> = conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'version'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .unwrap_or(None)
            .and_then(|s| s.parse().ok());

        let mut at = match existing {
            Some(v) if v > SCHEMA_VERSION => {
                return Err(JournalError::SchemaTooNew { found: v, supported: SCHEMA_VERSION });
            }
            Some(v) => v,
            None => {
                conn.execute_batch(SCHEMA_V1)?;
                conn.execute(
                    "INSERT INTO schema_meta (key, value) VALUES ('version', '1')",
                    [],
                )?;
                1
            }
        };

        // Forward-only, one transaction per step, so a failure part-way leaves
        // the journal at the last version that fully applied rather than in a
        // half-migrated state.
        for (target, sql) in MIGRATIONS {
            if *target > at {
                let tx = conn.unchecked_transaction()?;
                tx.execute_batch(sql)?;
                tx.execute(
                    "UPDATE schema_meta SET value = ?1 WHERE key = 'version'",
                    params![target.to_string()],
                )?;
                tx.commit()?;
                at = *target;
            }
        }

        debug_assert_eq!(at, SCHEMA_VERSION, "migrations did not reach SCHEMA_VERSION");
        Ok(Self { conn })
    }

    pub fn schema_version(&self) -> Result<i64, JournalError> {
        let v: String = self
            .conn
            .query_row("SELECT value FROM schema_meta WHERE key = 'version'", [], |r| r.get(0))
            .optional()?
            .ok_or(JournalError::SchemaMissing)?;
        Ok(v.parse().unwrap_or(0))
    }

    pub fn insert_fill(&self, f: &FillRecord) -> Result<(), JournalError> {
        self.conn.execute(
            "INSERT INTO fills (fill_id, position_id, order_id, signature, slot, ts_ms,
                 wallet, pair_address, mint, side, origin, status, tokens_delta,
                 lamports_delta, fee_lamports, price_sol, attribution_rule)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
            params![
                f.fill_id, f.position_id, f.order_id, f.signature, f.slot, f.ts_ms,
                f.wallet, f.pair_address, f.mint, f.side.as_str(), f.origin.as_str(),
                f.status.as_str(), f.tokens_delta, f.lamports_delta, f.fee_lamports,
                f.price_sol, f.attribution_rule,
            ],
        )?;
        Ok(())
    }

    pub fn insert_trace(&self, t: &DecisionTrace) -> Result<(), JournalError> {
        self.conn.execute(
            "INSERT INTO decision_traces (trace_id, position_id, origin, kind,
                 pair_address, at_slot, at_ms, verdict, inputs_json)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                t.trace_id, t.position_id, t.origin.as_str(), t.kind.as_str(),
                t.pair_address, t.at_slot, t.at_ms, t.verdict, t.inputs_json,
            ],
        )?;
        Ok(())
    }

    /// Count traces by verdict for one origin. This is the rejection breakdown
    /// that tells you whether the gate is sane — and the reason `origin` had to
    /// be on the trace table rather than inferred from a position.
    pub fn rejection_breakdown(
        &self,
        origin: Origin,
    ) -> Result<Vec<(String, i64)>, JournalError> {
        let mut stmt = self.conn.prepare(
            "SELECT verdict, COUNT(*) FROM decision_traces
             WHERE origin = ?1 AND kind = 'GateEvaluated'
             GROUP BY verdict ORDER BY COUNT(*) DESC",
        )?;
        let rows = stmt
            .query_map(params![origin.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Checkpoint for startup reconciliation.
    ///
    /// `getSignaturesForAddress` paginates by SIGNATURE (`before`/`until`), not
    /// by slot, so the signature is what must be stored. The slot rides along
    /// for ordering and logging only.
    pub fn set_checkpoint(
        &self,
        wallet: &str,
        signature: &str,
        slot: i64,
        now_ms: i64,
    ) -> Result<(), JournalError> {
        self.conn.execute(
            "INSERT INTO checkpoints (wallet, last_signature, last_slot, updated_at_ms)
             VALUES (?1,?2,?3,?4)
             ON CONFLICT(wallet) DO UPDATE SET
                 last_signature = excluded.last_signature,
                 last_slot      = excluded.last_slot,
                 updated_at_ms  = excluded.updated_at_ms",
            params![wallet, signature, slot, now_ms],
        )?;
        Ok(())
    }

    /// Append raw frames in one transaction.
    ///
    /// Batched because the recorder writes off the main loop and a per-frame
    /// fsync would dominate at the observed `sol-priority-fee-v3` rate of
    /// ~9.6 Hz, never mind an active `t:<pair>`.
    pub fn append_tape_frames(&self, frames: &[TapeFrame]) -> Result<usize, JournalError> {
        if frames.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO tape_frames (room, room_kind, pair_address, recv_ms, event_ms, content)
                 VALUES (?1,?2,?3,?4,?5,?6)",
            )?;
            for f in frames {
                stmt.execute(params![
                    f.room,
                    f.room_kind,
                    f.pair_address,
                    f.recv_ms,
                    f.event_ms,
                    f.content
                ])?;
            }
        }
        tx.commit()?;
        Ok(frames.len())
    }

    /// Read trade-room frames back out, ordered by arrival.
    ///
    /// Filters on `room_kind = 'trade'` because the replayer only reads prints;
    /// scalar rooms at ~9.6 Hz would otherwise dominate the read. Returns raw
    /// content — decoding is the replayer's job, so a better decoder can always
    /// re-read the same history.
    pub fn read_trade_frames(
        &self,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> Result<Vec<(String, i64, String)>, JournalError> {
        let mut stmt = self.conn.prepare(
            "SELECT room, recv_ms, content FROM tape_frames
             WHERE room_kind = 'trade'
               AND (?1 IS NULL OR recv_ms >= ?1)
               AND (?2 IS NULL OR recv_ms <= ?2)
             ORDER BY recv_ms, frame_id",
        )?;
        let rows = stmt
            .query_map(params![since_ms, until_ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Every frame of one room kind (`new_pairs`, `smart_money`, …), ordered by
    /// arrival, as `(room, recv_ms, content)`. Raw content, like the trade read.
    pub fn read_frames_by_kind(&self, room_kind: &str) -> Result<Vec<(String, i64, String)>, JournalError> {
        let mut stmt = self.conn.prepare(
            "SELECT room, recv_ms, content FROM tape_frames WHERE room_kind = ?1 ORDER BY recv_ms, frame_id",
        )?;
        let rows = stmt
            .query_map(params![room_kind], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Earliest and latest recorded arrival, for reporting coverage.
    pub fn tape_span(&self) -> Result<Option<(i64, i64)>, JournalError> {
        Ok(self
            .conn
            .query_row(
                "SELECT MIN(recv_ms), MAX(recv_ms) FROM tape_frames",
                [],
                |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?)),
            )
            .map(|(a, b)| a.zip(b))?)
    }

    /// Stretches where the recorder received NOTHING for at least
    /// `min_gap_ms`, as `(last frame before, first frame after)`.
    ///
    /// `sol-slot` alone ticks several times a second, so a silence across
    /// every room is the recorder being down or reconnecting, not a quiet
    /// market. Anything simulated across one of these is fiction.
    pub fn coverage_gaps(&self, min_gap_ms: i64) -> Result<Vec<(i64, i64)>, JournalError> {
        let mut stmt = self.conn.prepare(
            "SELECT prev, recv_ms FROM (
                 SELECT recv_ms, LAG(recv_ms) OVER (ORDER BY recv_ms) AS prev FROM tape_frames
             ) WHERE prev IS NOT NULL AND recv_ms - prev >= ?1
             ORDER BY prev",
        )?;
        let rows = stmt
            .query_map(params![min_gap_ms], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The most recently recorded pair that actually traded, for probes that
    /// need a live pair address rather than a hardcoded one that goes stale.
    /// `None` on an empty tape.
    pub fn latest_traded_pair(&self) -> Result<Option<String>, JournalError> {
        Ok(self
            .conn
            .query_row(
                "SELECT pair_address FROM tape_frames
                 WHERE room_kind = 'trade' AND pair_address IS NOT NULL
                 ORDER BY frame_id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn tape_frame_count(&self) -> Result<i64, JournalError> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM tape_frames", [], |r| r.get(0))?)
    }

    /// Frames recorded per room kind. The recorder prints this so a silently
    /// dead subscription is visible rather than looking like a quiet market.
    pub fn tape_counts_by_kind(&self) -> Result<Vec<(String, i64)>, JournalError> {
        let mut stmt = self.conn.prepare(
            "SELECT room_kind, COUNT(*) FROM tape_frames
             GROUP BY room_kind ORDER BY COUNT(*) DESC",
        )?;
        Ok(stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn checkpoint(&self, wallet: &str) -> Result<Option<(String, i64)>, JournalError> {
        Ok(self
            .conn
            .query_row(
                "SELECT last_signature, last_slot FROM checkpoints WHERE wallet = ?1",
                params![wallet],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// Add realized PnL to one UTC day's ledger. Negative is a loss.
    ///
    /// An increment, not an overwrite, so two realizations on the same day
    /// cannot clobber each other. See [`V3_DAILY_LEDGER`].
    pub fn add_realized(
        &self,
        origin: Origin,
        utc_day: i64,
        delta_lamports: i64,
        now_ms: i64,
    ) -> Result<(), JournalError> {
        self.conn.execute(
            "INSERT INTO daily_ledger (utc_day, origin, realized_net_lamports, realizations, updated_at_ms)
             VALUES (?1, ?2, ?3, 1, ?4)
             ON CONFLICT(utc_day, origin) DO UPDATE SET
                 realized_net_lamports = realized_net_lamports + excluded.realized_net_lamports,
                 realizations          = realizations + 1,
                 updated_at_ms         = excluded.updated_at_ms",
            params![utc_day, origin.as_str(), delta_lamports, now_ms],
        )?;
        Ok(())
    }

    /// Net realized PnL for one UTC day and origin. Zero when nothing was
    /// realized that day, which is also what a fresh day must read as.
    pub fn realized_for_day(&self, origin: Origin, utc_day: i64) -> Result<i64, JournalError> {
        Ok(self
            .conn
            .query_row(
                "SELECT realized_net_lamports FROM daily_ledger WHERE utc_day = ?1 AND origin = ?2",
                params![utc_day, origin.as_str()],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }
}

/// Realized PnL per UTC day, per origin.
///
/// This is what the daily loss cap reads on restart. The cap resets at
/// 00:00 UTC, an absolute boundary, precisely because the counter is reloaded
/// from here: a rolling 24h window would need every realization's timestamp,
/// and a restart would otherwise forget the morning's losses.
///
/// Keyed by origin as well as day. A paper-trading loss must never consume
/// the real account's cap, and a real loss must never be hidden by a paper
/// win on the same day.
///
/// Once the fill reader lands, `add_realized` belongs in the same transaction
/// as the fill that realized the PnL, so a crash between the two cannot leave
/// the cap under-counted.
const V3_DAILY_LEDGER: &str = r#"
CREATE TABLE daily_ledger (
    utc_day               INTEGER NOT NULL,
    origin                TEXT NOT NULL,
    realized_net_lamports INTEGER NOT NULL DEFAULT 0,
    realizations          INTEGER NOT NULL DEFAULT 0,
    updated_at_ms         INTEGER NOT NULL,
    PRIMARY KEY (utc_day, origin)
);
"#;

/// Raw WebSocket frames, stored **unparsed**.
///
/// The content column holds the original JSON exactly as it arrived. That is
/// deliberate and it is the single most important decision in this table.
///
/// Every decode in this project has been provisional — the `t:<pair>` array
/// positions were inferred and then verified against pool-reserve deltas, and
/// two Axiom models in this repo turned out to be fabricated. If the recorder
/// stored only its interpretation, a decoder bug would silently destroy the
/// tape forever. Storing raw means a better decoder can re-process history.
///
/// Both clocks are kept and they are NOT interchangeable. `recv_ms` is local
/// receipt time; `event_ms` is the server timestamp from the payload. Frame
/// arrival minus event time measured at −53 ms median because the browser
/// clock trails Axiom's, so latency must be derived from one clock only —
/// never by subtracting one column from the other.
const V2_TAPE_FRAMES: &str = r#"
CREATE TABLE tape_frames (
    frame_id     INTEGER PRIMARY KEY AUTOINCREMENT,
    room         TEXT NOT NULL,
    room_kind    TEXT NOT NULL,
    pair_address TEXT,
    recv_ms      INTEGER NOT NULL,
    event_ms     INTEGER,
    content      TEXT NOT NULL
);

CREATE INDEX idx_tape_room_recv ON tape_frames(room, recv_ms);
CREATE INDEX idx_tape_pair_recv ON tape_frames(pair_address, recv_ms);
CREATE INDEX idx_tape_kind      ON tape_frames(room_kind, recv_ms);
"#;

const SCHEMA_V1: &str = r#"
CREATE TABLE schema_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE positions (
    position_id            TEXT PRIMARY KEY,
    pair_address           TEXT NOT NULL,
    mint                   TEXT NOT NULL,
    wallet                 TEXT NOT NULL,
    origin                 TEXT NOT NULL,
    decimals               INTEGER NOT NULL,
    state                  TEXT NOT NULL,
    tokens_acquired        INTEGER NOT NULL DEFAULT 0,
    tokens_held            INTEGER NOT NULL DEFAULT 0,
    cost_basis_lamports    INTEGER NOT NULL DEFAULT 0,
    realized_lamports      INTEGER NOT NULL DEFAULT 0,
    high_water_mark_price  REAL,
    mfe_bps                INTEGER,
    max_drawdown_bps       INTEGER,
    settings_snapshot      TEXT NOT NULL,
    opened_slot            INTEGER,
    closed_slot            INTEGER,
    opened_at_ms           INTEGER NOT NULL,
    closed_at_ms           INTEGER
);

CREATE TABLE fills (
    fill_id          TEXT PRIMARY KEY,
    position_id      TEXT REFERENCES positions(position_id),
    order_id         TEXT NOT NULL,
    signature        TEXT,
    slot             INTEGER,
    ts_ms            INTEGER NOT NULL,
    wallet           TEXT NOT NULL,
    pair_address     TEXT NOT NULL,
    mint             TEXT NOT NULL,
    side             TEXT NOT NULL,
    origin           TEXT NOT NULL,
    status           TEXT NOT NULL,
    tokens_delta     INTEGER NOT NULL,
    lamports_delta   INTEGER NOT NULL,
    fee_lamports     INTEGER NOT NULL,
    price_sol        REAL,
    attribution_rule TEXT
);

CREATE TABLE decision_traces (
    trace_id     TEXT PRIMARY KEY,
    position_id  TEXT REFERENCES positions(position_id),
    origin       TEXT NOT NULL,
    kind         TEXT NOT NULL,
    pair_address TEXT NOT NULL,
    at_slot      INTEGER,
    at_ms        INTEGER NOT NULL,
    verdict      TEXT NOT NULL,
    inputs_json  TEXT NOT NULL
);

CREATE TABLE checkpoints (
    wallet         TEXT PRIMARY KEY,
    last_signature TEXT,
    last_slot      INTEGER,
    updated_at_ms  INTEGER NOT NULL
);

CREATE INDEX idx_fills_position   ON fills(position_id);
CREATE INDEX idx_fills_signature  ON fills(signature);
CREATE INDEX idx_fills_pair_ts    ON fills(pair_address, ts_ms);
CREATE INDEX idx_fills_origin     ON fills(origin);
CREATE INDEX idx_traces_origin    ON decision_traces(origin, kind);
CREATE INDEX idx_traces_pair_ts   ON decision_traces(pair_address, at_ms);
CREATE INDEX idx_positions_state  ON positions(state);
CREATE INDEX idx_positions_origin ON positions(origin);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fill(origin: Origin, status: FillStatus) -> FillRecord {
        FillRecord {
            fill_id: uuid::Uuid::new_v4().to_string(),
            position_id: None,
            order_id: "ord-1".into(),
            signature: Some("4rFiM5wisV7e".into()),
            slot: Some(448903541),
            ts_ms: 1789953445423,
            wallet: "Fixture1111111111111111111111111111111111111".into(),
            pair_address: "851G7eJBavuNfn3QcU951tDZkQZK17XPLE2jCzuqtEEs".into(),
            mint: "CBLgLg4rjkqqwXuZjR1WAqWet2vR68Vne32J2bFLpump".into(),
            side: Side::Buy,
            origin,
            status,
            tokens_delta: 19_256_810_000,
            lamports_delta: -19_800_000,
            fee_lamports: 6_195_000,
            price_sol: Some(1.0160e-6),
            attribution_rule: Some("axiom_signature".into()),
        }
    }

    #[test]
    fn fresh_journal_gets_current_schema_version() {
        let j = Journal::open_in_memory().unwrap();
        assert_eq!(j.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn schema_guard_refuses_a_newer_journal() {
        let dir = tempdir();
        let path = dir.join("j.sqlite");

        // Write a journal claiming a future schema.
        {
            let j = Journal::open(&path).unwrap();
            j.conn
                .execute("UPDATE schema_meta SET value = ?1 WHERE key='version'", params!["999"])
                .unwrap();
        }

        match Journal::open(&path) {
            Err(JournalError::SchemaTooNew { found, supported }) => {
                assert_eq!(found, 999);
                assert_eq!(supported, SCHEMA_VERSION);
            }
            Ok(_) => panic!("expected SchemaTooNew, but the journal opened successfully"),
            Err(e) => panic!("expected SchemaTooNew, got: {e}"),
        }
    }

    #[test]
    fn reopening_an_existing_journal_does_not_wipe_it() {
        let dir = tempdir();
        let path = dir.join("j.sqlite");
        {
            let j = Journal::open(&path).unwrap();
            j.insert_fill(&sample_fill(Origin::Real, FillStatus::Filled)).unwrap();
        }
        let j = Journal::open(&path).unwrap();
        let n: i64 = j.conn.query_row("SELECT COUNT(*) FROM fills", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "reopen must not recreate the schema over existing rows");
    }

    /// The reason `origin` is on the trace table: a rejection has no position
    /// to inherit it from, so without it a dry-run day is indistinguishable
    /// from live numbers in the rejection breakdown.
    #[test]
    fn rejection_breakdown_is_scoped_by_origin() {
        let j = Journal::open_in_memory().unwrap();
        let mk = |origin, verdict: &str| DecisionTrace {
            trace_id: uuid::Uuid::new_v4().to_string(),
            position_id: None,
            origin,
            kind: TraceKind::GateEvaluated,
            pair_address: "851G7".into(),
            at_slot: None,
            at_ms: 1789953445423,
            verdict: verdict.into(),
            inputs_json: "{}".into(),
        };

        for _ in 0..5 {
            j.insert_trace(&mk(Origin::DryRun, "RejectedBy(liquidity)")).unwrap();
        }
        j.insert_trace(&mk(Origin::Real, "RejectedBy(concentration)")).unwrap();

        let dry = j.rejection_breakdown(Origin::DryRun).unwrap();
        assert_eq!(dry, vec![("RejectedBy(liquidity)".to_string(), 5)]);

        let real = j.rejection_breakdown(Origin::Real).unwrap();
        assert_eq!(real, vec![("RejectedBy(concentration)".to_string(), 1)]);

        // Blended, this would read as 6 rejections and hide which run produced them.
        assert_ne!(dry, real);
    }

    #[test]
    fn checkpoint_stores_a_signature_not_a_slot() {
        let j = Journal::open_in_memory().unwrap();
        let w = "FmWeYPf";
        assert!(j.checkpoint(w).unwrap().is_none());

        j.set_checkpoint(w, "sig-a", 100, 1).unwrap();
        j.set_checkpoint(w, "sig-b", 200, 2).unwrap();

        let (sig, slot) = j.checkpoint(w).unwrap().unwrap();
        assert_eq!(sig, "sig-b", "upsert must overwrite, not duplicate");
        assert_eq!(slot, 200);
    }

    #[test]
    fn origin_and_state_round_trip_through_strings() {
        for o in [Origin::Real, Origin::Paper, Origin::DryRun] {
            assert_eq!(Origin::parse(o.as_str()), Some(o));
        }
        for s in [
            PositionState::Opening,
            PositionState::Open,
            PositionState::Reducing,
            PositionState::Closed,
            PositionState::Unattributed,
            PositionState::Orphaned,
        ] {
            assert_eq!(PositionState::parse(s.as_str()), Some(s));
        }
        assert_eq!(Origin::parse("Nonsense"), None);
    }

    #[test]
    fn unattributed_and_orphaned_demand_a_flatten() {
        assert!(PositionState::Unattributed.requires_flatten());
        assert!(PositionState::Orphaned.requires_flatten());
        assert!(!PositionState::Open.requires_flatten());
        assert!(PositionState::Closed.is_terminal());
        assert!(!PositionState::Open.is_terminal());
    }

    /// Axiom encodes side at `t:<pair>[3]`. Verified against the pool reserve
    /// delta sign across 6/6 consecutive trades, not from a field label.
    #[test]
    fn axiom_side_codes_map_correctly() {
        assert_eq!(Side::from_axiom_code(0), Some(Side::Buy));
        assert_eq!(Side::from_axiom_code(1), Some(Side::Sell));
        assert_eq!(Side::from_axiom_code(2), None, "unknown codes must not silently become Buy");
    }

    /// A buy whose legs all failed: fee charged, no tokens. Must be storable
    /// without inventing a position, and must not imply a cost basis.
    #[test]
    fn failed_fill_records_a_fee_and_no_tokens() {
        let j = Journal::open_in_memory().unwrap();
        let mut f = sample_fill(Origin::Real, FillStatus::Failed);
        f.tokens_delta = 0;
        f.lamports_delta = 0;
        f.fee_lamports = 6_195_000;
        f.position_id = None;
        j.insert_fill(&f).unwrap();

        let (tokens, fee): (i64, i64) = j
            .conn
            .query_row(
                "SELECT tokens_delta, fee_lamports FROM fills WHERE status='Failed'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(tokens, 0);
        assert!(fee > 0, "a failed buy still costs a fee");
    }

    /// A journal created at v1 must migrate forward WITHOUT losing rows. This
    /// is the case that matters on a real machine: `doctor` already created a
    /// v1 journal before the tape table existed.
    #[test]
    fn v1_journal_migrates_to_current_without_data_loss() {
        let dir = tempdir();
        let path = dir.join("j.sqlite");

        // Build a v1 journal by hand, exactly as the old code would have.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute("INSERT INTO schema_meta (key, value) VALUES ('version','1')", [])
                .unwrap();
            conn.execute(
                "INSERT INTO checkpoints (wallet, last_signature, last_slot, updated_at_ms)
                 VALUES ('W','sig-pre-migration',42,1)",
                [],
            )
            .unwrap();
        }

        let j = Journal::open(&path).unwrap();
        assert_eq!(j.schema_version().unwrap(), SCHEMA_VERSION, "must migrate to current");

        // Pre-migration row survived.
        let (sig, slot) = j.checkpoint("W").unwrap().unwrap();
        assert_eq!(sig, "sig-pre-migration");
        assert_eq!(slot, 42);

        // And the new tables are usable.
        assert_eq!(j.tape_frame_count().unwrap(), 0);
        assert_eq!(j.realized_for_day(Origin::Real, 20_716).unwrap(), 0);
    }

    #[test]
    fn daily_ledger_accumulates_per_day_and_per_origin() {
        let j = Journal::open_in_memory().unwrap();
        let day = 20_716;

        j.add_realized(Origin::Real, day, -76_500_000, 1).unwrap();
        j.add_realized(Origin::Real, day, 40_000_000, 2).unwrap();
        assert_eq!(j.realized_for_day(Origin::Real, day).unwrap(), -36_500_000, "increments, not overwrites");

        // A paper loss must not consume the real cap, nor a paper win hide a real loss.
        j.add_realized(Origin::Paper, day, 500_000_000, 3).unwrap();
        assert_eq!(j.realized_for_day(Origin::Real, day).unwrap(), -36_500_000);
        assert_eq!(j.realized_for_day(Origin::Paper, day).unwrap(), 500_000_000);

        // The next UTC day starts at zero.
        assert_eq!(j.realized_for_day(Origin::Real, day + 1).unwrap(), 0);
    }

    #[test]
    fn coverage_gaps_find_silences_across_every_room() {
        let j = Journal::open_in_memory().unwrap();
        let f = |room: &str, t: i64| TapeFrame {
            room: room.into(),
            room_kind: "scalar".into(),
            pair_address: None,
            recv_ms: t,
            event_ms: None,
            content: "1".into(),
        };
        j.append_tape_frames(&[f("sol-slot", 0), f("sol-slot", 400), f("t:P", 900), f("sol-slot", 60_900), f("sol-slot", 61_000)])
            .unwrap();
        assert_eq!(j.coverage_gaps(10_000).unwrap(), vec![(900, 60_900)]);
        assert!(j.coverage_gaps(100_000).unwrap().is_empty());
    }

    #[test]
    fn daily_ledger_survives_reopen() {
        let dir = tempdir();
        let path = dir.join("j.sqlite");
        {
            let j = Journal::open(&path).unwrap();
            j.add_realized(Origin::Real, 20_716, -76_500_000, 1).unwrap();
        }
        let j = Journal::open(&path).unwrap();
        assert_eq!(
            j.realized_for_day(Origin::Real, 20_716).unwrap(),
            -76_500_000,
            "a restart must not forget the morning's losses"
        );
    }

    #[test]
    fn migration_is_idempotent_across_reopens() {
        let dir = tempdir();
        let path = dir.join("j.sqlite");
        for _ in 0..3 {
            let j = Journal::open(&path).unwrap();
            assert_eq!(j.schema_version().unwrap(), SCHEMA_VERSION);
        }
    }

    /// Raw content must survive byte-for-byte. A decoder bug must never be
    /// able to destroy the tape, because the decode is the part most likely to
    /// be wrong — two models in this repo turned out to be fabricated.
    #[test]
    fn tape_stores_content_verbatim() {
        let j = Journal::open_in_memory().unwrap();
        let raw = r#"{"room":"t:851G7","content":[["4rFiM",1,1789953445423,0,1.016e-6]]}"#;
        j.append_tape_frames(&[TapeFrame {
            room: "t:851G7".into(),
            room_kind: "trade".into(),
            pair_address: Some("851G7".into()),
            recv_ms: 1789953445370,
            event_ms: Some(1789953445423),
            content: raw.into(),
        }])
        .unwrap();

        let got: String = j
            .conn
            .query_row("SELECT content FROM tape_frames", [], |r| r.get(0))
            .unwrap();
        assert_eq!(got, raw, "content must round-trip byte-for-byte");
    }

    /// Both clocks are stored and they are not interchangeable. Here the
    /// server timestamp is LATER than local receipt, reproducing the −53 ms
    /// median skew observed live. Any code subtracting one from the other
    /// would compute a negative latency.
    #[test]
    fn tape_keeps_both_clocks_including_negative_skew() {
        let j = Journal::open_in_memory().unwrap();
        j.append_tape_frames(&[TapeFrame {
            room: "t:X".into(),
            room_kind: "trade".into(),
            pair_address: Some("X".into()),
            recv_ms: 1_000_000,
            event_ms: Some(1_000_053), // server clock ahead of ours
            content: "{}".into(),
        }])
        .unwrap();

        let (recv, event): (i64, i64) = j
            .conn
            .query_row("SELECT recv_ms, event_ms FROM tape_frames", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert!(event > recv, "server clock leads local; both must be preserved as-is");
    }

    #[test]
    fn tape_batch_insert_counts_and_groups_by_kind() {
        let j = Journal::open_in_memory().unwrap();
        assert_eq!(j.append_tape_frames(&[]).unwrap(), 0, "empty batch is a no-op");

        let mk = |kind: &str, pair: Option<&str>| TapeFrame {
            room: format!("{kind}:x"),
            room_kind: kind.into(),
            pair_address: pair.map(String::from),
            recv_ms: 1,
            event_ms: None,
            content: "{}".into(),
        };
        let batch: Vec<_> = (0..7)
            .map(|i| if i < 5 { mk("trade", Some("P")) } else { mk("new_pairs", None) })
            .collect();
        assert_eq!(j.append_tape_frames(&batch).unwrap(), 7);
        assert_eq!(j.tape_frame_count().unwrap(), 7);

        let counts = j.tape_counts_by_kind().unwrap();
        assert_eq!(counts, vec![("trade".into(), 5), ("new_pairs".into(), 2)]);
    }

    #[test]
    fn trade_frames_read_back_in_arrival_order_and_skip_other_rooms() {
        let j = Journal::open_in_memory().unwrap();
        let f = |room: &str, kind: &str, recv: i64| TapeFrame {
            room: room.into(),
            room_kind: kind.into(),
            pair_address: None,
            recv_ms: recv,
            event_ms: None,
            content: format!("{{\"at\":{recv}}}"),
        };
        j.append_tape_frames(&[
            f("t:P", "trade", 300),
            f("sol-price", "scalar", 150),
            f("t:P", "trade", 100),
            f("t:Q", "trade", 200),
        ])
        .unwrap();

        let all = j.read_trade_frames(None, None).unwrap();
        let recvs: Vec<i64> = all.iter().map(|(_, r, _)| *r).collect();
        assert_eq!(recvs, vec![100, 200, 300], "arrival order, scalar room excluded");

        let windowed = j.read_trade_frames(Some(150), Some(250)).unwrap();
        assert_eq!(windowed.len(), 1);
        assert_eq!(windowed[0].0, "t:Q");

        assert_eq!(j.tape_span().unwrap(), Some((100, 300)));
    }

    #[test]
    fn empty_tape_has_no_span() {
        let j = Journal::open_in_memory().unwrap();
        assert_eq!(j.tape_span().unwrap(), None);
        assert!(j.read_trade_frames(None, None).unwrap().is_empty());
    }

    fn tempdir() -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("axiom-journal-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}
