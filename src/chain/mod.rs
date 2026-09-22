//! Ground truth from chain state, not from Axiom's answer about itself.
//!
//! # Why this module exists
//!
//! Success criterion 2 is explicit: a `FillRecord` produced from chain state,
//! **none of it taken from Axiom's response**. Today it is taken from exactly
//! there. [`crate::journal::FillRecord`] says so in its own field docs: the
//! signature comes from `/batched-transactions-from-user-v4` and `fee_lamports`
//! is "Axiom's `f` field".
//!
//! The cost model in [`crate::cost`] was fitted against ten of those rows. That
//! fit was verified two ways and validated on seven held-out rows, so it is real
//! work — but it is Axiom grading its own homework, and `cost/mod.rs` opens by
//! calling itself "the most load-bearing number in the system". Every hypothesis
//! is priced against it, not just the one Phase 0 retired.
//!
//! So this module has one job before it has any other: **re-derive the cost
//! model from chain-read fills and compare.** If the two agree within criterion
//! 3's 75 bps of notional, the existing constants are vindicated and everything
//! measured so far stands. If they disagree, every prior conclusion moves in the
//! same direction at once, including the Phase 0 No-Go.
//!
//! # Status: configuration only
//!
//! [`ChainConfig`] ingestion is implemented and tested. [`rpc`] and [`fills`]
//! are skeletons that compile and return [`ChainError::NotImplemented`]. They
//! are shaped so the credentials flow through from the environment on day one
//! and nothing downstream has to change when the bodies are filled in.
//!
//! # Credentials live in the environment, never in the repo
//!
//! Both keys already exist in `.env.example` and `trader doctor` already checks
//! them, so this reads the established configuration rather than inventing a
//! parallel one:
//!
//! ```text
//!   SOLANA_RPC_URL           a paid endpoint; public mainnet-beta will not
//!                            sustain getSignaturesForAddress polling
//!   AXIOM_WALLET_ADDRESS     the trading wallet. No code in this repo
//!                            discovers it: PortfolioClient takes addresses as
//!                            input and there is no get_trading_wallets.
//!   TRADING_WALLET_PUBKEYS   optional, comma-separated. Overrides the single
//!                            key when the account holds several wallets, which
//!                            the design says it may.
//! ```
//!
//! Both are required and neither is guessed at. A missing or malformed value is
//! an error naming the key, in the same spirit as [`crate::risk::rails`]:
//! refusing to guess a parameter beats defaulting to a plausible wrong one.

pub mod fills;
pub mod rpc;

/// Default per-request timeout. Overridable with `SOLANA_RPC_TIMEOUT_MS`.
pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;

