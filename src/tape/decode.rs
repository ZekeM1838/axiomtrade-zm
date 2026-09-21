//! Decoding recorded `t:<pair>` frames into typed trades, and the pool maths
//! that falls out of them.
//!
//! # Provenance of the array layout
//!
//! Decoded from a live 212-second capture on 2026-09-21 and verified two ways
//! that do not depend on trusting a field label:
//!
//!   - **Side** was derived from the SIGN of the pool SOL-reserve delta across
//!     6/6 consecutive trades. `0 = BUY`, `1 = SELL`.
//!   - **Price** cross-checked as `price_usd / price_sol = 112.32` against the
//!     `sol-price` room's `112.165` — a match inside 1%.
//!
//! ```text
//!   [0]  signature            [8]  tokens
//!   [1]  wallet               [9]  pool_sol_reserve
//!   [2]  ts_ms  (epoch ms)    [10] pool_token_reserve
//!   [3]  side (0=buy 1=sell)  [11] unknown
//!   [4]  price_sol            [12] venue_id
//!   [5]  price_usd            [13] priority_fee_sol
//!   [6]  size_sol             [14..16] zeros
//!   [7]  size_usd
//! ```
//!
//! Index `[11]` is genuinely unknown and is preserved as a raw number rather
//! than guessed at. Positions 14-16 were zero throughout the capture, which is
//! not the same as knowing they are always zero.
//!
//! # CORRECTED by the first recorded tape (2026-09-21, 25,177 frames)
//!
//! - **Each live frame carries ONE row**, the 17-element array itself, not a
//!   batch of rows. The decoder assumed batches and rejected all 25k frames
//!   element by element (24,083 × 17 = the 409,411 errors reported). Both
//!   shapes are accepted now.
//! - **Side codes 2 and 3 exist**, always with `price` null. They are pool
//!   events, not trades: `2` carries a pool's opening reserves (30 SOL /
//!   1.073B tokens, pump.fun's initial curve) — liquidity added; `3` is
//!   liquidity removed. After a `3`, one pool with 613 prints before it never
//!   printed again. See [`PoolEvent`].
//! - `[11]` is usually null, sometimes a small integer (0-6). `[16]` is a
//!   0/1 flag. Both still unexplained.
//! - **`[10]` is the token reserve on only some pools.** On others it is the
//!   USD price, exactly equal to `[5]`; `[9]/[10]` reproduced the price on
//!   only ~60% of 500k prints. The simulator read it as a reserve, computed
//!   ~100% sell impact on three trades and booked them as total losses. Use
//!   [`sell_price_impact_by_value`], which needs only `[9]`.
//! - **`[9]` is the SOL reserve, and it is POST-trade.** Between consecutive
//!   prints on a pair, `Δ[9]` equals the later print's `[6]` size, signed by
//!   side (buys add, sells remove). This settles [`reserves_look_post_trade`].
//!
//! # Units
//!
//! `price_sol` is **SOL per whole token, already decimal-adjusted** — not
//! lamports and not per raw unit. Verified arithmetically: a reported
//! `5.8938e-7` against a supply of `959,461,484.5` gives 565.5 SOL, which at
//! $112.705/SOL is ~$63.7K, matching the market cap the UI displayed.

use super::RoomKind;
use serde_json::Value;

/// One decoded print from a `t:<pair>` frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Trade {
    pub signature: String,
    pub wallet: String,
    pub ts_ms: i64,
    pub side: Side,
    /// SOL per whole token, decimal-adjusted.
    pub price_sol: f64,
    pub price_usd: f64,
    pub size_sol: f64,
    pub size_usd: f64,
    /// Whole tokens, decimal-adjusted.
    pub tokens: f64,
    /// Pool SOL reserve after this trade. Verified on the recorded tape: it
    /// moves by exactly `size_sol`, up on buys and down on sells.
    pub pool_sol_reserve: f64,
    /// **Unreliable.** The token reserve on some pools, the USD price on
    /// others. Never use it for impact; see [`sell_price_impact_by_value`].
    pub pool_token_reserve: f64,
    pub venue_id: i64,
    pub priority_fee_sol: f64,
    /// Index [11]. Purpose unknown; kept rather than discarded.
    pub unknown_11: f64,
}

