//! Who is holding this token, reconstructed from the tape's own prints.
//!
//! The losses that dominate this strategy are not drift: they are one holder
//! selling. On the 2026-09-21 tape, hard stops were 5 of 17 trades and most of
//! the loss, and they landed at a mean **-34.3%** against a stop set at -25%,
//! because the price crossed the stop inside a single print. No stop can
//! protect against a seller large enough to do that; the entry has to refuse
//! the pool instead.
//!
//! Every `t:<pair>` print carries the wallet ([1]), the side and the token
//! amount, and the recorder joins a pair's room at launch. So the tape alone
//! reconstructs what each wallet bought and sold on the curve, with no chain
//! indexing and no archival RPC (the wallet-graph work in TODOS #2 is a
//! different, larger thing).
//!
//! # What this can and cannot say
//!
//! It sees **only supply that traded through the pool while the recorder was
//! watching**. A team allocation minted aside, or buying before the room was
//! joined, is invisible. So the measurement is a **lower bound** on
//! concentration, and that asymmetry decides how it is used: a high reading is
//! evidence and may reject a candidate, a low reading is not a clearance and
//! must never be read as one.
//!
//! # The number that matters
//!
//! Not "what percent does the top wallet hold" but **what their exit would do
//! to the price**. Selling tokens worth `v` SOL into a pool holding `S` moves
//! the price by `v / (S + v)` — the same constant-product arithmetic the fills
//! use. A wallet holding 40% of a thin pool and one holding 40% of a deep pool
//! are not the same risk, and only this form says so.

use super::decode::{Side, Trade};
use std::collections::HashMap;

/// What the tape says about a pair's holders at one instant.
#[derive(Debug, Clone, PartialEq)]
pub struct HolderProfile {
    /// Wallets with a positive net position on the curve.
    pub holders: usize,
    /// Price drop if the largest holder sold its whole position now:
    /// `v / (S + v)`, as a fraction. The headline number.
    pub top_holder_dump: f64,
    /// Same, for the five largest together: a bundle is many wallets, not one.
    pub top5_dump: f64,
    /// Share of the net supply bought in the pair's first
    /// `bundle_window_ms`, by wallets that are still holding. The classic
    /// bundle signature: many wallets filled at launch, in the same slot or
    /// two, holding a large block of supply between them.
    pub launch_bundle_share: f64,
    /// Wallets in that launch cohort still holding.
    pub launch_bundle_wallets: usize,
    /// Net tokens across all holders. The denominator of the share figures,
    /// and 0 when nothing has been bought.
    pub net_supply_tokens: f64,
}

impl HolderProfile {
    /// Nothing observed: no holders, no evidence. Deliberately all-zero, so a
    /// caller that treats it as a pass gets the same answer as "clean" — the
    /// predicate is the place that distinguishes them.
    pub fn empty() -> Self {
        Self {
            holders: 0,
            top_holder_dump: 0.0,
            top5_dump: 0.0,
            launch_bundle_share: 0.0,
            launch_bundle_wallets: 0,
            net_supply_tokens: 0.0,
        }
    }
}

/// How long after a pair's first observed print a buy counts as part of the
/// launch cohort. A Solana slot is ~400 ms; a bundle lands in one or two.
pub const BUNDLE_WINDOW_MS: i64 = 2_000;

