use crate::email::otp_fetcher::{from_env as otp_from_env, OtpFetcher};
use crate::utils::password::hashpassword;
use reqwest::{Client, header, Method, Response};
use serde_json::Value;
use std::time::Duration;
use super::error::AuthError;
use super::types::*;
use super::token_manager::TokenManager;

const API_ENDPOINTS: &[&str] = &[
    "https://api2.axiom.trade",
    "https://api3.axiom.trade",
    "https://api6.axiom.trade",
    "https://api7.axiom.trade",
    "https://api8.axiom.trade",
    "https://api9.axiom.trade",
    "https://api10.axiom.trade",
];

pub struct AuthClient {
    client: Client,
    otp_fetcher: Option<OtpFetcher>,
    token_manager: TokenManager,
    last_used_endpoint: Option<String>,
}

/// Step 1 of a login is done and Axiom has emailed a code. Holds the hashed
/// password and the OTP session token, so `Debug` redacts both.
pub struct PendingLogin {
    email: String,
    b64_password: String,
    otp_jwt_token: String,
}

impl PendingLogin {
    pub fn email(&self) -> &str {
        &self.email
    }
}

impl std::fmt::Debug for PendingLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingLogin").field("email", &self.email).finish_non_exhaustive()
    }
}

/// Turn a failed auth response into an error that says what actually came
/// back. The old behaviour mapped every failure to "invalid credentials",
/// which sends you to re-check a password when Cloudflare served an HTML
/// challenge page.
async fn describe_failure(step: &str, response: Response) -> AuthError {
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("none")
        .to_string();
    let body = response.text().await.unwrap_or_default();
    let snippet: String = body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    let hint = if content_type.contains("json") {
        ""
    } else {
        " — not JSON, so likely Cloudflare bot management rather than a credentials problem"
    };
    AuthError::ApiError { message: format!("{step} returned HTTP {status} [{content_type}]{hint}: {snippet}") }
}

/// Expiry from the access token's JWT `exp` claim. Falls back to 15 minutes
/// from now: short on purpose, so an unknown lifetime refreshes early rather
/// than sending a dead token. The old code guessed 1 hour at login and 15
/// minutes at refresh for the same kind of token.
fn access_token_expiry(token: &str) -> chrono::DateTime<chrono::Utc> {
    jwt_expiry(token).unwrap_or_else(|| chrono::Utc::now() + chrono::Duration::minutes(15))
}

/// The `exp` claim of a JWT, if the token is one. Reads the payload only;
/// it does not verify the signature and must never be used to trust a token.
/// Its job is telling an operator whether a copied cookie is the right value
/// and how long it has left.
pub fn jwt_expiry(token: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let claims = jwt_claims(token)?;
    chrono::DateTime::from_timestamp(claims.get("exp")?.as_i64()?, 0)
}

/// True when the token is a JWT with a readable claims object. Axiom's
/// refresh token is one, but carries no `exp` — so "no expiry" and "not a
/// token" are different answers, and only the second means a bad paste.
pub fn is_jwt(token: &str) -> bool {
    jwt_claims(token).is_some_and(|c| c.is_object())
}

fn jwt_claims(token: &str) -> Option<Value> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

impl AuthClient {
    /// Creates a new authentication client with random user agent
    /// 
    /// # Returns
    /// 
    /// AuthClient - A new instance of the authentication client
    pub fn new() -> Result<Self, AuthError> {
        let user_agent = crate::utils::user_agents::get_random_desktop_user_agent();
        Self::new_with_user_agent(user_agent)
    }
    
    /// Creates a new authentication client with specific user agent
    /// 
    /// # Arguments
    /// 
    /// * `user_agent` - &str - User agent string to use for requests
    /// 
    /// # Returns
    /// 
    /// AuthClient - A new instance of the authentication client
    pub fn new_with_user_agent(user_agent: &str) -> Result<Self, AuthError> {
        let mut headers = header::HeaderMap::new();
        headers.insert("User-Agent", user_agent.parse().unwrap());
        headers.insert("Accept", "application/json, text/plain, */*".parse().unwrap());
        headers.insert("Accept-Language", "en-US,en;q=0.5".parse().unwrap());
        headers.insert("Origin", "https://axiom.trade".parse().unwrap());
        headers.insert("Referer", "https://axiom.trade/".parse().unwrap());
        
        // Title-case header names, as a browser sends them. Axiom's edge
        // drops lowercase-header requests as bots (measured on the socket
        // host: identical headers, lowercase → 444, Title-Case → 101), and
        // hyper lowercases by default.
        let client = Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(30))
            .cookie_store(true)
            .http1_title_case_headers()
            .build()?;
        
