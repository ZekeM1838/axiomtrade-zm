//! Round-trip cost model, measured from real Axiom fills.
//!
//! This is the most load-bearing number in the system. The entry gate compares
//! expected move against it, position sizing is chosen against it, and the
//! Phase 0 tape sweep evaluates every candidate rule set against it. Get this
//! wrong and every downstream conclusion is wrong in the same direction.
//!
//! # Provenance
//!
//! Fitted on 2026-09-21 against ten real fills on DONATED
//! (`CBLgLg4rjkqqwXuZjR1WAqWet2vR68Vne32J2bFLpump`), pulled from
//! `POST /batched-transactions-from-user-v4`. The fee field is `f` in Axiom's
//! own `decodeTraderTransactionsCompact`; `total_sol` EXCLUDES it.
//!
//! Verified two ways before fitting:
//!   - `Σ buy total_sol + Σ f == solInvested`  (exact, to the last decimal)
//!   - `Σ sell total_sol − Σ f == solSold`     (exact)
//!
//! Fitted on three sell rows, then validated against seven buy rows that were
//! NOT used in the fit:
//!
//! ```text
//!   notional    observed f      model          error
//!   0.008172    0.0060826       0.0060826      fit point
//!   0.018455    0.0061803       0.0061803      fit point
//!   0.030890    0.0062985       0.0062985      fit point
//!   0.019800    0.0061950       0.0061931      1.9e-6   <- held out
//! ```
//!
//! # The shape that matters
//!
//! The fee is dominated by a FIXED component (~0.006 SOL per side). Fixed cost
//! divided by clip size is the entire economics of this strategy:
//!
//! ```text
//!   0.0198 SOL clip  ->  62.6% round trip   (the operator's actual clip)
//!   0.05   SOL clip  ->  25.9%              (cannot profit at any win rate)
//!   0.25   SOL clip  ->   8.4%              (the chosen clip)
//!   1.00   SOL clip  ->   3.5%
//!   infinity         ->   1.9%              (the platform rate floor)
//! ```
//!
//! On the operator's ten trades, fees were 34% of capital invested and 54% of
//! total loss. That was a sizing failure, not a token-selection failure.
//!
//! # Units
//!
//! Everything here is LAMPORTS (u64). Money never touches f64 — only the
//! dimensionless rate and the returned ratios do. See the design doc's Units
//! section: Axiom quotes prices as SOL per whole token, but fees and balances
//! are lamports.

use serde::{Deserialize, Serialize};

pub const LAMPORTS_PER_SOL: u64 = 1_000_000_000;

/// Platform fee, fixed component. 0.006005 SOL. Fitted, see module docs.
pub const PLATFORM_FIXED_LAMPORTS: u64 = 6_005_000;

/// Platform fee, proportional component. 0.95% of notional. Fitted.
pub const PLATFORM_RATE: f64 = 0.0095;

/// Observed median of the `sol-priority-fee-v3` room over 1,468 samples.
/// Retained for reference; the live p75 is what the bot actually uses.
pub const PRIORITY_FEE_OBSERVED_MEDIAN_LAMPORTS: u64 = 50_000;

/// Observed p75 of `sol-priority-fee-v3`. The default when the live feed is
/// unavailable.
///
/// The operator's preset shipped at 2_000 lamports — 25x under the median and
/// 63x under p90 — with `autoFee: false`, which overrides Axiom's global
/// `solAutoOptimizeFeesV3`. Trades actually landing on the pool paid a median
/// 19_600 lamports (field `[13]` of the `t:<pair>` frame).
pub const PRIORITY_FEE_P75_LAMPORTS: u64 = 75_000;

/// Published `jito-bribe-fee`. 0.004 SOL.
///
/// The operator's sell preset bid 10_000 lamports against this — 400x under,
/// which means the bundle is very unlikely to be included and `mevProtection`
/// was decorative rather than effective.
pub const JITO_TIP_PUBLISHED_LAMPORTS: u64 = 4_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Buy,
    Sell,
}