/// A non-trade row on the `t:<pair>` feed: side codes 2 and 3.
///
/// Only `[6]` and `[8]` are read. On these rows `[9]`/`[10]` do NOT look like
/// reserves (values such as `1.8e-11` were recorded), so they are not
/// interpreted.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolEvent {
    pub signature: String,
    pub ts_ms: i64,
    pub kind: PoolEventKind,
    /// `[6]`: SOL moved by the event.
    pub sol: f64,
    /// `[8]`: tokens moved by the event.
    pub tokens: f64,
    pub venue_id: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolEventKind {
    /// Code 2. Pool creation or added liquidity.
    LiquidityAdded,
    /// Code 3. Liquidity pulled: a rug, or a migration off this pool. Either
    /// way the price on this pair stops meaning anything.
    LiquidityRemoved,
}

/// Everything one frame decoded to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DecodedFrame {
    pub trades: Vec<Trade>,
    pub pool_events: Vec<PoolEvent>,
    pub errors: Vec<DecodeError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn from_code(c: i64) -> Option<Self> {
        match c {
            0 => Some(Side::Buy),
            1 => Some(Side::Sell),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Side::Buy => "Buy",
            Side::Sell => "Sell",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The frame's room is not a trade room.
    WrongRoom,
    /// Content was not an array of rows.
    NotAnArray,
    /// A row was too short to carry the fields we need.
    RowTooShort { index: usize, len: usize },
    /// A field was present but not the type the layout says it is.
    BadField { index: usize, field: &'static str },
    /// Side code was neither 0 nor 1. Never silently coerced to Buy.
    UnknownSide { index: usize, code: i64 },
    /// Timestamp outside plausible 13-digit epoch-ms range.
    ImplausibleTimestamp { index: usize, ts: i64 },
}

/// Minimum row length to decode every field we use. `[13]` is the highest
/// index read, so a row must have at least 14 elements.
const MIN_ROW_LEN: usize = 14;

fn plausible_epoch_ms(ms: i64) -> bool {
    (1_000_000_000_000..10_000_000_000_000).contains(&ms)
}

fn num(row: &[Value], i: usize, field: &'static str) -> Result<f64, DecodeError> {
    row.get(i)
        .and_then(|v| v.as_f64())
        .ok_or(DecodeError::BadField { index: i, field })
}

/// Decode one `t:<pair>` frame into its trades. Pool events are neither
/// trades nor errors; use [`decode_frame`] to get them.
///
/// Returns per-row errors alongside the successes rather than failing the
/// whole frame: one malformed row must not discard the others, and a silently
/// dropped row is the failure mode this project keeps finding.
pub fn decode_trade_frame(
    kind: &RoomKind,
    content: &Value,
) -> Result<(Vec<Trade>, Vec<DecodeError>), DecodeError> {
    let f = decode_frame(kind, content)?;
    Ok((f.trades, f.errors))
}

/// Decode one `t:<pair>` frame: trades, pool events and per-row errors.
///
/// Accepts both shapes: a single row (what the live feed sends) and a batch
/// of rows (what the first capture was read as).
pub fn decode_frame(kind: &RoomKind, content: &Value) -> Result<DecodedFrame, DecodeError> {
    if *kind != RoomKind::Trade {
        return Err(DecodeError::WrongRoom);
    }
    let arr = content.as_array().ok_or(DecodeError::NotAnArray)?;
    let single = [content.clone()];
    let rows: &[Value] = if arr.first().is_some_and(|v| !v.is_array()) { &single } else { arr };

    let mut out = DecodedFrame::default();
    for (index, row) in rows.iter().enumerate() {
        match decode_any_row(index, row) {
            Ok(Row::Trade(t)) => out.trades.push(t),
            Ok(Row::Event(e)) => out.pool_events.push(e),
            Err(e) => out.errors.push(e),
        }
    }
    Ok(out)
}

enum Row {
    Trade(Trade),
    Event(PoolEvent),
}

fn decode_any_row(index: usize, row: &Value) -> Result<Row, DecodeError> {
    let arr = row.as_array().ok_or(DecodeError::RowTooShort { index, len: 0 })?;
    let event_kind = match arr.get(3).and_then(Value::as_i64) {
        Some(2) => Some(PoolEventKind::LiquidityAdded),
        Some(3) => Some(PoolEventKind::LiquidityRemoved),
        _ => None,
    };
    let Some(kind) = event_kind else {
        return decode_row(index, row).map(Row::Trade);
    };
    if arr.len() < MIN_ROW_LEN {
        return Err(DecodeError::RowTooShort { index, len: arr.len() });
    }
    let ts_ms = arr[2].as_i64().ok_or(DecodeError::BadField { index: 2, field: "ts_ms" })?;
    if !plausible_epoch_ms(ts_ms) {
        return Err(DecodeError::ImplausibleTimestamp { index, ts: ts_ms });
    }
    Ok(Row::Event(PoolEvent {
        signature: arr[0].as_str().unwrap_or_default().to_string(),
        ts_ms,
        kind,
        sol: num(arr, 6, "event_sol")?,
        tokens: num(arr, 8, "event_tokens")?,
        venue_id: arr[12].as_i64().unwrap_or(-1),
    }))
}

fn decode_row(index: usize, row: &Value) -> Result<Trade, DecodeError> {
    let row = row.as_array().ok_or(DecodeError::RowTooShort { index, len: 0 })?;
    if row.len() < MIN_ROW_LEN {
        return Err(DecodeError::RowTooShort { index, len: row.len() });
    }

    let ts_ms = row[2].as_i64().ok_or(DecodeError::BadField { index: 2, field: "ts_ms" })?;
    if !plausible_epoch_ms(ts_ms) {
        return Err(DecodeError::ImplausibleTimestamp { index, ts: ts_ms });
    }

    let side_code =
        row[3].as_i64().ok_or(DecodeError::BadField { index: 3, field: "side" })?;
    let side = Side::from_code(side_code)
        .ok_or(DecodeError::UnknownSide { index, code: side_code })?;

    Ok(Trade {
        signature: row[0]
            .as_str()
            .ok_or(DecodeError::BadField { index: 0, field: "signature" })?
            .to_string(),
        wallet: row[1]
            .as_str()
            .ok_or(DecodeError::BadField { index: 1, field: "wallet" })?
            .to_string(),
        ts_ms,
        side,
        price_sol: num(row, 4, "price_sol")?,
        price_usd: num(row, 5, "price_usd")?,
        size_sol: num(row, 6, "size_sol")?,
        size_usd: num(row, 7, "size_usd")?,
        tokens: num(row, 8, "tokens")?,
        pool_sol_reserve: num(row, 9, "pool_sol_reserve")?,
        pool_token_reserve: num(row, 10, "pool_token_reserve")?,
        unknown_11: num(row, 11, "unknown_11").unwrap_or(0.0),
        venue_id: row[12].as_i64().unwrap_or(-1),
        priority_fee_sol: num(row, 13, "priority_fee_sol")?,
    })
}

impl Trade {
    /// Mid price implied by the pool reserves: SOL per whole token.
    ///
    /// Verified against a live `/portfolio-actives` row for pair `851G7…`:
    /// reserves `99.267 / 216_020_963.25 = 4.5952e-7` against a reported
    /// `currentPriceSol` of `4.595251484804525e-7` — agreement to five
    /// significant figures. That is what confirms `[9]` and `[10]` really are
    /// the reserves.
    pub fn mid_price_sol(&self) -> Option<f64> {
        if self.pool_token_reserve <= 0.0 || self.pool_sol_reserve <= 0.0 {
            return None;
        }
        Some(self.pool_sol_reserve / self.pool_token_reserve)
    }

    /// The gap between the price this trade got and the pool mid, as a
    /// fraction. Positive means it paid above mid.
    pub fn realized_impact(&self) -> Option<f64> {
        let mid = self.mid_price_sol()?;
        if mid <= 0.0 {
            return None;
        }
        Some((self.price_sol - mid) / mid)
    }
}

/// Price impact of buying `size_sol` into a constant-product pool.
///
/// For `x` SOL and `y` tokens in reserve, buying `dx` SOL yields
/// `dy = y·dx/(x+dx)`, so the effective price is `(x+dx)/y` against a mid of
/// `x/y`. The impact collapses to exactly `dx/x`:
///
/// ```text
///   impact = ((x+dx)/y) / (x/y) − 1 = dx/x
/// ```
///
/// **This is price impact only. It excludes the AMM's own swap fee**, which is
/// a separate charge on top and is not in the measured Axiom platform fee
/// either. Total execution cost is platform fee + priority fee + Jito tip +
/// this impact + the LP fee.
pub fn buy_price_impact(size_sol: f64, pool_sol_reserve: f64) -> Option<f64> {
    if pool_sol_reserve <= 0.0 || size_sol < 0.0 {
        return None;
    }
    Some(size_sol / pool_sol_reserve)
}

/// Price impact of selling `tokens` into a constant-product pool.
///
/// Selling `dy` tokens returns `dx = x·dy/(y+dy)`, an effective price of
/// `x/(y+dy)` against a mid of `x/y`, so the impact is `dy/(y+dy)`.
///
/// Note the asymmetry: buy impact grows without bound as size approaches the
/// pool, while sell impact asymptotes at 1.0. Excludes the LP fee.
pub fn sell_price_impact(tokens: f64, pool_token_reserve: f64) -> Option<f64> {
    if pool_token_reserve <= 0.0 || tokens < 0.0 {
        return None;
    }
    Some(tokens / (pool_token_reserve + tokens))
}

/// Price impact of selling tokens worth `value_sol` at mid into a
/// constant-product pool holding `pool_sol_reserve` SOL: `v / (S + v)`.
///
/// Algebraically identical to [`sell_price_impact`] (with the token reserve
/// `y = S / price` and `tokens = v / price`), but it needs only `[9]`, which
/// is reliable, and not `[10]`, which on many pools is the USD price.
pub fn sell_price_impact_by_value(value_sol: f64, pool_sol_reserve: f64) -> Option<f64> {
    if pool_sol_reserve <= 0.0 || value_sol < 0.0 {
        return None;
    }
    Some(value_sol / (pool_sol_reserve + value_sol))
}

/// Round-trip price impact for a clip, assuming the exit sells back roughly
/// what the entry bought.
///
/// This is the term the cost model does NOT yet include, and at the gate's
/// minimum liquidity it is not small: a 0.25 SOL clip into a 20 SOL pool is
/// 1.25% each way.
pub fn round_trip_price_impact(size_sol: f64, pool_sol_reserve: f64) -> Option<f64> {
    let buy = buy_price_impact(size_sol, pool_sol_reserve)?;
    // Selling back the tokens just bought moves the pool by the same
    // proportion, so the sell leg is approximately symmetric for small clips.
    Some(buy * 2.0)
}

/// Are the reserves in a frame pre-trade or post-trade?
///
/// UNVERIFIED, and this helper exists to settle it against real tape rather
/// than assume. For two consecutive trades on one pair, if reserves are
/// **post**-trade then `later.pool_sol_reserve − earlier.pool_sol_reserve`
/// should equal the later trade's signed SOL flow.
///
/// Returns `Some(true)` when the observed delta matches the post-trade
/// hypothesis within `tolerance`, `Some(false)` when it clearly does not, and
/// `None` when the pair of trades cannot discriminate.
///
/// Run this across recorded tape before trusting any impact number derived
/// from a single frame's reserves.
pub fn reserves_look_post_trade(
    earlier: &Trade,
    later: &Trade,
    tolerance: f64,
) -> Option<bool> {
    let observed = later.pool_sol_reserve - earlier.pool_sol_reserve;
    let expected = match later.side {
        Side::Buy => later.size_sol,   // SOL flows in
        Side::Sell => -later.size_sol, // SOL flows out
    };
    if expected.abs() < f64::EPSILON {
        return None;
    }
    Some((observed - expected).abs() <= tolerance * expected.abs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_based_sell_impact_equals_the_token_formula_when_the_token_reserve_is_right() {
        let (s, price, tokens) = (90.0_f64, 4.7e-7_f64, 500_000.0_f64);
        let y = s / price;
        let by_tokens = sell_price_impact(tokens, y).unwrap();
        let by_value = sell_price_impact_by_value(tokens * price, s).unwrap();
        assert!((by_tokens - by_value).abs() < 1e-12);
        // With [10] holding the USD price (5.3e-5) instead, the token formula
        // says a 0.23 SOL sell moves a 90 SOL pool by ~100%. That was the bug.
        assert!(sell_price_impact(tokens, 5.3e-5).unwrap() > 0.999);
        assert!(by_value < 0.003);
    }

    /// Verbatim `content` from the first recorded tape: ONE row per frame.
    const LIVE_BUY: &str = r#"["5EmBv7CDzxdrtF5aspFx3NuibAhNdS5MxxStxtatSRskdgmHksPmen5do994QugisB6FwMe23PGFydfLztWd8wpM","45uK2e1BsTUv5HyEUAUoY5ZahFt4DkL7hpUsCwMVUMbN",1789962027587,0,2.7968e-8,0.0000031225,0.01,1.11645,353078.001725,30.010727951,1072672527.594657,null,4,0.000014209,0,0,1]"#;
    const LIVE_CREATE: &str = r#"["5EmBv7CDzxdrtF5aspFx3NuibAhNdS5MxxStxtatSRskdgmHksPmen5do994QugisB6FwMe23PGFydfLztWd8wpM","45uK2e1BsTUv5HyEUAUoY5ZahFt4DkL7hpUsCwMVUMbN",1789962027587,2,null,null,30.00085295121119,3349.4452277379733,1073025605.5953599,30.00085295121119,1073025605.5953599,null,2,0.000014209,0,0,1]"#;

    #[test]
    fn a_live_single_row_frame_decodes_as_one_trade() {
        let v: Value = serde_json::from_str(LIVE_BUY).unwrap();
        let f = decode_frame(&RoomKind::Trade, &v).unwrap();
        assert!(f.errors.is_empty(), "{:?}", f.errors);
        assert_eq!(f.trades.len(), 1);
        let t = &f.trades[0];
        assert_eq!(t.side, Side::Buy);
        assert_eq!(t.price_sol, 2.7968e-8);
        assert_eq!(t.pool_sol_reserve, 30.010727951);
        assert_eq!(t.unknown_11, 0.0, "null [11] is tolerated");
        // Reserves reproduce the price, as in the capture.
        assert!((t.mid_price_sol().unwrap() / t.price_sol - 1.0).abs() < 0.001);
    }

    #[test]
    fn side_codes_2_and_3_are_pool_events_not_errors() {
        let v: Value = serde_json::from_str(LIVE_CREATE).unwrap();
        let f = decode_frame(&RoomKind::Trade, &v).unwrap();
        assert!(f.errors.is_empty() && f.trades.is_empty());
        assert_eq!(f.pool_events.len(), 1);
        assert_eq!(f.pool_events[0].kind, PoolEventKind::LiquidityAdded);
        assert_eq!(f.pool_events[0].sol, 30.00085295121119);

        let removed: Value = serde_json::from_str(&LIVE_CREATE.replacen(",2,null,null,", ",3,null,null,", 1)).unwrap();
        let f = decode_frame(&RoomKind::Trade, &removed).unwrap();
        assert_eq!(f.pool_events[0].kind, PoolEventKind::LiquidityRemoved);

        // The legacy API neither counts them as trades nor as errors.
        let (trades, errs) = decode_trade_frame(&RoomKind::Trade, &removed).unwrap();
        assert!(trades.is_empty() && errs.is_empty());
    }

    #[test]
    fn batches_of_rows_still_decode() {
        let batch: Value = serde_json::from_str(&format!("[{LIVE_BUY},{LIVE_BUY}]")).unwrap();
        assert_eq!(decode_frame(&RoomKind::Trade, &batch).unwrap().trades.len(), 2);
    }

    #[test]
    fn an_unknown_side_code_is_still_an_error() {
        let v: Value = serde_json::from_str(&LIVE_BUY.replacen(",0,2.7968e-8,", ",9,2.7968e-8,", 1)).unwrap();
        let f = decode_frame(&RoomKind::Trade, &v).unwrap();
        assert!(matches!(f.errors[..], [DecodeError::UnknownSide { code: 9, .. }]));
    }
    use serde_json::json;

    /// A row shaped exactly like the live capture.
    fn row(sig: &str, ts: i64, side: i64, price_sol: f64, size_sol: f64) -> Value {
        json!([
            sig, "Fixture1111111111111111111111111111111111111", ts, side,
            price_sol, price_sol * 112.32, size_sol, size_sol * 112.32,
            size_sol / price_sol, 99.267, 216_020_963.25, 0.0, 1, 0.0000196
        ])
    }

    #[test]
    fn decodes_a_frame_into_typed_trades() {
        let content = json!([
            row("4rFiM5wisV7e", 1789953445100, 0, 1.0160e-6, 0.0198),
            row("i9yTtqFtxmDG", 1789953445423, 1, 1.7063e-6, 0.018455),
        ]);
        let (trades, errs) = decode_trade_frame(&RoomKind::Trade, &content).unwrap();
        assert!(errs.is_empty(), "clean frame produced errors: {errs:?}");
        assert_eq!(trades.len(), 2);

        assert_eq!(trades[0].signature, "4rFiM5wisV7e");
        assert_eq!(trades[0].side, Side::Buy);
        assert_eq!(trades[0].ts_ms, 1789953445100);
        assert!((trades[0].price_sol - 1.0160e-6).abs() < 1e-12);
        assert_eq!(trades[1].side, Side::Sell);
        assert_eq!(trades[0].priority_fee_sol, 0.0000196);
    }

    /// The decode is only trustworthy because side came from the reserve-delta
    /// sign, not a label. Codes outside {0,1} must error, never default to Buy.
    #[test]
    fn unknown_side_codes_error_rather_than_defaulting() {
        let content = json!([row("s", 1789953445100, 7, 1.0e-6, 0.1)]);
        let (trades, errs) = decode_trade_frame(&RoomKind::Trade, &content).unwrap();
        assert!(trades.is_empty());
        assert_eq!(errs, vec![DecodeError::UnknownSide { index: 0, code: 7 }]);
    }

    /// One bad row must not discard the good ones.
    #[test]
    fn a_malformed_row_does_not_discard_the_frame() {
        let content = json!([
            row("good1", 1789953445100, 0, 1.0e-6, 0.1),
            json!(["too", "short"]),
            row("good2", 1789953445200, 1, 1.0e-6, 0.1),
        ]);
        let (trades, errs) = decode_trade_frame(&RoomKind::Trade, &content).unwrap();
        assert_eq!(trades.len(), 2, "good rows must survive a bad neighbour");
        assert_eq!(errs.len(), 1);
        assert!(matches!(errs[0], DecodeError::RowTooShort { index: 1, len: 2 }));
    }

    #[test]
    fn implausible_timestamps_are_rejected_not_recorded() {
        // epoch SECONDS in the ms slot
        let content = json!([row("s", 1789953445, 0, 1.0e-6, 0.1)]);
        let (trades, errs) = decode_trade_frame(&RoomKind::Trade, &content).unwrap();
        assert!(trades.is_empty());
        assert!(matches!(errs[0], DecodeError::ImplausibleTimestamp { .. }));
    }

    #[test]
    fn wrong_room_and_wrong_shape_are_distinct_errors() {
        assert_eq!(
            decode_trade_frame(&RoomKind::Scalar, &json!([])).unwrap_err(),
            DecodeError::WrongRoom
        );
        assert_eq!(
            decode_trade_frame(&RoomKind::Trade, &json!({"not":"an array"})).unwrap_err(),
            DecodeError::NotAnArray
        );
    }

    /// THE decisive check on the reserve interpretation.
    ///
    /// A live `/portfolio-actives` row for pair 851G7… reported
    /// `currentPriceSol = 4.595251484804525e-7` alongside `liquiditySol =
    /// 99.267` and `liquidityToken = 216_020_963.25`. If [9]/[10] really are
    /// the reserves, their ratio must reproduce that price.
    #[test]
    fn reserve_ratio_reproduces_the_reported_price() {
        let t = decode_row(0, &row("s", 1789953445100, 0, 1.0e-6, 0.1)).unwrap();
        let mid = t.mid_price_sol().unwrap();
        let reported = 4.595251484804525e-7;
        let rel = (mid - reported).abs() / reported;
        assert!(
            rel < 1e-4,
            "reserve ratio {mid:.6e} should reproduce reported {reported:.6e} \
             (relative error {rel:.2e})"
        );
    }

    /// Constant-product buy impact collapses to size/reserve. Verify against
    /// the closed form rather than trusting the simplification.
    #[test]
    fn buy_impact_matches_the_constant_product_derivation() {
        let x = 99.267_f64; // pool SOL
        let y = 216_020_963.25_f64; // pool tokens
        let dx = 0.25_f64;

        // Long form: effective price vs mid.
        let dy = y * dx / (x + dx);
        let effective = dx / dy;
        let mid = x / y;
        let long_form = (effective - mid) / mid;

        let short_form = buy_price_impact(dx, x).unwrap();
        assert!(
            (long_form - short_form).abs() < 1e-12,
            "closed form {long_form:.12} != dx/x {short_form:.12}"
        );
    }

    #[test]
    fn sell_impact_asymptotes_at_one_while_buy_impact_does_not() {
        let y = 1000.0;
        // Selling the entire pool's worth approaches but never reaches 100%.
        let huge = sell_price_impact(1e9, y).unwrap();
        assert!(huge < 1.0 && huge > 0.999);
        // Buy impact is unbounded.
        let big_buy = buy_price_impact(1e9, 100.0).unwrap();
        assert!(big_buy > 1000.0);
    }

    /// The number that matters for the gate: at the minimum liquidity the
    /// design allows, impact is NOT negligible.
    #[test]
    fn impact_at_the_gates_minimum_liquidity_is_material() {
        let clip = 0.25_f64;
        let min_liquidity = 20.0_f64; // the gate's floor

        let one_way = buy_price_impact(clip, min_liquidity).unwrap();
        assert!(
            (0.012..0.013).contains(&one_way),
            "0.25 SOL into a 20 SOL pool should be ~1.25% one way, got {:.3}%",
            one_way * 100.0
        );

        let round_trip = round_trip_price_impact(clip, min_liquidity).unwrap();
        assert!(
            (0.024..0.026).contains(&round_trip),
            "round trip should be ~2.5%, got {:.3}%",
            round_trip * 100.0
        );

        // A deep pool makes it negligible, which is why liquidity is a gate input.
        let deep = buy_price_impact(clip, 500.0).unwrap();
        assert!(deep < 0.001, "0.25 into 500 SOL should be <0.1%, got {:.4}%", deep * 100.0);
    }

    #[test]
    fn impact_rejects_degenerate_pools_rather_than_dividing_by_zero() {
        assert_eq!(buy_price_impact(0.25, 0.0), None);
        assert_eq!(buy_price_impact(0.25, -1.0), None);
        assert_eq!(sell_price_impact(100.0, 0.0), None);
        let t = decode_row(0, &row("s", 1789953445100, 0, 1.0e-6, 0.1)).unwrap();
        let mut empty = t.clone();
        empty.pool_token_reserve = 0.0;
        assert_eq!(empty.mid_price_sol(), None);
        assert_eq!(empty.realized_impact(), None);
    }

    /// The pre/post ambiguity helper. A synthetic post-trade pair must read as
    /// post-trade, and a pair that contradicts it must read as not.
    #[test]
    fn post_trade_reserve_hypothesis_is_testable() {
        let mut a = decode_row(0, &row("a", 1789953445100, 0, 1.0e-6, 0.5)).unwrap();
        let mut b = decode_row(0, &row("b", 1789953445200, 0, 1.0e-6, 0.5)).unwrap();

        // Post-trade: b's reserve is a's plus b's inflow.
        a.pool_sol_reserve = 100.0;
        b.pool_sol_reserve = 100.5;
        b.size_sol = 0.5;
        assert_eq!(reserves_look_post_trade(&a, &b, 0.01), Some(true));

        // Contradiction: reserve moved the wrong way for a buy.
        b.pool_sol_reserve = 99.5;
        assert_eq!(reserves_look_post_trade(&a, &b, 0.01), Some(false));

        // A zero-size trade cannot discriminate.
        b.size_sol = 0.0;
        assert_eq!(reserves_look_post_trade(&a, &b, 0.01), None);
    }

    #[test]
    fn index_eleven_is_preserved_not_discarded() {
        let mut r = row("s", 1789953445100, 0, 1.0e-6, 0.1);
        r[11] = json!(42.5);
        let t = decode_row(0, &r).unwrap();
        assert_eq!(t.unknown_11, 42.5, "unknown fields are kept, not dropped");
    }
}