/// Base58, as Solana encodes pubkeys: no `0`, `O`, `I` or `l`.
const BASE58: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Named together when neither is set, so the error does not send an operator
/// looking for a key they do not need.
const WALLET_KEYS: &str = "AXIOM_WALLET_ADDRESS (or TRADING_WALLET_PUBKEYS for several)";

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ConfigError {
    #[error("{key} is not set. The chain reader has no default for it and will not guess.")]
    Missing { key: &'static str },
    #[error("{key} is set but empty.")]
    Empty { key: &'static str },
    #[error("{key}={value:?} is not a plausible Solana pubkey: {why}")]
    BadPubkey { key: &'static str, value: String, why: &'static str },
    #[error("{key}={value:?} is not a number.")]
    NotANumber { key: &'static str, value: String },
    #[error("{key}={value:?} is not an http(s) URL.")]
    BadUrl { key: &'static str, value: String },
}

/// What the chain reader needs before it can read anything.
#[derive(Debug, Clone, PartialEq)]
pub struct ChainConfig {
    pub rpc_url: String,
    /// One or more trading wallets. Order is preserved.
    pub wallets: Vec<String>,
    pub timeout_ms: u64,
}

impl ChainConfig {
    /// Read from the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Read through an arbitrary lookup, so the rules are testable without
    /// mutating global process state. Same shape as
    /// [`crate::risk::rails::RiskParams::from_lookup`].
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let required = |key: &'static str| -> Result<String, ConfigError> {
            match get(key) {
                None => Err(ConfigError::Missing { key }),
                Some(v) if v.trim().is_empty() => Err(ConfigError::Empty { key }),
                Some(v) => Ok(v.trim().to_string()),
            }
        };

        let rpc_url = required("SOLANA_RPC_URL")?;
        if !(rpc_url.starts_with("http://") || rpc_url.starts_with("https://")) {
            return Err(ConfigError::BadUrl { key: "SOLANA_RPC_URL", value: rpc_url });
        }

        // The plural key wins when set; otherwise the single wallet the rest of
        // the repo already uses. Naming both in the error matters: an operator
        // who set only AXIOM_WALLET_ADDRESS must not be told to go find a key
        // they do not need.
        let (wallet_key, raw) = match get("TRADING_WALLET_PUBKEYS") {
            Some(v) if !v.trim().is_empty() => ("TRADING_WALLET_PUBKEYS", v),
            _ => match get("AXIOM_WALLET_ADDRESS") {
                Some(v) if !v.trim().is_empty() => ("AXIOM_WALLET_ADDRESS", v),
                Some(_) => return Err(ConfigError::Empty { key: "AXIOM_WALLET_ADDRESS" }),
                None => return Err(ConfigError::Missing { key: WALLET_KEYS }),
            },
        };
        let mut wallets = Vec::new();
        for part in raw.split(',') {
            let w = part.trim();
            if w.is_empty() {
                continue;
            }
            validate_pubkey(wallet_key, w)?;
            if !wallets.contains(&w.to_string()) {
                wallets.push(w.to_string());
            }
        }
        if wallets.is_empty() {
            return Err(ConfigError::Empty { key: wallet_key });
        }

        let timeout_ms = match get("SOLANA_RPC_TIMEOUT_MS") {
            None => DEFAULT_TIMEOUT_MS,
            Some(v) => v.trim().parse().map_err(|_| ConfigError::NotANumber {
                key: "SOLANA_RPC_TIMEOUT_MS",
                value: v,
            })?,
        };

        Ok(Self { rpc_url, wallets, timeout_ms })
    }

    /// The endpoint with any API key path segment hidden, for logs and
    /// `trader doctor`. Paid RPC URLs routinely carry the key in the path.
    pub fn redacted_url(&self) -> String {
        match self.rpc_url.split_once("://") {
            Some((scheme, rest)) => match rest.split_once('/') {
                Some((host, _)) => format!("{scheme}://{host}/<redacted>"),
                None => format!("{scheme}://{rest}"),
            },
            None => "<malformed>".to_string(),
        }
    }
}

/// Length and alphabet only. This deliberately does NOT check the ed25519
/// curve point: that needs a crypto dependency the design rules out, and a
/// typo'd-but-well-formed key fails loudly on the first RPC call anyway.
fn validate_pubkey(key: &'static str, value: &str) -> Result<(), ConfigError> {
    let bad = |why| ConfigError::BadPubkey { key, value: value.to_string(), why };
    if value.len() < 32 || value.len() > 44 {
        return Err(bad("expected 32-44 characters"));
    }
    if !value.chars().all(|c| BASE58.contains(c)) {
        return Err(bad("contains characters outside the base58 alphabet"));
    }
    Ok(())
}

/// What can go wrong once configuration is in hand.
#[derive(Debug, thiserror::Error)]
pub enum ChainError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("chain reader is not built yet: {what}. See docs/designs/post-phase0-plan.md, W2.")]
    NotImplemented { what: &'static str },
    #[error("RPC transport: {0}")]
    Transport(String),
    #[error("RPC returned an error for {method}: {message}")]
    Rpc { method: &'static str, message: String },
    #[error("cannot read {field} from the transaction: {why}")]
    Decode { field: &'static str, why: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const WALLET_A: &str = "45uK2e1BsTUv5HyEUAUoY5ZahFt4DkL7hpUsCwMVUMbN";
    const WALLET_B: &str = "9cBrNqSvmzpdrKd4SmBzBpqCUkLeC27ZQSWmWPhyn1Nn";

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> =
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k: &str| m.get(k).cloned()
    }

    fn ok_env() -> Vec<(&'static str, &'static str)> {
        vec![("SOLANA_RPC_URL", "https://rpc.example.com/abc123"), ("AXIOM_WALLET_ADDRESS", WALLET_A)]
    }

    #[test]
    fn reads_a_complete_configuration() {
        let c = ChainConfig::from_lookup(env(&ok_env())).unwrap();
        assert_eq!(c.rpc_url, "https://rpc.example.com/abc123");
        assert_eq!(c.wallets, vec![WALLET_A]);
        assert_eq!(c.timeout_ms, DEFAULT_TIMEOUT_MS);
    }

    /// The repo already has AXIOM_WALLET_ADDRESS and `trader doctor` checks it.
    /// The plural key is an override for accounts holding several wallets.
    #[test]
    fn the_plural_key_overrides_the_single_one() {
        let joined = format!("{WALLET_A},{WALLET_B}");
        let c = ChainConfig::from_lookup(env(&[
            ("SOLANA_RPC_URL", "https://rpc.example.com"),
            ("AXIOM_WALLET_ADDRESS", WALLET_B),
            ("TRADING_WALLET_PUBKEYS", &joined),
        ]))
        .unwrap();
        assert_eq!(c.wallets, vec![WALLET_A, WALLET_B]);
    }

    #[test]
    fn several_wallets_split_on_commas_and_deduplicate() {
        let joined = format!(" {WALLET_A} , {WALLET_B} ,{WALLET_A}, ");
        let c = ChainConfig::from_lookup(env(&[
            ("SOLANA_RPC_URL", "https://rpc.example.com"),
            ("TRADING_WALLET_PUBKEYS", &joined),
        ]))
        .unwrap();
        assert_eq!(c.wallets, vec![WALLET_A, WALLET_B], "order preserved, duplicates dropped");
    }

    /// Refusing to guess is the point: a missing key names itself, and when the
    /// wallet is absent the error names BOTH accepted keys.
    #[test]
    fn a_missing_or_empty_key_names_itself() {
        let e = ChainConfig::from_lookup(env(&[("AXIOM_WALLET_ADDRESS", WALLET_A)])).unwrap_err();
        assert_eq!(e, ConfigError::Missing { key: "SOLANA_RPC_URL" });

        let e =
            ChainConfig::from_lookup(env(&[("SOLANA_RPC_URL", "https://rpc.example.com")])).unwrap_err();
        assert_eq!(e, ConfigError::Missing { key: WALLET_KEYS });
        assert!(e.to_string().contains("AXIOM_WALLET_ADDRESS"), "{e}");
        assert!(e.to_string().contains("TRADING_WALLET_PUBKEYS"), "{e}");

        let e = ChainConfig::from_lookup(env(&[
            ("SOLANA_RPC_URL", "https://rpc.example.com"),
            ("AXIOM_WALLET_ADDRESS", "   "),
        ]))
        .unwrap_err();
        assert_eq!(e, ConfigError::Empty { key: "AXIOM_WALLET_ADDRESS" });
    }

    #[test]
    fn a_malformed_pubkey_is_rejected_with_a_reason() {
        for (bad, why) in [("tooshort", "expected 32-44 characters"), (
            "45uK2e1BsTUv5HyEUAUoY5ZahFt4DkL7hpUsCwMVUMb0",
            "contains characters outside the base58 alphabet",
        )] {
            let e = ChainConfig::from_lookup(env(&[
                ("SOLANA_RPC_URL", "https://rpc.example.com"),
                ("TRADING_WALLET_PUBKEYS", bad),
            ]))
            .unwrap_err();
            assert_eq!(e, ConfigError::BadPubkey { key: "TRADING_WALLET_PUBKEYS", value: bad.into(), why });
        }
    }

    #[test]
    fn a_non_http_endpoint_is_rejected() {
        let e = ChainConfig::from_lookup(env(&[
            ("SOLANA_RPC_URL", "ws://rpc.example.com"),
            ("TRADING_WALLET_PUBKEYS", WALLET_A),
        ]))
        .unwrap_err();
        assert!(matches!(e, ConfigError::BadUrl { .. }), "{e}");
    }

    #[test]
    fn the_timeout_is_overridable_and_must_be_a_number() {
        let mut v = ok_env();
        v.push(("SOLANA_RPC_TIMEOUT_MS", "2500"));
        assert_eq!(ChainConfig::from_lookup(env(&v)).unwrap().timeout_ms, 2500);

        let mut v = ok_env();
        v.push(("SOLANA_RPC_TIMEOUT_MS", "soon"));
        assert!(matches!(ChainConfig::from_lookup(env(&v)), Err(ConfigError::NotANumber { .. })));
    }

    /// Paid endpoints carry the API key in the path. It must never reach a log.
    #[test]
    fn the_redacted_url_hides_a_key_in_the_path() {
        let c = ChainConfig::from_lookup(env(&ok_env())).unwrap();
        assert_eq!(c.redacted_url(), "https://rpc.example.com/<redacted>");
        assert!(!c.redacted_url().contains("abc123"));
    }
}