/// Reconstruct holdings from the prints that had arrived by `as_of_ms`.
///
/// `trades` is `(recv_ms, trade)` ascending, as [`super::replay::PairTape`]
/// holds it. Knowability is by **arrival**: a print the bot had not received
/// cannot inform a decision.
pub fn profile(trades: &[(i64, Trade)], as_of_ms: i64, bundle_window_ms: i64) -> HolderProfile {
    let known: Vec<&Trade> = trades.iter().filter(|(recv, _)| *recv <= as_of_ms).map(|(_, t)| t).collect();
    let Some(first) = known.first() else { return HolderProfile::empty() };
    let launch_until = first.ts_ms + bundle_window_ms;

    // Net tokens per wallet, and whether the wallet first bought at launch.
    let mut net: HashMap<&str, f64> = HashMap::new();
    let mut launch_cohort: HashMap<&str, bool> = HashMap::new();
    for t in &known {
        if !t.tokens.is_finite() || t.tokens <= 0.0 {
            continue;
        }
        let signed = if t.side == Side::Buy { t.tokens } else { -t.tokens };
        *net.entry(t.wallet.as_str()).or_insert(0.0) += signed;
        if t.side == Side::Buy {
            launch_cohort.entry(t.wallet.as_str()).or_insert(t.ts_ms <= launch_until);
        }
    }

    let mut holdings: Vec<(&str, f64)> = net.into_iter().filter(|(_, v)| *v > 0.0).collect();
    // Descending by size; ties by wallet so the answer never depends on hash order.
    holdings.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let net_supply: f64 = holdings.iter().map(|(_, v)| v).sum();
    let price = known.last().map(|t| t.price_sol).unwrap_or(0.0);
    let pool_sol = known.last().map(|t| t.pool_sol_reserve).unwrap_or(0.0);

    let dump_of = |tokens: f64| -> f64 {
        let value = tokens * price;
        if !(value > 0.0) || !(pool_sol > 0.0) {
            return 0.0;
        }
        // Constant product: selling `value` SOL of tokens into `pool_sol`.
        value / (pool_sol + value)
    };
    let launch_tokens: f64 = holdings
        .iter()
        .filter(|(w, _)| launch_cohort.get(w).copied().unwrap_or(false))
        .map(|(_, v)| v)
        .sum();

    HolderProfile {
        holders: holdings.len(),
        top_holder_dump: dump_of(holdings.first().map_or(0.0, |(_, v)| *v)),
        top5_dump: dump_of(holdings.iter().take(5).map(|(_, v)| *v).sum()),
        launch_bundle_share: if net_supply > 0.0 { launch_tokens / net_supply } else { 0.0 },
        launch_bundle_wallets: holdings
            .iter()
            .filter(|(w, _)| launch_cohort.get(w).copied().unwrap_or(false))
            .count(),
        net_supply_tokens: net_supply,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_789_953_000_000;

    fn trade(secs: i64, wallet: &str, side: Side, tokens: f64, pool_sol: f64) -> (i64, Trade) {
        let price = 1e-6;
        (
            T0 + secs * 1000,
            Trade {
                signature: format!("s{secs}{wallet}"),
                wallet: wallet.into(),
                ts_ms: T0 + secs * 1000,
                side,
                price_sol: price,
                price_usd: price * 112.0,
                size_sol: tokens * price,
                size_usd: tokens * price * 112.0,
                tokens,
                pool_sol_reserve: pool_sol,
                pool_token_reserve: 1.0e8,
                venue_id: 1,
                priority_fee_sol: 0.00002,
                unknown_11: 0.0,
            },
        )
    }

    /// The headline: one wallet's exit priced against the pool it would sell
    /// into, not as a bare percentage of supply.
    #[test]
    fn the_top_holder_is_measured_by_what_their_exit_would_do_to_the_price() {
        // WHALE holds 30M tokens = 30 SOL against a 100 SOL pool.
        let trades = vec![
            trade(0, "WHALE", Side::Buy, 30_000_000.0, 100.0),
            trade(1, "small", Side::Buy, 1_000_000.0, 100.0),
        ];
        let p = profile(&trades, T0 + 60_000, BUNDLE_WINDOW_MS);
        assert_eq!(p.holders, 2);
        // 30 SOL into a 100 SOL pool: 30 / 130.
        assert!((p.top_holder_dump - 30.0 / 130.0).abs() < 1e-12, "got {}", p.top_holder_dump);
        assert!((p.top5_dump - 31.0 / 131.0).abs() < 1e-12);

        // The same position against a deeper pool is a smaller threat.
        let deep = vec![
            trade(0, "WHALE", Side::Buy, 30_000_000.0, 1_000.0),
            trade(1, "small", Side::Buy, 1_000_000.0, 1_000.0),
        ];
        assert!(profile(&deep, T0 + 60_000, BUNDLE_WINDOW_MS).top_holder_dump < 0.03);
    }

    #[test]
    fn selling_reduces_a_holder_and_an_exited_wallet_stops_counting() {
        let trades = vec![
            trade(0, "WHALE", Side::Buy, 30_000_000.0, 100.0),
            trade(2, "gone", Side::Buy, 5_000_000.0, 100.0),
            trade(3, "gone", Side::Sell, 5_000_000.0, 100.0),
            trade(4, "WHALE", Side::Sell, 20_000_000.0, 100.0),
        ];
        let p = profile(&trades, T0 + 60_000, BUNDLE_WINDOW_MS);
        assert_eq!(p.holders, 1, "a wallet that sold out is not a holder");
        assert!((p.net_supply_tokens - 10_000_000.0).abs() < 1.0);
    }

    /// Many wallets filled in the launch window, holding most of the supply:
    /// the bundle signature.
    #[test]
    fn a_launch_cohort_holding_the_supply_is_visible_as_a_bundle() {
        let mut trades: Vec<(i64, Trade)> = (0..8)
            .map(|i| trade(0, &format!("bundle{i}"), Side::Buy, 10_000_000.0, 100.0))
            .collect();
        trades.push(trade(120, "late", Side::Buy, 2_000_000.0, 100.0));
        let p = profile(&trades, T0 + 300_000, BUNDLE_WINDOW_MS);
        assert_eq!(p.launch_bundle_wallets, 8);
        assert!((p.launch_bundle_share - 80.0 / 82.0).abs() < 1e-9, "got {}", p.launch_bundle_share);

        // Organic: the same wallets arriving over minutes are not a bundle.
        let spread: Vec<(i64, Trade)> = (0..8)
            .map(|i| trade(i * 30, &format!("w{i}"), Side::Buy, 10_000_000.0, 100.0))
            .collect();
        let q = profile(&spread, T0 + 300_000, BUNDLE_WINDOW_MS);
        assert_eq!(q.launch_bundle_wallets, 1, "only the first buyer is in the launch window");
        assert!(q.launch_bundle_share < 0.2);
    }

    /// Knowability: prints that had not arrived cannot inform the decision.
    #[test]
    fn only_prints_that_had_arrived_are_counted() {
        let trades = vec![
            trade(0, "WHALE", Side::Buy, 30_000_000.0, 100.0),
            trade(50, "later", Side::Buy, 90_000_000.0, 100.0),
        ];
        let early = profile(&trades, T0 + 10_000, BUNDLE_WINDOW_MS);
        assert_eq!(early.holders, 1);
        assert_eq!(profile(&trades, T0 + 60_000, BUNDLE_WINDOW_MS).holders, 2);
    }

    #[test]
    fn an_unseen_pair_is_empty_rather_than_a_guess() {
        assert_eq!(profile(&[], T0, BUNDLE_WINDOW_MS), HolderProfile::empty());
        let p = profile(&[trade(0, "w", Side::Sell, 1_000.0, 100.0)], T0 + 1_000, BUNDLE_WINDOW_MS);
        assert_eq!(p.holders, 0, "a sell with no prior buy leaves no holder");
        assert_eq!(p.top_holder_dump, 0.0);
    }
}
