//! Live check of the DevTools plumbing against the installed Chrome.
//!
//! Ignored by default: it needs Chrome on this machine. Run with
//! `cargo test --test chrome_live -- --ignored`. It uses a throwaway headless
//! profile on its own port and fake cookies, so it never touches the bot's
//! real window or any real session.

use axiomtrade_rs::browser::chrome::{self, ChromeConfig};
use serde_json::json;
use std::time::Duration;

#[tokio::test]
#[ignore = "launches the installed Chrome headless"]
async fn reads_axiom_session_cookies_from_a_real_chrome() {
    let dir = std::env::temp_dir().join(format!("chrome-live-{}", uuid::Uuid::new_v4()));
    let cfg = ChromeConfig {
        binary: "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into(),
        user_data_dir: dir.clone(),
        profile_directory: "Default".into(),
        port: 9444,
    };
    let mut child = std::process::Command::new(&cfg.binary)
        .args(cfg.launch_args().into_iter().filter(|a| !a.starts_with("https://")))
        .args(["--headless=new", "about:blank"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("launch Chrome");

    let result = async {
        let ws = chrome::wait_for_port(cfg.port, 20).await.expect("debug port");
        assert!(chrome::profile_in_use(&dir), "a running Chrome holds SingletonLock");

        assert_eq!(chrome::read_session(&ws).await.unwrap(), None, "fresh profile: not signed in");

        // Plant fake session cookies the way axiom.trade's own responses would.
        let fake = |iat: i64| {
            use base64::Engine;
            let e = |s: String| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
            format!("{}.{}.sig", e(r#"{"alg":"HS256"}"#.into()), e(format!(r#"{{"iat":{iat},"exp":4102444800}}"#)))
        };
        chrome::cdp_call(
            &ws,
            "Storage.setCookies",
            json!({ "cookies": [
                { "name": "auth-access-token", "value": fake(1), "domain": ".axiom.trade", "path": "/", "secure": true, "httpOnly": true },
                { "name": "auth-refresh-token", "value": fake(1), "domain": ".axiom.trade", "path": "/", "secure": true, "httpOnly": true },
                { "name": "auth-access-token", "value": "OTHER-SITE", "domain": "example.com", "path": "/" },
            ]}),
        )
        .await
        .expect("set cookies");

        let s = chrome::read_session(&ws).await.unwrap().expect("HttpOnly cookies are visible over CDP");
        assert_eq!(s.access_token, fake(1));
        assert_eq!(s.refresh_token, fake(1));

        let ua = chrome::user_agent(cfg.port).await.expect("user agent");
        assert!(ua.contains("Chrome/"), "{ua}");
    }
    .await;

    let _ = child.kill();
    let _ = child.wait();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}