/// Where the Jito tip is paid.
///
/// Default is `ExitsOnly`, and the reason is asymmetry rather than thrift: a
/// slow or failed ENTRY costs nothing, because the trade is simply not taken.
/// A slow or sandwiched EXIT traps capital in a falling position and the loss
/// is real. Paying on both sides costs ~10% round trip at the 0.25 clip versus
/// ~8.4% for exits only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MevPolicy {
    /// No Jito tip, no MEV protection. ~6.8% round trip at 0.25 SOL.
    Never,
    /// Tip on sells only. ~8.4% at 0.25 SOL. The adopted policy.
    ExitsOnly,
    /// Tip on both legs. ~10.0% at 0.25 SOL.
    BothSides,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CostModel {
    pub platform_fixed_lamports: u64,
    pub platform_rate: f64,
    /// Tracked live from `sol-priority-fee-v3` at p75. Falls back to
    /// [`PRIORITY_FEE_P75_LAMPORTS`] when the feed is unavailable.
    pub priority_fee_lamports: u64,
    /// Tracked live from the `jito-bribe-fee` room.
    pub jito_tip_lamports: u64,
    pub mev_policy: MevPolicy,
}

impl Default for CostModel {
    fn default() -> Self {
        Self {
            platform_fixed_lamports: PLATFORM_FIXED_LAMPORTS,
            platform_rate: PLATFORM_RATE,
            priority_fee_lamports: PRIORITY_FEE_P75_LAMPORTS,
            jito_tip_lamports: JITO_TIP_PUBLISHED_LAMPORTS,
            mev_policy: MevPolicy::ExitsOnly,
        }
    }
}

impl CostModel {
    /// Platform fee alone for one leg, excluding priority fee and Jito tip.
    ///
    /// This is the component fitted directly against observed fills, so it is
    /// the one the tests pin.
    pub fn platform_fee_lamports(&self, notional_lamports: u64) -> u64 {
        let proportional = (notional_lamports as f64 * self.platform_rate).round() as u64;
        self.platform_fixed_lamports + proportional
    }

    /// Total cost of one leg: platform fee + priority fee + Jito tip if the
    /// policy pays it on this side.
    pub fn side_cost_lamports(&self, notional_lamports: u64, side: Side) -> u64 {
        self.tx_fee_lamports(notional_lamports) + self.tip_lamports(side)
    }

    /// One leg's transaction fee: platform fee plus priority fee, no tip.
    pub fn tx_fee_lamports(&self, notional_lamports: u64) -> u64 {
        self.platform_fee_lamports(notional_lamports) + self.priority_fee_lamports
    }

    /// The Jito tip on one leg, if the policy pays it on this side.
    pub fn tip_lamports(&self, side: Side) -> u64 {
        let pays_tip = match (self.mev_policy, side) {
            (MevPolicy::Never, _) => false,
            (MevPolicy::ExitsOnly, Side::Sell) => true,
            (MevPolicy::ExitsOnly, Side::Buy) => false,
            (MevPolicy::BothSides, _) => true,
        };
        if pays_tip { self.jito_tip_lamports } else { 0 }
    }

    /// Every round-trip friction term for one candidate, as fractions of
    /// notional: the entry gate's `F_total`.
    ///
    /// `lp_fee_rate` is the AMM's own swap fee per leg, **unmeasured**, so
    /// callers pass an assumption (0 hides it). `latency_rate` is the round
    /// trip's expected loss to the market moving while orders are in flight,
    /// measured on the tape, and `adverse_rate` this candidate's
    /// adverse-selection penalty, so the gate charges what the fill charges.
    /// `None` for a degenerate pool.
    pub fn friction(
        &self,
        notional_lamports: u64,
        pool_sol_reserve: f64,
        lp_fee_rate: f64,
        latency_rate: f64,
        adverse_rate: f64,
    ) -> Option<Friction> {
        if notional_lamports == 0 {
            return None;
        }
        let n = notional_lamports as f64;
        let size_sol = lamports_to_sol(notional_lamports);
        Some(Friction {
            tx_fees: 2.0 * self.tx_fee_lamports(notional_lamports) as f64 / n,
            lp_fees: 2.0 * lp_fee_rate,
            impact_entry: crate::tape::decode::buy_price_impact(size_sol, pool_sol_reserve)?,
            impact_exit: crate::tape::decode::sell_price_impact_by_value(size_sol, pool_sol_reserve)?,
            tip_entry: self.tip_lamports(Side::Buy) as f64 / n,
            tip_exit: self.tip_lamports(Side::Sell) as f64 / n,
            latency: latency_rate,
            adverse: adverse_rate,
        })
    }

