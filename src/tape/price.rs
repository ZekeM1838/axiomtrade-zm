//! Mark confirmation: the pool's spot price, from Axiom's REST, for the pairs
//! the recorder is following.
//!
//! The exit rails call a quiet pair stale after `mark_max_age_ms` and sell,
//! because a silent socket room and a silent market look identical from the
//! tape alone (TODOS #9). This is the independent source that tells them
//! apart. The recorder polls it and writes each answer as a `price:<pair>`
//! frame, so the simulator can replay what a confirmed mark would have done
//! instead of assuming it.
//!
//! # What the endpoint returns, measured 2026-09-21
//!
//! `POST /pair-info-essential-batched` with `{"pairAddresses": [...]}` (the
//! web app batches 50) answers with an object keyed by pair address, each
//! carrying `currentPriceSol`, `supply`, `tokenDecimals` and the ticker.
//!
//! `currentPriceSol` is the pool's spot price **from reserves**: it equals a
//! `t:<pair>` print's `[9]/[10]` exactly, at full precision, while the print's
//! own `[4]` is rounded to 5 significant figures. Compare on the reserve
//! ratio, or allow the rounding — comparing against `[4]` exactly makes
//! almost every answer look like a mismatch.
//!
//! Over 240 polls 3 s apart (11,568 answers, 141 pairs, 0 errors, median 86 ms
//! round trip, no rate limiting) it equalled the newest recorded print for
//! Pump V1 94% of the time and LaunchLab 90% — between them nearly every gate
//! entry — against Pump AMM 78%, Raydium CPMM 54%, Meteora AMM V2 21% and
//! Virtual Curve 0% (half of those return no price at all).
//!
//! # It is not always fresher than the socket
//!
//! When it lags a print the median lag is 3.1 s, but p90 is 122 s and a few
//! pairs lag permanently. So a confirmation is only ever *agreement*: if the
//! returned price matches the mark we already hold, the mark is refreshed; on
//! any disagreement, missing price or error nothing is confirmed and
//! `StaleMark` behaves exactly as it does today. This can remove false exits;
//! it can never invent a price.
//!
//! # Why this goes through the bot's Chrome window
//!
//! Axiom answers this route **only to a real browser session**. Measured
//! 2026-09-21 with the same cookie jar and the byte-for-byte header set
//! Chrome sends (captured over CDP): `reqwest`, `curl` and `bun` each got
//! HTTP 404, while the page itself got 200. It is not auth and not the path —
//! the same three clients with the same cookies get 200 from the
//! auth-gated `/user-data`. So the poll runs as the page, over the debugging
//! port the recorder already depends on for its session (TODOS #10).
//!
//! Read-only. It places no order, and **it never refreshes the session**: a
//! 401 is reported, not retried, because the refresh token is single-use and
//! spending it here would sign the bot's Chrome window out.

use crate::browser::chrome;
use serde_json::{json, Value};

/// The endpoint, as the web app calls it.
pub const ENDPOINT: &str = "https://api.axiom.trade/pair-info-essential-batched";

/// Pairs per request. The web app's own batch size.
pub const MAX_BATCH: usize = 50;

/// Prices that agree within this are the same price: `[4]` is rounded to 5
/// significant figures, so an exact comparison against a print fails.
pub const AGREEMENT_TOLERANCE: f64 = 1e-4;

/// One pair's answer.
#[derive(Debug, Clone, PartialEq)]
pub struct PairPrice {
    pub pair_address: String,
    pub price_sol: f64,
}

#[derive(Debug)]
pub enum PriceError {
    /// The bot's Chrome window could not be driven, or has no axiom.trade tab.
    Browser(String),
    /// The session was refused. Never retried here (single-use refresh token).
    Unauthorized,
    Status(u64),
}

impl std::fmt::Display for PriceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PriceError::Browser(e) => write!(f, "{e}"),
            PriceError::Unauthorized => write!(f, "session refused (401): sign in again in the bot's Chrome window"),
            PriceError::Status(s) => write!(f, "HTTP {s}"),
        }
    }
}

impl std::error::Error for PriceError {}