        let otp_fetcher = otp_from_env()
            .map_err(|e| AuthError::EmailError(e.to_string()))?;
        
        let token_manager = TokenManager::new(Some(std::path::PathBuf::from(".axiom_tokens.json")));
        
        Ok(Self {
            client,
            otp_fetcher,
            token_manager,
            last_used_endpoint: None,
        })
    }
    
    /// Login with email and password
    /// 
    /// # Arguments
    /// 
    /// * `email` - &str - User's email address
    /// * `password` - &str - User's plain text password (will be hashed)
    /// * `otp_code` - Option<String> - Optional OTP code, will auto-fetch if not provided
    /// 
    /// # Returns
    /// 
    /// Result<LoginResult, AuthError> - Complete login result with tokens and Turnkey credentials
    pub async fn login_full(
        &mut self,
        email: &str,
        password: &str,
        otp_code: Option<String>,
    ) -> Result<LoginResult, AuthError> {
        let b64_password = hashpassword(password);
        
        let otp_jwt_token = self.login_step1(email, &b64_password).await?;
        
        let otp = match otp_code {
            Some(code) => code,
            None => self.fetch_otp().await?,
        };
        
        let result = self.login_step2_full(&otp_jwt_token, &otp, email, &b64_password).await?;
        
        Ok(result)
    }

    /// Login with email and password (legacy method for backward compatibility)
    /// 
    /// # Arguments
    /// 
    /// * `email` - &str - User's email address
    /// * `password` - &str - User's plain text password (will be hashed)
    /// * `otp_code` - Option<String> - Optional OTP code, will auto-fetch if not provided
    /// 
    /// # Returns
    /// 
    /// Result<AuthTokens, AuthError> - Authentication tokens on success
    pub async fn login(
        &mut self,
        email: &str,
        password: &str,
        otp_code: Option<String>,
    ) -> Result<AuthTokens, AuthError> {
        let result = self.login_full(email, password, otp_code).await?;
        Ok(result.tokens)
    }
    
    /// Login with pre-hashed password (full result)
    /// 
    /// # Arguments
    /// 
    /// * `email` - &str - User's email address
    /// * `b64_password` - &str - Base64 encoded hashed password
    /// * `otp_code` - Option<String> - Optional OTP code
    /// 
    /// # Returns
    /// 
    /// Result<LoginResult, AuthError> - Complete login result with tokens and Turnkey credentials
    pub async fn login_with_hash_full(
        &mut self,
        email: &str,
        b64_password: &str,
        otp_code: Option<String>,
    ) -> Result<LoginResult, AuthError> {
        let otp_jwt_token = self.login_step1(email, b64_password).await?;
        
        let otp = match otp_code {
            Some(code) => code,
            None => self.fetch_otp().await?,
        };
        
        let result = self.login_step2_full(&otp_jwt_token, &otp, email, b64_password).await?;
        
        Ok(result)
    }

    /// Login with pre-hashed password (legacy method for backward compatibility)
    /// 
    /// # Arguments
    /// 
    /// * `email` - &str - User's email address
    /// * `b64_password` - &str - Base64 encoded hashed password
    /// * `otp_code` - Option<String> - Optional OTP code
    /// 
    /// # Returns
    /// 
    /// Result<AuthTokens, AuthError> - Authentication tokens on success
    pub async fn login_with_hash(
        &mut self,
        email: &str,
        b64_password: &str,
        otp_code: Option<String>,
    ) -> Result<AuthTokens, AuthError> {
        let result = self.login_with_hash_full(email, b64_password, otp_code).await?;
        Ok(result.tokens)
    }
    
    /// Get the current API endpoint (selects a random one if needed)
    pub fn get_current_endpoint(&mut self) -> &'static str {
        self.get_random_endpoint()
    }
    
    /// Get a random API endpoint, excluding the last used one if possible
    fn get_random_endpoint(&mut self) -> &'static str {
        use rand::Rng;
        
        let available_endpoints: Vec<&str> = if let Some(ref last) = self.last_used_endpoint {
            API_ENDPOINTS.iter()
                .filter(|&&e| e != last.as_str())
                .copied()
                .collect()
        } else {
            API_ENDPOINTS.to_vec()
        };
        
        let mut rng = rand::thread_rng();
        let index = rng.gen_range(0..available_endpoints.len());
        let endpoint = available_endpoints[index];
        
        self.last_used_endpoint = Some(endpoint.to_string());
        endpoint
    }
    
    /// Adopt a session copied from a logged-in browser: the values of the
    /// `auth-access-token` and `auth-refresh-token` cookies.
    ///
    /// For an account that signs in with Google this is the only way in —
    /// there is no Axiom password to send. The session is saved like one from
    /// a login, so later runs reuse and refresh it.
    pub async fn import_session(&mut self, access_token: &str, refresh_token: &str) -> Result<AuthTokens, AuthError> {
        let access_token = access_token.trim().to_string();
        let tokens = AuthTokens {
            expires_at: Some(access_token_expiry(&access_token)),
            access_token,
            refresh_token: refresh_token.trim().to_string(),
        };
        self.token_manager.set_tokens(tokens.clone()).await?;
        Ok(tokens)
    }

    /// Start an interactive login: send email and password, which makes Axiom
    /// email a one-time code. Finish with [`Self::finish_login`].
    ///
    /// Split in two so a terminal can prompt for the code between the steps.
    /// [`Self::login`] cannot do that: it needs the code before step 1 has
    /// even asked for it, or an inbox.lv mailbox to fetch it from.
    pub async fn start_login(&mut self, email: &str, password: &str) -> Result<PendingLogin, AuthError> {
        let b64_password = hashpassword(password);
        let otp_jwt_token = self.login_step1(email, &b64_password).await?;
        Ok(PendingLogin { email: email.to_string(), b64_password, otp_jwt_token })
    }

    /// Complete a login started by [`Self::start_login`] with the emailed code.
    /// On success the tokens are saved, so later runs reuse the session.
    pub async fn finish_login(&mut self, pending: PendingLogin, otp_code: &str) -> Result<LoginResult, AuthError> {
        self.login_step2_full(&pending.otp_jwt_token, otp_code, &pending.email, &pending.b64_password)
            .await
    }

    /// First step of login process
    async fn login_step1(&mut self, email: &str, b64_password: &str) -> Result<String, AuthError> {
        let endpoint = self.get_random_endpoint();
        let url = format!("{}/login-password-v2", endpoint);

        let request = LoginRequest {
            email: email.to_string(),
            b64_password: b64_password.to_string(),
        };

        let response = self.client
            .post(&url)
            .json(&request)
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(describe_failure("login-password-v2", response).await);
        }

        let result: LoginStep1Response = response.json().await?;
        Ok(result.otp_jwt_token)
    }
    
    /// Second step of login process (full result with Turnkey credentials)
    async fn login_step2_full(
        &mut self,
        otp_jwt_token: &str,
        otp_code: &str,
        email: &str,
        b64_password: &str,
    ) -> Result<LoginResult, AuthError> {
        let endpoint = self.get_random_endpoint();
        let url = format!("{}/login-otp", endpoint);
        
        let request = OtpRequest {
            code: otp_code.to_string(),
            email: email.to_string(),
            b64_password: b64_password.to_string(),
        };
        
        let response = self.client
            .post(&url)
            .header("Cookie", format!("auth-otp-login-token={}", otp_jwt_token))
            .json(&request)
            .send()
            .await?;
        
        if !response.status().is_success() {
            return Err(describe_failure("login-otp", response).await);
        }

        let cookies = response.cookies();
        let mut access_token = None;
        let mut refresh_token = None;
        
        for cookie in cookies {
            match cookie.name() {
                "auth-access-token" => access_token = Some(cookie.value().to_string()),
                "auth-refresh-token" => refresh_token = Some(cookie.value().to_string()),
                _ => {}
            }
        }
        
        let response_data: LoginResponse = response.json().await?;
        
        let access = access_token
            .or(response_data.access_token)
            .ok_or(AuthError::TokenNotFound)?;
        let refresh = refresh_token
            .or(response_data.refresh_token)
            .ok_or(AuthError::TokenNotFound)?;
        
        let tokens = AuthTokens {
            expires_at: Some(access_token_expiry(&access)),
            access_token: access,
            refresh_token: refresh,
        };

        self.token_manager.set_tokens(tokens.clone()).await?;

        // Extract Turnkey credentials. Never printed: the client secret is a
        // wallet-signing credential, and even a prefix of it does not belong
        // in terminal scrollback or a shell log.
        let turnkey_credentials = if let (Some(org_id), Some(user_id), Some(client_secret)) =
            (&response_data.org_id, &response_data.user_id, &response_data.client_secret) {
            Some(TurnkeyCredentials {
                organization_id: org_id.clone(),
                user_id: user_id.clone(),
                client_secret: client_secret.clone(),
            })
        } else {
            None
        };
        
        Ok(LoginResult {
            tokens,
            turnkey_credentials,
            user_info: response_data.user,
        })
    }

    /// Second step of login process (legacy method for backward compatibility)
    async fn login_step2(
        &mut self,
        otp_jwt_token: &str,
        otp_code: &str,
        email: &str,
        b64_password: &str,
    ) -> Result<AuthTokens, AuthError> {
        let result = self.login_step2_full(otp_jwt_token, otp_code, email, b64_password).await?;
        Ok(result.tokens)
    }
    
    /// Fetch OTP automatically using configured email fetcher
    async fn fetch_otp(&self) -> Result<String, AuthError> {
        match &self.otp_fetcher {
            Some(fetcher) => {
                println!("Waiting for OTP email...");
                
                fetcher.wait_for_otp(120, 5)
                    .map_err(|e| AuthError::EmailError(e.to_string()))?
                    .ok_or(AuthError::EmailError("OTP not received within timeout".to_string()))
            }
            None => {
                Err(AuthError::OtpRequired)
            }
        }
    }
    
    /// Refresh access token using refresh token
    /// 
    /// # Arguments
    /// 
    /// * `refresh_token` - &str - The refresh token
    /// 
    /// # Returns
    /// 
    /// Result<String, AuthError> - New access token. Prefer
    /// [`Self::refresh_tokens`], which also keeps a rotated refresh token.
    pub async fn refresh_token(&mut self, refresh_token: &str) -> Result<String, AuthError> {
        Ok(self.refresh_session(refresh_token).await?.0)
    }

    /// Exchange a refresh token for a new access token, and a new refresh
    /// token if Axiom rotated it.
    ///
    /// Losing a rotated refresh token is fatal one refresh later: the old one
    /// is refused (HTTP 418) and the session is gone.
    async fn refresh_session(&mut self, refresh_token: &str) -> Result<(String, Option<String>), AuthError> {
        let endpoint = self.get_random_endpoint();
        let url = format!("{}/refresh-access-token", endpoint);
        
        let response = self.client
            .post(url)
            .header("Cookie", format!("auth-refresh-token={}", refresh_token))
            .send()
            .await?;
        
        if response.status().as_u16() == 418 {
            // Measured: no cookie → 401 "Refresh token not received"; a
            // forged token → 401 "Invalid refresh JWT token"; a GENUINE token
            // Axiom no longer honours → 418 with an empty body. Typically the
            // token was already used by whoever else holds it (a browser tab
            // renewing the same session).
            return Err(AuthError::ApiError {
                message: "refresh-access-token refused a genuine refresh token (HTTP 418): it was \
                          already used or revoked — typically by a browser tab sharing this session"
                    .into(),
            });
        }
        if !response.status().is_success() {
            // Keep the detail: "Token expired" alone cannot tell a dead
            // session from a bot filter dropping the request.
            return Err(describe_failure("refresh-access-token", response).await);
        }

        let mut access = None;
        let mut rotated = None;
        for cookie in response.cookies() {
            match cookie.name() {
                "auth-access-token" => access = Some(cookie.value().to_string()),
                "auth-refresh-token" => rotated = Some(cookie.value().to_string()),
                _ => {}
            }
        }
        Ok((access.ok_or(AuthError::TokenNotFound)?, rotated))
    }
    
    /// Gets the current authentication tokens
    /// 
    /// # Returns
    /// 
    /// Option<AuthTokens> - The current tokens if available
    pub async fn get_tokens(&self) -> Option<AuthTokens> {
        self.token_manager.get_tokens().await
    }
    
    /// Refresh tokens if needed
    /// 
    /// # Returns
    /// 
    /// Result<AuthTokens, AuthError> - Updated tokens
    pub async fn refresh_tokens(&mut self) -> Result<AuthTokens, AuthError> {
        let tokens = self.token_manager.get_tokens().await
            .ok_or(AuthError::TokenNotFound)?;
        
        let (new_access_token, rotated) = self.refresh_session(&tokens.refresh_token).await?;
        
        let new_tokens = AuthTokens {
            expires_at: Some(access_token_expiry(&new_access_token)),
            access_token: new_access_token,
            refresh_token: rotated.unwrap_or(tokens.refresh_token),
        };
        
        self.token_manager.set_tokens(new_tokens.clone()).await?;
        
        Ok(new_tokens)
    }
    
    /// Ensure we have valid authentication tokens
    /// Automatically refreshes or re-authenticates as needed
    /// 
    /// # Returns
    /// 
    /// Result<AuthTokens, AuthError> - Valid authentication tokens
    pub async fn ensure_valid_authentication(&mut self) -> Result<AuthTokens, AuthError> {
        let tokens = match self.token_manager.get_tokens().await {
            Some(t) => t,
            None => return Err(AuthError::NotAuthenticated),
        };
        
        if !tokens.is_expired() {
            return Ok(tokens);
        }
        
        self.refresh_tokens().await.map_err(|e| AuthError::RefreshFailed(e.to_string()))
    }
    
    /// Makes an authenticated request to the API
    /// 
    /// # Arguments
    /// 
    /// * `method` - Method - HTTP method
    /// * `url` - &str - The URL to request
    /// * `body` - Option<Value> - Optional JSON body
    /// 
    /// # Returns
    /// 
    /// Result<Response, AuthError> - The response from the API
    pub async fn make_authenticated_request(
        &mut self,
        method: Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<Response, AuthError> {
        let tokens = self.token_manager.get_tokens().await
            .ok_or(AuthError::TokenNotFound)?;
        
        let mut request = self.client.request(method.clone(), url)
            .header("Cookie", format!("auth-access-token={}", tokens.access_token));
        
        if let Some(ref body_val) = body {
            request = request.json(body_val);
        }
        
        let response = request.send().await?;
        
        if response.status() == 401 {
            let (new_access_token, rotated) = self.refresh_session(&tokens.refresh_token).await?;
            
            let new_tokens = AuthTokens {
                access_token: new_access_token.clone(),
                refresh_token: rotated.unwrap_or_else(|| tokens.refresh_token.clone()),
                expires_at: Some(access_token_expiry(&new_access_token)),
            };
            self.token_manager.set_tokens(new_tokens).await?;
            
            let mut retry_request = self.client.request(method, url)
                .header("Cookie", format!("auth-access-token={}", new_access_token));
            
            if let Some(body_val) = body {
                retry_request = retry_request.json(&body_val);
            }
            
            return retry_request.send().await.map_err(|e| e.into());
        }
        
        Ok(response)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn jwt(claims: &str) -> String {
        let enc = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        format!("{}.{}.sig", enc(r#"{"alg":"HS256"}"#), enc(claims))
    }

    #[test]
    fn a_copied_cookie_that_is_not_a_jwt_has_no_expiry() {
        assert_eq!(jwt_expiry("paste-went-wrong"), None);
        assert!(!is_jwt("paste-went-wrong"));
        assert!(jwt_expiry(&jwt(r#"{"exp":1789953900}"#)).is_some());
    }

    /// Axiom's refresh token has claims `iat`, `refreshTokenId`, `scope` and
    /// no `exp`. It is a valid token, not a bad paste.
    #[test]
    fn a_jwt_without_exp_is_still_a_jwt() {
        let refresh = jwt(r#"{"iat":1789953000,"refreshTokenId":"r","scope":"s"}"#);
        assert!(is_jwt(&refresh));
        assert_eq!(jwt_expiry(&refresh), None);
    }

    #[test]
    fn expiry_comes_from_the_jwt_exp_claim() {
        let t = jwt(r#"{"sub":"u","exp":1789953900}"#);
        assert_eq!(access_token_expiry(&t).timestamp(), 1_789_953_900);
    }

    #[test]
    fn an_unreadable_token_falls_back_to_a_short_lifetime() {
        for bad in ["not-a-jwt", "a.!!!.c", &jwt(r#"{"sub":"u"}"#)] {
            let left = access_token_expiry(bad) - chrono::Utc::now();
            assert!(
                left <= chrono::Duration::minutes(15) && left > chrono::Duration::minutes(14),
                "{bad}: fallback must be ~15 min, got {left}"
            );
        }
    }

    #[test]
    fn pending_login_debug_never_shows_the_hash_or_otp_token() {
        let p = PendingLogin {
            email: "me@example.com".into(),
            b64_password: "SECRET_HASH".into(),
            otp_jwt_token: "SECRET_OTP_JWT".into(),
        };
        let shown = format!("{p:?}");
        assert!(shown.contains("me@example.com"));
        assert!(!shown.contains("SECRET"), "leaked: {shown}");
    }
}
