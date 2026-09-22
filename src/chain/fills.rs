//! Signature set to [`FillRecord`], built from chain state only.
//!
//! This is the module success criterion 2 is about. Every field it produces
//! must come from the transaction as the chain recorded it:
//!
//! ```text
//!   fee_lamports    meta.fee                        not Axiom's `f`
//!   lamports_delta  post_balances - pre_balances     not Axiom's `total_sol`
//!   tokens_delta    post/preTokenBalances            not Axiom's `tokens`
//!   slot            the slot it landed in            not Axiom's answer
//! ```
//!
//! The existing journal path fills the same struct from
//! `/batched-transactions-from-user-v4`. Both will run side by side during
//! W2.5: same trades, two independent readings, and the difference is the
//! measurement.
//!
//! # A failed transaction is still a cost
//!
//! It pays fees and moves no tokens. Dropping failed transactions would flatter
//! every cost number, so they are read and recorded like any other.
//!
//! # Status: skeleton
//!
//! Types and signatures are settled. Bodies return
//! [`ChainError::NotImplemented`] until W2.2.

use super::rpc::{ConfirmedTransaction, RpcClient};
use super::ChainError;
use crate::journal::FillRecord;

/// How one chain-read fill compares against the fitted cost model.
///
/// Criterion 3, stated correctly: `median(|measured - predicted|) <= 75 bps of
/// notional`, where `predicted` is frozen at the value the gate used at entry.
/// The original form compared a ratio against a bps threshold, which is a unit
/// error, and collapsed to zero by construction once the gate switched to
/// measured cost.
#[derive(Debug, Clone, PartialEq)]
pub struct CostComparison {
    pub signature: String,
    /// Notional the fee was charged against, lamports.
    pub notional_lamports: u64,
    /// What the chain actually charged.
    pub measured_fee_lamports: i64,
    /// What [`crate::cost::CostModel`] predicts for that notional.
    pub predicted_fee_lamports: i64,
    /// `|measured - predicted|` as basis points of notional. The criterion-3
    /// statistic, per fill; the criterion takes the median across fills.
    pub abs_error_bps: f64,
}

/// Read every fill for the configured wallets since each one's checkpoint.
///
/// Returns records ready for the journal, in ascending slot order so a partial
/// run can be resumed from the last one written.
pub async fn read_fills_since(
    _rpc: &RpcClient,
    _checkpoints: &[(String, Option<String>)],
) -> Result<Vec<FillRecord>, ChainError> {
    Err(ChainError::NotImplemented { what: "chain fill reader (W2.2)" })
}

/// One confirmed transaction to a [`FillRecord`], for `wallet`.
///
/// `None` when the transaction moved no tokens for this wallet and so is not a
/// fill: an unrelated transfer, or an approval. It is not an error.
pub fn fill_from_transaction(
    _tx: &ConfirmedTransaction,
    _wallet: &str,
) -> Result<Option<FillRecord>, ChainError> {
    Err(ChainError::NotImplemented { what: "transaction to FillRecord (W2.2)" })
}

/// Compare chain-read fills against the fitted cost model. **This is W2.5, and
/// it is the reason W2 survived the Phase 0 No-Go.**
///
/// If the medians agree within 75 bps of notional, the constants in
/// [`crate::cost`] are vindicated and every number measured against them
/// stands. If they do not, each of those numbers moves in the same direction at
/// once, and the Phase 0 sweep becomes a mandatory re-run rather than a closed
/// question.
pub fn compare_against_cost_model(_fills: &[FillRecord]) -> Result<Vec<CostComparison>, ChainError> {
    Err(ChainError::NotImplemented { what: "cost model revalidation (W2.5)" })
}

/// The criterion-3 verdict over a set of comparisons.
///
/// `None` when `comparisons` is empty: with no fills there is no median, and
/// reporting a pass on zero samples is the failure mode criterion 3 was
/// rewritten to avoid.
pub fn criterion_3_median_bps(comparisons: &[CostComparison]) -> Option<f64> {
    if comparisons.is_empty() {
        return None;
    }
    let mut v: Vec<f64> = comparisons.iter().map(|c| c.abs_error_bps).collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = v.len() / 2;
    Some(if v.len() % 2 == 0 { (v[mid - 1] + v[mid]) / 2.0 } else { v[mid] })
}

/// Criterion 3's threshold: 75 basis points of notional.
pub const CRITERION_3_MAX_BPS: f64 = 75.0;

#[cfg(test)]
mod tests {
    use super::*;

    fn cmp(bps: f64) -> CostComparison {
        CostComparison {
            signature: format!("sig{bps}"),
            notional_lamports: 250_000_000,
            measured_fee_lamports: 6_005_000,
            predicted_fee_lamports: 6_005_000,
            abs_error_bps: bps,
        }
    }

    /// Zero fills must not read as a pass.
    #[test]
    fn no_comparisons_yields_no_verdict() {
        assert_eq!(criterion_3_median_bps(&[]), None);
    }

    #[test]
    fn the_median_is_the_statistic_odd_and_even() {
        assert_eq!(criterion_3_median_bps(&[cmp(10.0), cmp(200.0), cmp(20.0)]), Some(20.0));
        assert_eq!(criterion_3_median_bps(&[cmp(10.0), cmp(20.0), cmp(30.0), cmp(40.0)]), Some(25.0));
    }

    /// A single wild fill must not fail an otherwise calibrated model, which is
    /// exactly why the criterion takes a median rather than a max.
    #[test]
    fn one_outlier_does_not_decide_the_criterion() {
        let v = [cmp(5.0), cmp(9.0), cmp(12.0), cmp(15.0), cmp(100_000.0)];
        let median = criterion_3_median_bps(&v).unwrap();
        assert_eq!(median, 12.0);
        assert!(median <= CRITERION_3_MAX_BPS);
    }

    #[tokio::test]
    async fn the_stubs_report_not_implemented_and_name_their_task() {
        let rpc = RpcClient::new(super::super::ChainConfig {
            rpc_url: "https://rpc.example.com".into(),
            wallets: vec!["45uK2e1BsTUv5HyEUAUoY5ZahFt4DkL7hpUsCwMVUMbN".into()],
            timeout_ms: 10_000,
        });
        let e = read_fills_since(&rpc, &[]).await.unwrap_err();
        assert!(e.to_string().contains("W2.2"), "{e}");
        let e = compare_against_cost_model(&[]).unwrap_err();
        assert!(e.to_string().contains("W2.5"), "{e}");
    }
}
