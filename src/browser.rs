//! flowtap's browser: a Chromium-based browser (Brave by default) on flowtap's own profile,
//! driven over CDP. Headless unless a human must act.
//!
//! The browser holds the signed-in session and mints reCAPTCHA Enterprise tokens; it also
//! runs the few UI steps that have no direct request (video upload, request capture).
//! One flowtap process owns a profile at a time (an advisory lock next to the profile).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};

use crate::cdp::{Cdp, evaluate_result};
use crate::config::BrowserConfig;
use crate::cookies::{Cookie, SameSite};
use crate::error::{Error, Result};
use crate::redact::Secret;

/// Whether the window is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Headless,
    Visible,
}

/// A running browser on flowtap's profile.
pub struct Browser {
    cdp: Cdp,
    child: Option<tokio::process::Child>,
    _lock: std::fs::File,
    visibility: Visibility,
    user_agent: String,
    major: String,
}

impl std::fmt::Debug for Browser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Browser")
            .field("visibility", &self.visibility)
            .field("owned", &self.child.is_some())
            .finish_non_exhaustive()
    }
}

/// One page (tab) attached in flat mode.
#[derive(Debug, Clone)]
pub struct Page {
    cdp: Cdp,
    pub session_id: String,
    pub target_id: String,
}

const LOCK_WAIT: Duration = Duration::from_secs(120);

fn lock_profile(profile_dir: &Path) -> Result<std::fs::File> {
    std::fs::create_dir_all(profile_dir)?;
    let path = profile_dir.with_extension("lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    let start = std::time::Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(_) if start.elapsed() < LOCK_WAIT => std::thread::sleep(Duration::from_millis(250)),
            Err(_) => {
                return Err(Error::Busy(format!(
                    "another flowtap process holds the browser profile ({})",
                    profile_dir.display()
                )));
            }
        }
    }
}

async fn read_active_port(profile_dir: &Path) -> Option<(u16, String)> {
    let text = tokio::fs::read_to_string(profile_dir.join("DevToolsActivePort"))
        .await
        .ok()?;
    let mut lines = text.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim().to_string();
    Some((port, path))
}

async fn endpoint_alive(port: u16) -> bool {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .no_proxy()
        .build();
    let Ok(client) = client else { return false };
    client
        .get(format!("http://127.0.0.1:{port}/json/version"))
        .send()
        .await
        .is_ok()
}