    /// Buy leg + sell leg, assuming the same notional on each.
    ///
    /// Sizing the sell at the buy notional is deliberately optimistic: a losing
    /// position exits at a smaller notional, which makes the fixed fee an even
    /// larger share. Treat this as a floor.
    pub fn round_trip_lamports(&self, notional_lamports: u64) -> u64 {
        self.side_cost_lamports(notional_lamports, Side::Buy)
            + self.side_cost_lamports(notional_lamports, Side::Sell)
    }

    /// Round-trip cost as a fraction of notional. `0.084` == 8.4%.
    ///
    /// Returns `f64::INFINITY` for a zero notional rather than panicking: the
    /// caller is asking "what fraction of nothing is the fee", and the honest
    /// answer is unbounded. Callers gating on this will correctly reject.
    pub fn round_trip_fraction(&self, notional_lamports: u64) -> f64 {
        if notional_lamports == 0 {
            return f64::INFINITY;
        }
        self.round_trip_lamports(notional_lamports) as f64 / notional_lamports as f64
    }

    /// Minimum price move required to break even after a full round trip.
    ///
    /// Identical to [`Self::round_trip_fraction`] and named separately because
    /// this is the quantity the entry gate reasons about. The gate requires
    /// expected move > `gate_multiple` x this.
    pub fn breakeven_move_fraction(&self, notional_lamports: u64) -> f64 {
        self.round_trip_fraction(notional_lamports)
    }

    /// The entry-gate threshold: expected move must exceed this to be worth taking.
    ///
    /// `gate_multiple` is 2.0 in the design — the move must clear twice the
    /// round-trip cost, leaving room for the trade to be merely mediocre rather
    /// than perfect.
    ///
    /// **Fee cost only.** Prefer [`Self::gate_threshold_with_impact`] wherever
    /// pool reserves are known, which is every candidate the tape covers.
    pub fn gate_threshold_fraction(&self, notional_lamports: u64, gate_multiple: f64) -> f64 {
        self.breakeven_move_fraction(notional_lamports) * gate_multiple
    }

    /// Round-trip cost including constant-product price impact for this
    /// specific pool.
    ///
    /// Fees are flat per trade; impact is not. A 0.25 SOL clip costs 2.5%
    /// round-trip impact at the gate's 20 SOL liquidity floor and 0.1% in a
    /// 500 SOL pool, so a single constant is wrong in both directions: it
    /// rejects good deep-pool trades and understates cost exactly where it
    /// bites hardest.
    ///
    /// Still **excludes the AMM's own LP fee**, which is a separate charge and
    /// has not been measured. Treat the result as a floor.
    ///
    /// Returns `None` for a degenerate pool rather than a misleading number.
    pub fn round_trip_with_impact(
        &self,
        notional_lamports: u64,
        pool_sol_reserve: f64,
    ) -> Option<f64> {
        let notional_sol = lamports_to_sol(notional_lamports);
        let impact =
            crate::tape::decode::round_trip_price_impact(notional_sol, pool_sol_reserve)?;
        Some(self.round_trip_fraction(notional_lamports) + impact)
    }

    /// Entry-gate threshold for one candidate, accounting for its pool depth.
    pub fn gate_threshold_with_impact(
        &self,
        notional_lamports: u64,
        pool_sol_reserve: f64,
        gate_multiple: f64,
    ) -> Option<f64> {
        Some(self.round_trip_with_impact(notional_lamports, pool_sol_reserve)? * gate_multiple)
    }
}

