//! Thin JSON-RPC client: `getSignaturesForAddress` and `getTransaction`.
//!
//! Deliberately thin, and deliberately not `solana-sdk`. The design rules that
//! dependency out because transaction construction never happens locally — this
//! process only ever *reads* what already landed. Two methods cover that.
//!
//! # Status: skeleton
//!
//! Signatures and types are settled so callers can be written against them.
//! Bodies return [`ChainError::NotImplemented`] until W2.1 lands.
//!
//! # Why paid RPC is not optional
//!
//! `getSignaturesForAddress` polling is the access pattern public mainnet-beta
//! rate-limits hardest. The design budgets ~$50/mo for a shared endpoint and
//! calls it required from day one, separately from the $200-500/mo archival
//! access that TODOS #2 defers and this plan does not spend.

use super::{ChainConfig, ChainError};

/// One confirmed signature against a watched wallet.
#[derive(Debug, Clone, PartialEq)]
pub struct SignatureInfo {
    pub signature: String,
    pub slot: i64,
    /// Chain block time, seconds. `None` on the rare unarchived block.
    pub block_time_s: Option<i64>,
    /// `Some(_)` when the transaction landed but failed. A failed transaction
    /// still costs fees, so it is a real cost event and must not be dropped.
    pub err: Option<String>,
}

/// A confirmed transaction, still in chain terms. Turning this into a
/// [`crate::journal::FillRecord`] is [`super::fills`]'s job, not this one's:
/// transport and interpretation stay apart so a decoding change never silently
/// becomes a transport change.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmedTransaction {
    pub signature: String,
    pub slot: i64,
    pub block_time_s: Option<i64>,
    /// Total fee in lamports, as the chain charged it. This is the number that
    /// settles whether the fitted platform-fee constants are right.
    pub fee_lamports: i64,
    /// Lamport balances before and after, indexed by account, straight from
    /// `meta`. The wallet's own delta is the ground truth for what a trade cost.
    pub pre_balances: Vec<i64>,
    pub post_balances: Vec<i64>,
    /// Account keys in the order the balance vectors use.
    pub account_keys: Vec<String>,
    /// Raw `meta.preTokenBalances` / `meta.postTokenBalances`, undecoded.
    pub pre_token_balances: serde_json::Value,
    pub post_token_balances: serde_json::Value,
    pub err: Option<String>,
}

/// Reads confirmed history for the configured wallets.
#[derive(Debug, Clone)]
pub struct RpcClient {
    config: ChainConfig,
}

impl RpcClient {
    pub fn new(config: ChainConfig) -> Self {
        Self { config }
    }

    /// Build from the environment. The usual entry point.
    pub fn from_env() -> Result<Self, ChainError> {
        Ok(Self::new(ChainConfig::from_env()?))
    }

    pub fn config(&self) -> &ChainConfig {
        &self.config
    }

    /// Confirmed signatures for `wallet`, newest first, stopping once `until`
    /// is reached. `until` is the journal's checkpoint, so a restart re-reads
    /// only what it has not already attributed.
    pub async fn signatures_for_address(
        &self,
        _wallet: &str,
        _until: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<SignatureInfo>, ChainError> {
        Err(ChainError::NotImplemented { what: "getSignaturesForAddress (W2.1)" })
    }

    /// One confirmed transaction. `None` when the signature is unknown to this
    /// endpoint, which for a non-archival node means it has aged out rather
    /// than that it never existed — the caller must not read `None` as "no such
    /// transaction".
    pub async fn transaction(&self, _signature: &str) -> Result<Option<ConfirmedTransaction>, ChainError> {
        Err(ChainError::NotImplemented { what: "getTransaction (W2.1)" })
    }

    /// Cheap reachability probe for `trader doctor`, so a dead or unauthorised
    /// endpoint is caught at startup rather than mid-read.
    pub async fn health(&self) -> Result<(), ChainError> {
        Err(ChainError::NotImplemented { what: "getHealth (W2.1)" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ChainConfig {
        ChainConfig {
            rpc_url: "https://rpc.example.com/key".into(),
            wallets: vec!["45uK2e1BsTUv5HyEUAUoY5ZahFt4DkL7hpUsCwMVUMbN".into()],
            timeout_ms: super::super::DEFAULT_TIMEOUT_MS,
        }
    }

    #[test]
    fn a_client_carries_its_configuration_without_leaking_the_key() {
        let c = RpcClient::new(config());
        assert_eq!(c.config().wallets.len(), 1);
        assert!(!c.config().redacted_url().contains("key"));
    }

    /// The stubs must fail loudly and say which task fills them in, so a caller
    /// wired up early cannot mistake "not built" for "no fills found".
    #[tokio::test]
    async fn every_stub_reports_not_implemented_rather_than_an_empty_result() {
        let c = RpcClient::new(config());
        for e in [
            c.signatures_for_address("w", None, 10).await.err(),
            c.transaction("sig").await.err(),
            c.health().await.err(),
        ] {
            let e = e.expect("a stub must not return Ok");
            assert!(matches!(e, ChainError::NotImplemented { .. }), "{e}");
            assert!(e.to_string().contains("W2"), "the error names the task: {e}");
        }
    }
}