/// Ask for one batch of pairs, as the page. `page_ws` is an axiom.trade tab's
/// DevTools URL ([`chrome::axiom_page_ws`]). Pairs with no usable price are
/// left out of the result rather than reported as zero.
pub async fn fetch_batch(page_ws: &str, pairs: &[String]) -> Result<Vec<PairPrice>, PriceError> {
    let body = json!({ "pairAddresses": pairs }).to_string();
    // One read-only request, run in the page so it carries the page's own
    // session. Its status is returned rather than thrown, so a refusal is a
    // value here and never an uncaught rejection in the operator's tab.
    let expression = format!(
        r#"(async () => {{
             try {{
               const r = await fetch({endpoint}, {{ method: "POST", credentials: "include",
                 headers: {{ "Content-Type": "application/json" }}, body: {body} }});
               return r.ok ? {{ ok: await r.json() }} : {{ status: r.status }};
             }} catch (e) {{ return {{ failed: String(e) }}; }}
           }})()"#,
        endpoint = json!(ENDPOINT),
        body = json!(body),
    );
    let reply = chrome::cdp_call(
        page_ws,
        "Runtime.evaluate",
        json!({ "expression": expression, "awaitPromise": true, "returnByValue": true }),
    )
    .await
    .map_err(|e| PriceError::Browser(e.to_string()))?;

    // `cdp_call` hands back the call's result payload, so the evaluated value
    // is at /result/value.
    let value = reply.pointer("/result/value").ok_or_else(|| {
        PriceError::Browser(format!(
            "no value from the tab: {}",
            reply.pointer("/exceptionDetails/text").and_then(Value::as_str).unwrap_or("unknown")
        ))
    })?;
    if let Some(failed) = value.get("failed").and_then(Value::as_str) {
        return Err(PriceError::Browser(failed.to_string()));
    }
    match value.get("status").and_then(Value::as_u64) {
        Some(401) => return Err(PriceError::Unauthorized),
        Some(s) => return Err(PriceError::Status(s)),
        None => {}
    }
    Ok(parse_response(value.get("ok").unwrap_or(&Value::Null)))
}

/// Pair prices out of one response body.
pub fn parse_response(body: &Value) -> Vec<PairPrice> {
    let Some(obj) = body.as_object() else { return Vec::new() };
    obj.iter()
        .filter_map(|(pair, info)| {
            let price = info.get("currentPriceSol")?.as_f64()?;
            (price.is_finite() && price > 0.0)
                .then(|| PairPrice { pair_address: pair.clone(), price_sol: price })
        })
        .collect()
}

/// The frame the recorder stores, in the same envelope shape as a real room.
/// `asked_ms` is when the request was sent: the answer can be no fresher.
pub fn frame_json(p: &PairPrice, asked_ms: i64) -> (String, Value, String) {
    let room = format!("price:{}", p.pair_address);
    let content = json!({ "currentPriceSol": p.price_sol, "askedMs": asked_ms });
    let raw = json!({ "room": room, "content": content }).to_string();
    (room, content, raw)
}

/// The spot price in a stored `price:<pair>` frame's content.
pub fn price_from_content(content: &Value) -> Option<f64> {
    content.get("currentPriceSol")?.as_f64().filter(|p| p.is_finite() && *p > 0.0)
}

/// Does a confirmation agree with the mark we already hold?
pub fn agrees(confirmed: f64, mark: f64) -> bool {
    mark > 0.0 && confirmed > 0.0 && (confirmed / mark - 1.0).abs() < AGREEMENT_TOLERANCE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_measured_response_shape() {
        let body = json!({
            "PAIR1": { "tokenTicker": "NIEVE", "tokenDecimals": 6, "supply": 1e9, "currentPriceSol": 2.1711354828343308e-7 },
            "PAIR2": { "tokenTicker": "EI", "currentPriceSol": null },
            "PAIR3": { "tokenTicker": "X", "currentPriceSol": 0.0 },
            "PAIR4": { "tokenTicker": "Y" }
        });
        let out = parse_response(&body);
        assert_eq!(out, vec![PairPrice { pair_address: "PAIR1".into(), price_sol: 2.1711354828343308e-7 }]);
        assert!(parse_response(&json!([])).is_empty(), "an unexpected shape is no prices, not a panic");
    }

    #[test]
    fn a_frame_round_trips_through_the_stored_envelope() {
        let p = PairPrice { pair_address: "PAIR".into(), price_sol: 4.728074e-6 };
        let (room, _, raw) = frame_json(&p, 1_790_015_567_980);
        assert_eq!(room, "price:PAIR");
        let stored: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(price_from_content(&stored["content"]), Some(4.728074e-6));
        assert_eq!(stored["content"]["askedMs"], 1_790_015_567_980_i64);
        assert_eq!(crate::tape::classify(&room), (crate::tape::RoomKind::PairPrice, Some("PAIR".into())));
    }

    /// The reserve spot is full precision; the print's `[4]` is rounded to 5
    /// significant figures. Both are the same price.
    #[test]
    fn agreement_allows_the_prints_rounding_but_not_a_real_move() {
        assert!(agrees(4.728074e-6, 4.7281e-6), "the same price, one rounded");
        assert!(agrees(8.720061e-7, 8.7201e-7));
        assert!(!agrees(4.728074e-6, 4.7291e-6), "0.02% apart is a different price");
        assert!(!agrees(2.0e-7, 2.2e-7));
        assert!(!agrees(1.0e-6, 0.0), "no mark is never agreement");
    }
}