/// Round-trip friction, term by term, as fractions of notional:
///
/// `F_total = 2·tx fee + LP fees + impact_entry + impact_exit + tip_entry + tip_exit + latency`
///
/// Both legs are priced at the entry notional, so the fixed fees are a floor
/// for a losing trade, whose exit notional is smaller.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Friction {
    /// Platform fee plus priority fee, both legs.
    pub tx_fees: f64,
    /// The AMM's own swap fee, both legs. Assumed, not measured.
    pub lp_fees: f64,
    pub impact_entry: f64,
    pub impact_exit: f64,
    pub tip_entry: f64,
    pub tip_exit: f64,
    /// The market moving against the orders while they are in flight.
    pub latency: f64,
    /// Adverse selection on the entry: chasing a rise fills worse. Assumed,
    /// and computed per candidate so the gate charges what the fill charges.
    pub adverse: f64,
}

impl Friction {
    pub fn total(&self) -> f64 {
        self.tx_fees
            + self.lp_fees
            + self.impact_entry
            + self.impact_exit
            + self.tip_entry
            + self.tip_exit
            + self.latency
            + self.adverse
    }
}

/// Convert SOL (as written in config and in Axiom payloads) to lamports.
///
/// Rounds rather than truncates so `0.006005` does not become `6_004_999`.
pub fn sol_to_lamports(sol: f64) -> u64 {
    (sol * LAMPORTS_PER_SOL as f64).round() as u64
}

