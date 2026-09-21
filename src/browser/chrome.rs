//! The bot's own Chrome window, and reading the Axiom session out of it.
//!
//! The operator signs in to axiom.trade with Google once, in a Chrome window
//! that uses a **dedicated profile** and has remote debugging on. From then
//! on the bot reads the session cookies from that window over the Chrome
//! DevTools Protocol whenever it needs them. Nothing is copied by hand.
//!
//! # Who renews the session
//!
//! The Axiom tab does, never the bot. Axiom's refresh tokens are single-use:
//! a genuine but already-used one is refused with HTTP 418. If the bot
//! refreshed with the window's token, the window's own next renewal would
//! fail and sign it out. So the bot only READS. When the access token is
//! about to lapse it reloads the tab, which makes the page renew itself, and
//! reads the fresh cookies again.
//!
//! # Why a dedicated profile
//!
//! Chrome 136+ ignores `--remote-debugging-port` on the default user-data-dir,
//! precisely so a debugging port cannot expose an everyday profile. It also
//! bounds what the port reaches to this one window's logins.
//!
//! **The port is a credential.** Any local process that can reach
//! `127.0.0.1:<port>` controls this Chrome, Axiom session included. Chrome
//! binds it to loopback only, and web pages cannot use it (Chrome rejects
//! their Origin), but on a shared machine it is an open door.

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_tungstenite::tungstenite::protocol::Message;

pub const AXIOM_URL: &str = "https://axiom.trade";
pub const DEFAULT_DEBUG_PORT: u16 = 9333;

#[derive(Debug, thiserror::Error)]
pub enum BrowserError {
    #[error("{0}")]
    Config(String),
    #[error("could not launch Chrome: {0}")]
    Launch(std::io::Error),
    #[error("Chrome did not open its debugging port {port} within {secs}s")]
    NoDebugPort { port: u16, secs: u64 },
    #[error("Chrome DevTools: {0}")]
    Cdp(String),
}

#[derive(Debug, Clone)]
pub struct ChromeConfig {
    pub binary: PathBuf,
    pub user_data_dir: PathBuf,
    pub profile_directory: String,
    pub port: u16,
}

impl ChromeConfig {
    /// `CHROME_BINARY`, `CHROME_USER_DATA_DIR`, `CHROME_PROFILE_DIRECTORY`,
    /// `CHROME_DEBUG_PORT`. Refuses Chrome's everyday user-data-dir.
    pub fn from_env() -> Result<Self, BrowserError> {
        let get = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let home = std::env::var("HOME").unwrap_or_default();
        let binary = get("CHROME_BINARY")
            .unwrap_or_else(|| "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into());
        let user_data_dir = get("CHROME_USER_DATA_DIR")
            .map(|d| expand_home(&d, &home))
            .unwrap_or_else(|| format!("{home}/.axiom-bot/chrome-profile"));
        let port = match get("CHROME_DEBUG_PORT") {
            None => DEFAULT_DEBUG_PORT,
            Some(p) => p
                .parse()
                .map_err(|_| BrowserError::Config(format!("CHROME_DEBUG_PORT={p:?} is not a port number")))?,
        };
        let cfg = Self {
            binary: PathBuf::from(binary),
            user_data_dir: PathBuf::from(user_data_dir),
            profile_directory: get("CHROME_PROFILE_DIRECTORY").unwrap_or_else(|| "Default".into()),
            port,
        };
        if is_everyday_chrome_dir(&cfg.user_data_dir) {
            return Err(BrowserError::Config(format!(
                "CHROME_USER_DATA_DIR is your everyday Chrome ({}). The bot needs its own \
                 profile: Chrome ignores remote debugging on the default one, and it would \
                 expose every site you are logged into. Use ~/.axiom-bot/chrome-profile.",
                cfg.user_data_dir.display()
            )));
        }
        Ok(cfg)
    }

    /// Chrome's command line. Deliberately NOT `--enable-automation`: that
    /// flags the browser as automated and Google refuses to sign in to it.
    pub fn launch_args(&self) -> Vec<String> {
        vec![
            format!("--user-data-dir={}", self.user_data_dir.display()),
            format!("--profile-directory={}", self.profile_directory),
            format!("--remote-debugging-port={}", self.port),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            AXIOM_URL.into(),
        ]
    }
}

fn expand_home(path: &str, home: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None => path.to_string(),
    }
}