impl Browser {
    /// Start (or attach to a leftover instance on) flowtap's profile.
    pub async fn launch(cfg: &BrowserConfig, visibility: Visibility) -> Result<Self> {
        let profile_dir = cfg.profile_dir.clone();
        let lock = tokio::task::spawn_blocking({
            let p = profile_dir.clone();
            move || lock_profile(&p)
        })
        .await
        .map_err(|e| Error::Browser(format!("lock task: {e}")))??;

        // A browser left running on this profile (a crashed flowtap): attach instead of launching.
        if let Some((port, path)) = read_active_port(&profile_dir).await
            && endpoint_alive(port).await
        {
            let cdp = Cdp::connect(&format!("ws://127.0.0.1:{port}{path}")).await?;
            return Self::finish(cdp, None, lock, visibility).await;
        }
        let _ = tokio::fs::remove_file(profile_dir.join("DevToolsActivePort")).await;

        if !cfg.executable.exists() {
            return Err(Error::Config(format!(
                "browser not found at {}",
                cfg.executable.display()
            )));
        }
        let mut cmd = tokio::process::Command::new(&cfg.executable);
        cmd.arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg("--remote-debugging-port=0")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-sync")
            .arg("--hide-crash-restore-bubble")
            // Without this Chromium sets navigator.webdriver under remote debugging.
            .arg("--disable-blink-features=AutomationControlled")
            .arg("--lang=en-US")
            .arg("--window-size=1280,900")
            .arg(format!("--password-store={}", cfg.password_store));
        if visibility == Visibility::Headless {
            cmd.arg("--headless=new");
        }
        cmd.args(&cfg.extra_args)
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            Error::Browser(format!("cannot start {}: {e}", cfg.executable.display()))
        })?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(cfg.launch_timeout_s);
        let (port, path) = loop {
            if let Some(found) = read_active_port(&profile_dir).await {
                break found;
            }
            if let Ok(Some(status)) = child.try_wait() {
                return Err(Error::Browser(format!(
                    "browser exited ({status}) before opening DevTools; is another browser using {}?",
                    profile_dir.display()
                )));
            }
            if tokio::time::Instant::now() > deadline {
                return Err(Error::Browser(
                    "browser did not open its DevTools port in time".into(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let cdp = Cdp::connect(&format!("ws://127.0.0.1:{port}{path}")).await?;
        Self::finish(cdp, Some(child), lock, visibility).await
    }

    async fn finish(
        cdp: Cdp,
        child: Option<tokio::process::Child>,
        lock: std::fs::File,
        visibility: Visibility,
    ) -> Result<Self> {
        let version = cdp.call("Browser.getVersion", json!({}), None).await?;
        let product = version
            .get("product")
            .and_then(Value::as_str)
            .unwrap_or("Chrome/0");
        let major = product
            .split('/')
            .nth(1)
            .and_then(|v| v.split('.').next())
            .unwrap_or("0")
            .to_string();
        // A reduced desktop UA, as a regular (non-headless) browser sends it.
        let user_agent = format!(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
        );
        Ok(Browser {
            cdp,
            child,
            _lock: lock,
            visibility,
            user_agent,
            major,
        })
    }

    /// The CDP connection.
    #[must_use]
    pub fn cdp(&self) -> &Cdp {
        &self.cdp
    }

    /// Headless or visible.
    #[must_use]
    pub fn visibility(&self) -> Visibility {
        self.visibility
    }

    /// The user agent flowtap's pages and HTTP calls present.
    #[must_use]
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// The browser's major version.
    #[must_use]
    pub fn major_version(&self) -> &str {
        &self.major
    }

    /// Open a new page and attach to it.
    pub async fn new_page(&self) -> Result<Page> {
        let created = self
            .cdp
            .call("Target.createTarget", json!({ "url": "about:blank" }), None)
            .await?;
        let target_id = created
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Browser("createTarget returned no targetId".into()))?
            .to_string();
        let attached = self
            .cdp
            .call(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
                None,
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::Browser("attachToTarget returned no sessionId".into()))?
            .to_string();
        let page = Page {
            cdp: self.cdp.clone(),
            session_id,
            target_id,
        };
        page.call("Page.enable", json!({})).await?;
        if self.visibility == Visibility::Headless {
            // Headless Chromium names itself in the UA and client hints; present a desktop browser.
            let meta = json!({
                "brands": [
                    {"brand": "Chromium", "version": self.major},
                    {"brand": "Brave", "version": self.major},
                    {"brand": "Not_A Brand", "version": "24"}
                ],
                "fullVersion": format!("{}.0.0.0", self.major),
                "platform": "Linux",
                "platformVersion": "",
                "architecture": "x86",
                "model": "",
                "mobile": false
            });
            page.call(
                "Emulation.setUserAgentOverride",
                json!({ "userAgent": self.user_agent, "acceptLanguage": "en-US,en;q=0.9", "platform": "Linux x86_64", "userAgentMetadata": meta }),
            )
            .await?;
        }
        Ok(page)
    }

    /// Every cookie in the profile (browser-wide), values wrapped as secrets.
    pub async fn cookies(&self) -> Result<Vec<Cookie>> {
        let res = self.cdp.call("Storage.getCookies", json!({}), None).await?;
        let list = res
            .get("cookies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(list.iter().filter_map(cookie_from_cdp).collect())
    }

    /// Replace the profile's cookies for the Flow session domains with `cookies`.
    pub async fn set_cookies(&self, cookies: &[Cookie]) -> Result<()> {
        let params: Vec<Value> = cookies.iter().map(cookie_to_cdp).collect();
        self.cdp
            .call("Storage.setCookies", json!({ "cookies": params }), None)
            .await?;
        Ok(())
    }

    /// Delete the profile's cookies on the Flow session domains.
    pub async fn clear_flow_cookies(&self) -> Result<()> {
        let existing = self.cookies().await?;
        let page = self.new_page().await?;
        for c in existing
            .iter()
            .filter(|c| crate::cookies::is_flow_session_domain(&c.host_key))
        {
            let mut p = json!({ "name": c.name, "path": c.path });
            if c.host_key.starts_with('.') {
                p["domain"] = json!(c.host_key);
            } else {
                p["url"] = json!(format!("https://{}{}", c.host_key, c.path));
            }
            page.call("Network.deleteCookies", p).await?;
        }
        page.close().await;
        Ok(())
    }

    /// Close the browser (only one flowtap launched; an attached leftover is closed too).
    pub async fn close(mut self) {
        let _ = self
            .cdp
            .call_timeout("Browser.close", json!({}), None, Duration::from_secs(5))
            .await;
        if let Some(mut child) = self.child.take() {
            match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
                Ok(_) => {}
                Err(_) => {
                    let _ = child.kill().await;
                }
            }
        }
    }
}

impl Page {
    /// Send a command on this page's session.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.cdp.call(method, params, Some(&self.session_id)).await
    }

    /// Send a command with a timeout.
    pub async fn call_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.cdp
            .call_timeout(method, params, Some(&self.session_id), timeout)
            .await
    }

    /// The CDP connection (for event subscriptions).
    #[must_use]
    pub fn cdp(&self) -> &Cdp {
        &self.cdp
    }

    /// Evaluate `expression` in the page's main world; awaits promises; returns by value.
    pub async fn eval(&self, expression: &str) -> Result<Value> {
        self.eval_timeout(expression, Duration::from_secs(60)).await
    }

    /// [`Page::eval`] with a timeout.
    pub async fn eval_timeout(&self, expression: &str, timeout: Duration) -> Result<Value> {
        let res = self
            .call_timeout(
                "Runtime.evaluate",
                json!({ "expression": expression, "awaitPromise": true, "returnByValue": true, "userGesture": true }),
                timeout,
            )
            .await?;
        evaluate_result(&res)
    }

    /// The page URL.
    pub async fn url(&self) -> Result<String> {
        Ok(self
            .eval("location.href")
            .await?
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    /// Navigate and wait until the document is loaded (or `timeout`).
    pub async fn goto(&self, url: &str, timeout: Duration) -> Result<String> {
        let res = self.call("Page.navigate", json!({ "url": url })).await?;
        if let Some(err) = res.get("errorText").and_then(Value::as_str) {
            return Err(Error::Browser(format!("navigation to {url} failed: {err}")));
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let state = self.eval("[document.readyState, location.href]").await;
            if let Ok(Value::Array(v)) = state
                && v.first().and_then(Value::as_str) == Some("complete")
            {
                return Ok(v
                    .get(1)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string());
            }
            if tokio::time::Instant::now() > deadline {
                return self.url().await;
            }
        }
    }

    /// Mint a reCAPTCHA Enterprise token for `action` on this (Flow) page.
    ///
    /// The site key is read from the page's `recaptcha/enterprise.js` script tag. Flow injects
    /// the script after load, so a missing script is retried for up to `budget`.
    pub async fn mint(&self, action: &str, budget: Duration) -> Result<Secret> {
        let action_json = serde_json::to_string(action)?;
        let script = format!(
            r#"(async () => {{
  const tag = [...document.querySelectorAll('script[src*="recaptcha/enterprise.js"]')]
    .map(s => (s.getAttribute('src') || '').match(/[?&]render=([^&]+)/)).find(Boolean);
  if (!tag) return {{ err: 'no_site_key' }};
  if (typeof grecaptcha === 'undefined' || !grecaptcha.enterprise) return {{ err: 'not_loaded' }};
  const key = decodeURIComponent(tag[1]);
  const token = await new Promise((resolve, reject) =>
    grecaptcha.enterprise.ready(() => grecaptcha.enterprise.execute(key, {{ action: {action_json} }}).then(resolve, reject)));
  return {{ token }};
}})()"#
        );
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            let out = self.eval_timeout(&script, Duration::from_secs(30)).await;
            match out {
                Ok(v) => {
                    if let Some(t) = v
                        .get("token")
                        .and_then(Value::as_str)
                        .filter(|t| !t.is_empty())
                    {
                        return Ok(Secret::new(t));
                    }
                    let err = v
                        .get("err")
                        .and_then(Value::as_str)
                        .unwrap_or("empty token")
                        .to_string();
                    if tokio::time::Instant::now() > deadline {
                        return Err(Error::Captcha {
                            detail: format!("could not mint a reCAPTCHA token ({err})"),
                            charged: crate::error::Charged::No,
                        });
                    }
                }
                Err(e) => {
                    if tokio::time::Instant::now() > deadline {
                        return Err(Error::Captcha {
                            detail: format!("reCAPTCHA mint failed: {e}"),
                            charged: crate::error::Charged::No,
                        });
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// `localStorage.getItem(key)` on the page's origin.
    pub async fn local_storage_get(&self, key: &str) -> Result<Option<String>> {
        let k = serde_json::to_string(key)?;
        let v = self.eval(&format!("localStorage.getItem({k})")).await?;
        Ok(v.as_str().map(str::to_string))
    }

    /// `localStorage.setItem(key, value)` on the page's origin.
    pub async fn local_storage_set(&self, key: &str, value: &str) -> Result<()> {
        let k = serde_json::to_string(key)?;
        let v = serde_json::to_string(value)?;
        self.eval(&format!("localStorage.setItem({k}, {v})"))
            .await?;
        Ok(())
    }

    /// POST `body` to a same-origin `path` with the page's own `fetch` (cookies included).
    pub async fn fetch_post(
        &self,
        path_and_query: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<(u16, String)> {
        let url = serde_json::to_string(path_and_query)?;
        let body = serde_json::to_string(body)?;
        let script = format!(
            r"(async () => {{
  const r = await fetch({url}, {{ method: 'POST', credentials: 'include', body: {body},
    headers: {{ 'content-type': 'application/x-www-form-urlencoded;charset=UTF-8', 'x-same-domain': '1' }} }});
  return [r.status, await r.text()];
}})()"
        );
        let v = self.eval_timeout(&script, timeout).await?;
        let status = v
            .get(0)
            .and_then(Value::as_u64)
            .and_then(|s| u16::try_from(s).ok())
            .unwrap_or(0);
        let text = v
            .get(1)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok((status, text))
    }

    /// Close this page.
    pub async fn close(&self) {
        let _ = self
            .cdp
            .call_timeout(
                "Target.closeTarget",
                json!({ "targetId": self.target_id }),
                None,
                Duration::from_secs(5),
            )
            .await;
    }
}

fn cookie_from_cdp(v: &Value) -> Option<Cookie> {
    let name = v.get("name")?.as_str()?.to_string();
    let value = v.get("value")?.as_str()?.to_string();
    let domain = v.get("domain")?.as_str()?.to_string();
    let expires = v
        .get("expires")
        .and_then(Value::as_f64)
        .filter(|e| *e > 0.0)
        // Cookie expiry in seconds since 1970: far inside i64; the fraction is dropped on purpose.
        .map(|e| {
            #[allow(clippy::cast_possible_truncation)]
            let secs = e.trunc() as i64;
            secs
        });
    let same_site = match v.get("sameSite").and_then(Value::as_str) {
        Some("Strict") => SameSite::Strict,
        Some("Lax") => SameSite::Lax,
        Some("None") => SameSite::None,
        _ => SameSite::Unspecified,
    };
    Some(Cookie {
        name,
        value: Secret::new(value),
        host_key: domain,
        path: v
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("/")
            .to_string(),
        expires,
        secure: v.get("secure").and_then(Value::as_bool).unwrap_or(false),
        http_only: v.get("httpOnly").and_then(Value::as_bool).unwrap_or(false),
        same_site,
    })
}

/// The CDP `CookieParam` for `c`. Host-only cookies are set by URL so they stay host-only.
#[must_use]
pub fn cookie_to_cdp(c: &Cookie) -> Value {
    let mut p = json!({
        "name": c.name,
        "value": c.value.expose(),
        "path": c.path,
        "secure": c.secure,
        "httpOnly": c.http_only,
    });
    if c.host_key.starts_with('.') {
        p["domain"] = json!(c.host_key);
    } else {
        p["url"] = json!(format!("https://{}{}", c.host_key, c.path));
    }
    if let Some(ss) = c.same_site.cdp() {
        p["sameSite"] = json!(ss);
    }
    if let Some(exp) = c.expires {
        p["expires"] = json!(exp);
    }
    p
}

/// Build the `Cookie` header a browser would send to `host`.
#[must_use]
pub fn cookie_header(cookies: &[Cookie], host: &str, now: i64) -> Option<Secret> {
    let mut pairs: Vec<&Cookie> = cookies
        .iter()
        .filter(|c| {
            crate::cookies::is_flow_session_domain(&c.host_key)
                && c.matches_host(host)
                && !c.is_expired(now)
        })
        .collect();
    // Longer paths first, as browsers order them.
    pairs.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
    if pairs.is_empty() {
        return None;
    }
    let header = pairs
        .iter()
        .map(|c| format!("{}={}", c.name, c.value.expose()))
        .collect::<Vec<_>>()
        .join("; ");
    Some(Secret::new(header))
}

/// Default profile dir helper for messages.
#[must_use]
pub fn describe_profile(p: &Path) -> PathBuf {
    p.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ck(name: &str, host: &str, path: &str) -> Cookie {
        Cookie {
            name: name.into(),
            value: Secret::new(format!("v-{name}")),
            host_key: host.into(),
            path: path.into(),
            expires: None,
            secure: true,
            http_only: true,
            same_site: SameSite::Lax,
        }
    }

    #[test]
    fn header_only_carries_matching_flow_cookies() {
        let cookies = vec![
            ck("SID", ".google.com", "/"),
            ck("OSID", "mail.google.com", "/"),
            ck("x", "accounts.google.com", "/"),
            ck("f", "flow.google.com", "/project"),
        ];
        let h = cookie_header(&cookies, "flow.google.com", 0).unwrap();
        assert_eq!(h.expose(), "f=v-f; SID=v-SID");
        assert!(cookie_header(&cookies, "example.com", 0).is_none());
    }

    #[test]
    fn cdp_params_keep_host_only_cookies_host_only() {
        let host_only = cookie_to_cdp(&ck("__Host-GAPS", "accounts.google.com", "/"));
        assert_eq!(host_only["url"], "https://accounts.google.com/");
        assert!(host_only.get("domain").is_none());
        let domain = cookie_to_cdp(&ck("SID", ".google.com", "/"));
        assert_eq!(domain["domain"], ".google.com");
        assert_eq!(domain["sameSite"], "Lax");
    }

    #[test]
    fn cdp_cookie_parse() {
        let v = json!({"name":"SID","value":"x","domain":".google.com","path":"/","expires":-1,"secure":true,"httpOnly":false,"sameSite":"None"});
        let c = cookie_from_cdp(&v).unwrap();
        assert_eq!(c.expires, None);
        assert_eq!(c.same_site, SameSite::None);
    }
}