/// Convert lamports to SOL for display only. Never round-trip money through this.
pub fn lamports_to_sol(lamports: u64) -> f64 {
    lamports as f64 / LAMPORTS_PER_SOL as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tolerance for comparisons against the observed fills: 5e-6 SOL.
    /// The held-out buy row fits to 1.9e-6, so this is a deliberately tight bound.
    const TOL_SOL: f64 = 5e-6;

    fn assert_close(actual_lamports: u64, expected_sol: f64, what: &str) {
        let actual_sol = lamports_to_sol(actual_lamports);
        let diff = (actual_sol - expected_sol).abs();
        assert!(
            diff < TOL_SOL,
            "{what}: model gave {actual_sol:.7} SOL, observed {expected_sol:.7} SOL, \
             diff {diff:.2e} exceeds tolerance {TOL_SOL:.0e}"
        );
    }

    /// The three sell rows the model was fitted on.
    #[test]
    fn platform_fee_matches_observed_sells() {
        let m = CostModel::default();
        for (notional_sol, observed_fee_sol) in
            [(0.008172, 0.0060826), (0.018455, 0.0061803), (0.030890, 0.0062985)]
        {
            let fee = m.platform_fee_lamports(sol_to_lamports(notional_sol));
            assert_close(fee, observed_fee_sol, &format!("sell @ {notional_sol} SOL"));
        }
    }

    /// The held-out validation: seven buy rows, all at an identical 0.0198 SOL
    /// clip and an identical 0.0061950 SOL fee, none used in the fit.
    ///
    /// This is the test that would fail first if the fitted constants were ever
    /// edited without re-deriving them from fills.
    #[test]
    fn platform_fee_matches_held_out_buys() {
        let m = CostModel::default();
        let fee = m.platform_fee_lamports(sol_to_lamports(0.0198));
        assert_close(fee, 0.0061950, "held-out buy @ 0.0198 SOL");
    }

    /// The finding that resized the strategy: small clips cannot profit.
    #[test]
    fn small_clips_are_structurally_unprofitable() {
        let m = CostModel::default();

        let operator_actual = m.round_trip_fraction(sol_to_lamports(0.0198));
        assert!(
            operator_actual > 0.55,
            "0.0198 SOL clip should be a >55% round trip, got {:.1}%",
            operator_actual * 100.0
        );

        let previously_planned = m.round_trip_fraction(sol_to_lamports(0.05));
        assert!(
            previously_planned > 0.20,
            "0.05 SOL clip should be a >20% round trip, got {:.1}%",
            previously_planned * 100.0
        );
    }

    /// The chosen clip lands where the design says it does.
    #[test]
    fn chosen_clip_round_trip_is_about_eight_percent() {
        let m = CostModel::default();
        let rt = m.round_trip_fraction(sol_to_lamports(0.25));
        assert!(
            (0.080..0.090).contains(&rt),
            "0.25 SOL clip should be ~8.4% round trip, got {:.2}%",
            rt * 100.0
        );
    }

    /// Cost is monotonically decreasing in size and approaches the platform
    /// rate floor. This is the property that makes sizing the dominant lever.
    #[test]
    fn cost_fraction_decreases_toward_the_rate_floor() {
        let m = CostModel::default();
        let sizes = [0.05, 0.1, 0.25, 0.5, 1.0, 5.0, 50.0];
        let mut prev = f64::INFINITY;
        for s in sizes {
            let rt = m.round_trip_fraction(sol_to_lamports(s));
            assert!(rt < prev, "cost fraction must decrease with size; {s} SOL broke monotonicity");
            prev = rt;
        }
        // Twice the proportional rate is the asymptote (both legs pay it).
        let floor = 2.0 * PLATFORM_RATE;
        let huge = m.round_trip_fraction(sol_to_lamports(50_000.0));
        assert!(
            huge > floor && huge < floor * 1.01,
            "at huge size the round trip should approach {:.3}%, got {:.3}%",
            floor * 100.0,
            huge * 100.0
        );
    }

    /// MEV policy prices out as the design states.
    #[test]
    fn mev_policy_costs_match_the_design() {
        let clip = sol_to_lamports(0.25);
        let pct = |p| {
            let m = CostModel { mev_policy: p, ..Default::default() };
            m.round_trip_fraction(clip) * 100.0
        };
        let never = pct(MevPolicy::Never);
        let exits = pct(MevPolicy::ExitsOnly);
        let both = pct(MevPolicy::BothSides);

        assert!((6.5..7.1).contains(&never), "Never should be ~6.8%, got {never:.2}%");
        assert!((8.1..8.7).contains(&exits), "ExitsOnly should be ~8.4%, got {exits:.2}%");
        assert!((9.7..10.3).contains(&both), "BothSides should be ~10.0%, got {both:.2}%");

        // Exit-side protection costs ~1.6 points of round trip.
        let protection_cost = exits - never;
        assert!(
            (1.4..1.8).contains(&protection_cost),
            "exit MEV protection should cost ~1.6pp, got {protection_cost:.2}pp"
        );
    }

    /// Only the sell leg pays the tip under the adopted policy.
    #[test]
    fn exits_only_tips_the_sell_leg() {
        let m = CostModel::default();
        let clip = sol_to_lamports(0.25);
        let buy = m.side_cost_lamports(clip, Side::Buy);
        let sell = m.side_cost_lamports(clip, Side::Sell);
        assert_eq!(
            sell - buy,
            JITO_TIP_PUBLISHED_LAMPORTS,
            "sell leg should differ from buy leg by exactly the Jito tip"
        );
    }

    /// The gate threshold is twice the breakeven move.
    #[test]
    fn gate_threshold_is_twice_breakeven() {
        let m = CostModel::default();
        let clip = sol_to_lamports(0.25);
        let breakeven = m.breakeven_move_fraction(clip);
        let gate = m.gate_threshold_fraction(clip, 2.0);
        assert!((gate - breakeven * 2.0).abs() < 1e-12);
        assert!(
            (0.160..0.175).contains(&gate),
            "gate at 0.25 SOL should be ~16.8%, got {:.2}%",
            gate * 100.0
        );
    }

    /// Zero notional must not panic or divide by zero silently.
    #[test]
    fn zero_notional_is_unbounded_not_a_panic() {
        let m = CostModel::default();
        assert!(m.round_trip_fraction(0).is_infinite());
        // And a gate using it rejects, rather than accepting a NaN comparison.
        let expected_move = 10.0_f64;
        assert!(!(expected_move > m.gate_threshold_fraction(0, 2.0)));
    }

    /// Impact is not a rounding error at the liquidity floor, and it is
    /// negligible in a deep pool. One constant cannot serve both.
    #[test]
    fn impact_widens_the_gate_threshold_by_pool_depth() {
        let m = CostModel::default();
        let clip = sol_to_lamports(0.25);
        let fees_only = m.round_trip_fraction(clip);

        let thin = m.round_trip_with_impact(clip, 20.0).unwrap();
        let mid = m.round_trip_with_impact(clip, 100.0).unwrap();
        let deep = m.round_trip_with_impact(clip, 500.0).unwrap();

        assert!(thin > mid && mid > deep, "deeper pools must cost less");
        assert!(deep > fees_only, "impact is always additive, never negative");

        assert!(
            (0.105..0.112).contains(&thin),
            "at the 20 SOL floor round trip should be ~10.9%, got {:.2}%",
            thin * 100.0
        );
        assert!(
            (0.084..0.086).contains(&deep),
            "in a 500 SOL pool it should be ~8.5%, got {:.2}%",
            deep * 100.0
        );

        // The spread is what justifies per-candidate computation.
        let spread_pp = (thin - deep) * 100.0;
        assert!(
            spread_pp > 2.0,
            "spread between thin and deep should exceed 2pp, got {spread_pp:.2}pp"
        );

        // And it moves the gate by roughly five points.
        let gate_thin = m.gate_threshold_with_impact(clip, 20.0, 2.0).unwrap();
        let gate_deep = m.gate_threshold_with_impact(clip, 500.0, 2.0).unwrap();
        assert!((0.21..0.23).contains(&gate_thin), "thin gate {:.1}%", gate_thin * 100.0);
        assert!((0.16..0.18).contains(&gate_deep), "deep gate {:.1}%", gate_deep * 100.0);
    }

    #[test]
    fn impact_on_a_degenerate_pool_is_none_not_a_wrong_number() {
        let m = CostModel::default();
        let clip = sol_to_lamports(0.25);
        assert_eq!(m.round_trip_with_impact(clip, 0.0), None);
        assert_eq!(m.round_trip_with_impact(clip, -5.0), None);
        assert_eq!(m.gate_threshold_with_impact(clip, 0.0, 2.0), None);
    }

    /// `F_total` term by term: with no LP fee and no latency it is the fee
    /// round trip plus both legs' impact, and each extra term adds in full.
    #[test]
    fn friction_sums_every_term_of_f_total() {
        let m = CostModel::default();
        let clip = sol_to_lamports(0.25);
        let f = m.friction(clip, 50.0, 0.0, 0.0, 0.0).unwrap();
        assert!((f.tx_fees + f.tip_entry + f.tip_exit - m.round_trip_fraction(clip)).abs() < 1e-12);
        assert_eq!(f.tip_entry, 0.0, "ExitsOnly: no tip on the buy");
        assert!((f.tip_exit - 0.016).abs() < 1e-12, "0.004 SOL tip on a 0.25 SOL sell");
        assert!((f.impact_entry - 0.005).abs() < 1e-12);
        assert!(f.impact_exit < f.impact_entry, "sell impact is v/(S+v), a little under the buy's v/S");
        let rt = m.round_trip_with_impact(clip, 50.0).unwrap();
        assert!((f.total() - rt).abs() < 1e-4, "{} vs {rt}", f.total());

        let g = m.friction(clip, 50.0, 0.0025, 0.045, 0.017).unwrap();
        assert!(
            (g.total() - f.total() - 0.005 - 0.045 - 0.017).abs() < 1e-12,
            "LP fee on both legs, plus latency and adverse selection"
        );
        assert_eq!(m.friction(clip, 0.0, 0.0, 0.0, 0.0), None);
        assert_eq!(m.friction(0, 50.0, 0.0, 0.0, 0.0), None);
    }

    #[test]
    fn sol_lamports_round_trip_is_exact_at_six_decimals() {
        for sol in [0.006005, 0.0198, 0.25, 1.0, 0.000075, 0.004] {
            let round_tripped = lamports_to_sol(sol_to_lamports(sol));
            assert!(
                (round_tripped - sol).abs() < 1e-9,
                "{sol} did not survive a lamport round trip"
            );
        }
    }
}