/// Chrome's own default data directory on macOS.
pub fn is_everyday_chrome_dir(dir: &Path) -> bool {
    let s = dir.to_string_lossy();
    let s = s.trim_end_matches('/');
    s.ends_with("Library/Application Support/Google/Chrome")
}

/// Start the bot's Chrome, detached into its own process group so Ctrl-C on
/// the recorder does not close the window the operator signed in to.
pub fn launch(cfg: &ChromeConfig) -> Result<(), BrowserError> {
    use std::os::unix::process::CommandExt;
    std::fs::create_dir_all(&cfg.user_data_dir).map_err(BrowserError::Launch)?;
    std::process::Command::new(&cfg.binary)
        .args(cfg.launch_args())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .map(|_| ())
        .map_err(BrowserError::Launch)
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(3)).build().expect("reqwest client")
}

/// The browser-level DevTools WebSocket URL, if Chrome is listening.
pub async fn browser_ws_url(port: u16) -> Option<String> {
    let v: Value = http()
        .get(format!("http://127.0.0.1:{port}/json/version"))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    v.get("webSocketDebuggerUrl")?.as_str().map(String::from)
}

/// The bot Chrome's own User-Agent. The socket handshake presents it, so the
/// session is used by the same browser identity it was issued to.
pub async fn user_agent(port: u16) -> Option<String> {
    let v: Value = http()
        .get(format!("http://127.0.0.1:{port}/json/version"))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    v.get("User-Agent")?.as_str().map(String::from)
}

/// Chrome is running on this profile. `SingletonLock` is a symlink whose
/// target (`<host>-<pid>`) is not a real path, so `Path::exists` — which
/// follows it — always says no. Check the link itself.
pub fn profile_in_use(user_data_dir: &Path) -> bool {
    std::fs::symlink_metadata(user_data_dir.join("SingletonLock")).is_ok()
}

/// Wait for the debugging port after a launch.
pub async fn wait_for_port(port: u16, secs: u64) -> Result<String, BrowserError> {
    for _ in 0..secs * 4 {
        if let Some(u) = browser_ws_url(port).await {
            return Ok(u);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(BrowserError::NoDebugPort { port, secs })
}

/// One DevTools call over a fresh connection. Session-less browser methods
/// only, which is all this module needs.
pub async fn cdp_call(ws_url: &str, method: &str, params: Value) -> Result<Value, BrowserError> {
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| BrowserError::Cdp(format!("connect: {e}")))?;
    let msg = json!({ "id": 1, "method": method, "params": params }).to_string();
    ws.send(Message::Text(msg)).await.map_err(|e| BrowserError::Cdp(e.to_string()))?;
    let reply = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = ws.next().await {
            let Ok(Message::Text(t)) = frame else { continue };
            let Ok(v) = serde_json::from_str::<Value>(&t) else { continue };
            if v.get("id") == Some(&json!(1)) {
                return Ok(v);
            }
        }
        Err(BrowserError::Cdp("connection closed before a reply".into()))
    })
    .await
    .map_err(|_| BrowserError::Cdp(format!("{method}: no reply in 5s")))??;
    let _ = ws.close(None).await;
    if let Some(err) = reply.get("error") {
        return Err(BrowserError::Cdp(format!("{method}: {err}")));
    }
    Ok(reply.get("result").cloned().unwrap_or(Value::Null))
}

/// The two Axiom session cookies, as read from the browser.
#[derive(Clone, PartialEq)]
pub struct SessionCookies {
    pub access_token: String,
    pub refresh_token: String,
}

impl std::fmt::Debug for SessionCookies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionCookies { <redacted> }")
    }
}

fn is_axiom_domain(domain: &str) -> bool {
    let d = domain.trim_start_matches('.');
    d == "axiom.trade" || d.ends_with(".axiom.trade")
}

