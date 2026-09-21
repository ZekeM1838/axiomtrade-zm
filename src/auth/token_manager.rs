use super::error::AuthError;
use super::types::AuthTokens;
use serde_json;
use std::fs;
use std::path::PathBuf;
use tokio::sync::RwLock;
use std::sync::Arc;

pub struct TokenManager {
    tokens: Arc<RwLock<Option<AuthTokens>>>,
    storage_path: Option<PathBuf>,
}

impl TokenManager {
    /// Creates a new token manager
    /// 
    /// # Arguments
    /// 
    /// * `storage_path` - Option<PathBuf> - Optional path to store tokens persistently
    /// 
    /// # Returns
    /// 
    /// TokenManager - A new instance of the token manager
    pub fn new(storage_path: Option<PathBuf>) -> Self {
        let tokens = if let Some(ref path) = storage_path {
            Self::load_from_file_sync(path).ok()
        } else {
            None
        };
        
        Self {
            tokens: Arc::new(RwLock::new(tokens)),
            storage_path,
        }
    }
    
    fn load_from_file_sync(path: &PathBuf) -> Result<AuthTokens, Box<dyn std::error::Error>> {
        let content = std::fs::read_to_string(path)?;
        let tokens = serde_json::from_str(&content)?;
        Ok(tokens)
    }
    
    /// Set new tokens
    /// 
    /// # Arguments
    /// 
    /// * `tokens` - AuthTokens - The authentication tokens to store
    pub async fn set_tokens(&self, tokens: AuthTokens) -> Result<(), AuthError> {
        {
            let mut guard = self.tokens.write().await;
            *guard = Some(tokens.clone());
        }
        
        if let Some(path) = &self.storage_path {
            self.save_to_file(path, &tokens)?;
        }
        
        Ok(())
    }
    
    /// Get current tokens
    /// 
    /// # Returns
    /// 
    /// Option<AuthTokens> - The stored tokens if available
    pub async fn get_tokens(&self) -> Option<AuthTokens> {
        let guard = self.tokens.read().await;
        guard.clone()
    }
    
    /// Get access token
    /// 
    /// # Returns
    /// 
    /// Result<String, AuthError> - The access token if available
    pub async fn get_access_token(&self) -> Result<String, AuthError> {
        let guard = self.tokens.read().await;
        guard
            .as_ref()
            .map(|t| t.access_token.clone())
            .ok_or(AuthError::TokenNotFound)
    }
    
    /// Get refresh token
    /// 
    /// # Returns
    /// 
    /// Result<String, AuthError> - The refresh token if available
    pub async fn get_refresh_token(&self) -> Result<String, AuthError> {
        let guard = self.tokens.read().await;
        guard
            .as_ref()
            .map(|t| t.refresh_token.clone())
            .ok_or(AuthError::TokenNotFound)
    }
    
    /// Check if tokens are expired
    /// 
    /// # Returns
    /// 
    /// bool - True if tokens are expired or not set
    pub async fn is_expired(&self) -> bool {
        let guard = self.tokens.read().await;
        match &*guard {
            Some(tokens) => tokens.is_expired(),
            None => true,
        }
    }
    
    /// Check if tokens need refresh
    /// 
    /// # Returns
    /// 
    /// bool - True if tokens need refresh soon or not set
    pub async fn needs_refresh(&self) -> bool {
        let guard = self.tokens.read().await;
        match &*guard {
            Some(tokens) => tokens.needs_refresh(),
            None => true,
        }
    }
    
    /// Clear stored tokens
    pub async fn clear(&self) -> Result<(), AuthError> {
        {
            let mut guard = self.tokens.write().await;
            *guard = None;
        }
        
        if let Some(path) = &self.storage_path {
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        
        Ok(())
    }
    
    /// Save tokens to file, readable by the owner only.
    ///
    /// The file holds a live refresh token: a bearer credential for the
    /// account. It gets the same 0600 treatment as `.env`. Permissions are
    /// set on every write, not just at creation, so a file left 0644 by an
    /// older build is tightened the next time it is saved.
    fn save_to_file(&self, path: &PathBuf, tokens: &AuthTokens) -> Result<(), AuthError> {
        let json = serde_json::to_string_pretty(tokens)?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            f.write_all(json.as_bytes())?;
        }
        #[cfg(not(unix))]
        fs::write(path, json)?;
        Ok(())
    }
    
    /// Create a token manager from environment variables
    /// 
    /// # Returns
    /// 
    /// Result<Option<TokenManager>, AuthError> - Token manager if tokens are in env
    pub fn from_env() -> Result<Option<Self>, AuthError> {
        let access_token = std::env::var("AXIOM_ACCESS_TOKEN").ok();
        let refresh_token = std::env::var("AXIOM_REFRESH_TOKEN").ok();
        
        match (access_token, refresh_token) {
            (Some(access), Some(refresh)) => {
                let manager = Self::new(None);
                let tokens = AuthTokens {
                    access_token: access,
                    refresh_token: refresh,
                    expires_at: None,
                };
                
                let tokens_arc = manager.tokens.clone();
                tokio::spawn(async move {
                    let mut guard = tokens_arc.write().await;
                    *guard = Some(tokens);
                });
                
                Ok(Some(manager))
            }
            _ => Ok(None),
        }
    }
}
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tokens() -> AuthTokens {
        AuthTokens { access_token: "a".into(), refresh_token: "r".into(), expires_at: None }
    }

    #[tokio::test]
    async fn token_file_is_owner_only_even_if_it_was_world_readable() {
        let dir = std::env::temp_dir().join(format!("tok-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".axiom_tokens.json");

        // A file an older build left world-readable.
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let tm = TokenManager::new(Some(path.clone()));
        tm.set_tokens(tokens()).await.unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "refresh token must not be group/world readable");
        let back = TokenManager::new(Some(path)).get_tokens().await.unwrap();
        assert_eq!(back.refresh_token, "r");
    }
}
