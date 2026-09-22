/// Shared validation for a Solana token mint address, used by both the
/// trading and market-data clients, which previously carried byte-for-byte
/// copies of this check with only their error type differing.
///
/// Returns `Ok(())` if `mint` looks like a valid mint address, or `Err`
/// with a human-readable message describing what is wrong.
pub fn validate_token_mint(mint: &str) -> Result<(), String> {
    if mint.is_empty() {
        return Err("Token mint cannot be empty".to_string());
    }

    if mint.len() < 32 || mint.len() > 44 {
        return Err(format!("Invalid mint address length: {}", mint));
    }

    if !mint.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!("Invalid characters in mint address: {}", mint));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_mint_is_rejected() {
        assert!(validate_token_mint("").is_err());
    }

    #[test]
    fn too_short_mint_is_rejected() {
        assert!(validate_token_mint("short").is_err());
    }

    #[test]
    fn too_long_mint_is_rejected() {
        let mint = "a".repeat(45);
        assert!(validate_token_mint(&mint).is_err());
    }

    #[test]
    fn non_alphanumeric_mint_is_rejected() {
        let mint = format!("{}!", "a".repeat(31));
        assert!(validate_token_mint(&mint).is_err());
    }

    #[test]
    fn well_formed_mint_is_accepted() {
        let mint = "So11111111111111111111111111111111111111112";
        assert!(mint.len() >= 32 && mint.len() <= 44);
        assert!(validate_token_mint(mint).is_ok());
    }
}