/// `iat` of a JWT, for choosing the freshest of several copies.
fn issued_at(token: &str) -> i64 {
    use base64::Engine;
    token
        .split('.')
        .nth(1)
        .and_then(|p| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(p.trim_end_matches('=')).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|c| c.get("iat")?.as_i64())
        .unwrap_or(i64::MIN)
}

/// Pick the session cookies out of a `Storage.getCookies` result.
///
/// Only cookies scoped to axiom.trade count: a same-named cookie from any
/// other site is ignored. When several axiom.trade copies exist (host-only
/// and domain-wide), the most recently issued wins.
pub fn pick_session_cookies(result: &Value) -> Option<SessionCookies> {
    let cookies = result.get("cookies")?.as_array()?;
    let freshest = |name: &str| -> Option<String> {
        cookies
            .iter()
            .filter(|c| c.get("name").and_then(Value::as_str) == Some(name))
            .filter(|c| c.get("domain").and_then(Value::as_str).is_some_and(is_axiom_domain))
            .filter_map(|c| c.get("value").and_then(Value::as_str))
            .filter(|v| !v.is_empty())
            .max_by_key(|v| issued_at(v))
            .map(String::from)
    };
    Some(SessionCookies {
        access_token: freshest("auth-access-token")?,
        refresh_token: freshest("auth-refresh-token")?,
    })
}

/// Read the session from the running bot Chrome. `None` means not signed in.
pub async fn read_session(browser_ws: &str) -> Result<Option<SessionCookies>, BrowserError> {
    let result = cdp_call(browser_ws, "Storage.getCookies", json!({})).await?;
    Ok(pick_session_cookies(&result))
}

/// Page targets currently open on axiom.trade.
async fn axiom_pages(port: u16) -> Result<Vec<Value>, BrowserError> {
    let list: Value = http()
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .send()
        .await
        .map_err(|e| BrowserError::Cdp(format!("list tabs: {e}")))?
        .json()
        .await
        .map_err(|e| BrowserError::Cdp(format!("list tabs: {e}")))?;
    Ok(list
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
        .filter(|t| t.get("url").and_then(Value::as_str).is_some_and(|u| u.starts_with(AXIOM_URL)))
        .cloned()
        .collect())
}

/// The DevTools URL of an axiom.trade tab, for code that must run its
/// requests as the page — Axiom answers some routes only to a real browser
/// session. See [`crate::tape::price`].
pub async fn axiom_page_ws(port: u16) -> Result<Option<String>, BrowserError> {
    Ok(axiom_pages(port)
        .await?
        .first()
        .and_then(|p| p.get("webSocketDebuggerUrl"))
        .and_then(Value::as_str)
        .map(String::from))
}

/// Make sure an axiom.trade tab is open; the page is what keeps the session
/// renewed.
pub async fn ensure_axiom_tab(port: u16) -> Result<(), BrowserError> {
    if !axiom_pages(port).await?.is_empty() {
        return Ok(());
    }
    // Chrome 111+ requires PUT for /json/new.
    http()
        .put(format!("http://127.0.0.1:{port}/json/new?{AXIOM_URL}"))
        .send()
        .await
        .map_err(|e| BrowserError::Cdp(format!("open axiom tab: {e}")))?;
    Ok(())
}

/// Reload the axiom.trade tab so the page renews its own session.
pub async fn reload_axiom_tab(port: u16) -> Result<(), BrowserError> {
    let pages = axiom_pages(port).await?;
    let Some(ws) = pages.first().and_then(|p| p.get("webSocketDebuggerUrl")).and_then(Value::as_str) else {
        return ensure_axiom_tab(port).await;
    };
    cdp_call(ws, "Page.reload", json!({})).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn jwt(iat: i64) -> String {
        let enc = |s: String| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        format!("{}.{}.sig", enc(r#"{"alg":"HS256"}"#.into()), enc(format!(r#"{{"iat":{iat}}}"#)))
    }

    fn cookie(name: &str, value: &str, domain: &str) -> Value {
        json!({ "name": name, "value": value, "domain": domain, "path": "/", "httpOnly": true })
    }

    #[test]
    fn picks_axiom_session_cookies_and_ignores_other_sites() {
        let result = json!({ "cookies": [
            cookie("auth-access-token", "EVIL", "evil.example"),
            cookie("auth-access-token", &jwt(100), ".axiom.trade"),
            cookie("auth-refresh-token", &jwt(100), ".axiom.trade"),
            cookie("SID", "google", ".google.com"),
        ]});
        let s = pick_session_cookies(&result).unwrap();
        assert_eq!(s.access_token, jwt(100));
        assert_eq!(s.refresh_token, jwt(100));
    }

    #[test]
    fn the_most_recently_issued_copy_wins() {
        let result = json!({ "cookies": [
            cookie("auth-access-token", &jwt(100), "api2.axiom.trade"),
            cookie("auth-access-token", &jwt(200), ".axiom.trade"),
            cookie("auth-refresh-token", &jwt(150), "axiom.trade"),
        ]});
        assert_eq!(pick_session_cookies(&result).unwrap().access_token, jwt(200));
    }

    #[test]
    fn not_signed_in_is_none() {
        let only_access = json!({ "cookies": [cookie("auth-access-token", &jwt(1), ".axiom.trade")] });
        assert_eq!(pick_session_cookies(&only_access), None);
        assert_eq!(pick_session_cookies(&json!({ "cookies": [] })), None);
        let lookalike = json!({ "cookies": [
            cookie("auth-access-token", &jwt(1), "notaxiom.trade"),
            cookie("auth-refresh-token", &jwt(1), "notaxiom.trade"),
        ]});
        assert_eq!(pick_session_cookies(&lookalike), None, "a lookalike domain is not axiom.trade");
    }

    #[test]
    fn session_cookies_never_print() {
        let s = SessionCookies { access_token: "SECRET_A".into(), refresh_token: "SECRET_R".into() };
        assert!(!format!("{s:?}").contains("SECRET"));
    }

    #[test]
    fn launch_args_use_the_dedicated_profile_and_are_not_flagged_as_automation() {
        let cfg = ChromeConfig {
            binary: "/x/Chrome".into(),
            user_data_dir: "/Users/me/.axiom-bot/chrome-profile".into(),
            profile_directory: "Default".into(),
            port: 9333,
        };
        let args = cfg.launch_args();
        assert!(args.contains(&"--user-data-dir=/Users/me/.axiom-bot/chrome-profile".to_string()));
        assert!(args.contains(&"--remote-debugging-port=9333".to_string()));
        assert!(args.contains(&AXIOM_URL.to_string()));
        assert!(!args.iter().any(|a| a.contains("enable-automation")), "Google refuses sign-in to automated browsers");
    }

    #[test]
    fn the_everyday_chrome_profile_is_refused() {
        assert!(is_everyday_chrome_dir(Path::new("/Users/me/Library/Application Support/Google/Chrome")));
        assert!(is_everyday_chrome_dir(Path::new("/Users/me/Library/Application Support/Google/Chrome/")));
        assert!(!is_everyday_chrome_dir(Path::new("/Users/me/.axiom-bot/chrome-profile")));
    }

    /// The bug this replaces: `exists()` follows Chrome's dangling
    /// `SingletonLock` symlink and reports "not running" while it runs.
    #[cfg(unix)]
    #[test]
    fn a_dangling_singleton_lock_symlink_counts_as_in_use() {
        let dir = std::env::temp_dir().join(format!("chrome-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!profile_in_use(&dir));
        std::os::unix::fs::symlink("myhost-12345", dir.join("SingletonLock")).unwrap();
        assert!(!dir.join("SingletonLock").exists(), "exists() follows the link and says no");
        assert!(profile_in_use(&dir), "the link itself is the signal");
    }

    #[test]
    fn tilde_expands_to_home() {
        assert_eq!(expand_home("~/.axiom-bot/chrome-profile", "/Users/me"), "/Users/me/.axiom-bot/chrome-profile");
        assert_eq!(expand_home("/abs/path", "/Users/me"), "/abs/path");
    }
}
