//! The Google session in flowtap's profile: check it, import it from another browser, or
//! let the owner sign in once.
//!
//! Import reads the source cookie database read-only (a private copy), decrypts it with the
//! source browser's safe-storage key from the Secret Service, keeps only the cookies of the
//! Flow session domains (`.google.com`, `accounts.google.com`, `flow.google.com`,
//! `labs.google`) and sets them in flowtap's profile over CDP. The session is then verified
//! against Flow itself (app shell + balance read); a session Google rejects is rolled back
//! and the next source is tried. Cookie values are never printed, logged or written
//! anywhere but the browser profile.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::browser::{Browser, Visibility};
use crate::config::SessionSource;
use crate::cookies::{self, Cookie, Keys};
use crate::error::{Error, Result};
use crate::flow::Flow;
use crate::keystore;

/// The session as flowtap sees it.
#[derive(Debug, Clone, Serialize)]
pub struct SessionStatus {
    pub signed_in: bool,
    pub origin: String,
    pub credits: Option<u32>,
    pub build_label: Option<String>,
    pub source: Option<String>,
    pub upload_terms_accepted: bool,
    pub profile_dir: PathBuf,
    pub detail: Option<String>,
}

/// One attempt in `session ensure`.
#[derive(Debug, Clone, Serialize)]
pub struct SourceAttempt {
    pub source: SessionSource,
    pub ok: bool,
    pub detail: String,
}

impl Flow {
    /// Check the session in flowtap's profile (free reads only).
    pub async fn session_status(&self) -> Result<SessionStatus> {
        let mut status = SessionStatus {
            signed_in: false,
            origin: self.cfg.flow.origin.clone(),
            credits: None,
            build_label: None,
            source: self.ledger.setting("session_source")?,
            upload_terms_accepted: self.upload_terms_accepted()?,
            profile_dir: self.cfg.browser.profile_dir.clone(),
            detail: None,
        };
        match self.verify().await {
            Ok((credits, bl)) => {
                status.signed_in = true;
                status.credits = Some(credits);
                status.build_label = bl;
            }
            Err(e) => status.detail = Some(crate::redact::redact(&e.to_string())),
        }
        Ok(status)
    }

    /// Shell tokens and a balance read: the session works for Flow.
    async fn verify(&self) -> Result<(u32, Option<String>)> {
        let bl = {
            let mut guard = self.live().await?;
            let live = guard
                .as_mut()
                .ok_or_else(|| Error::Browser("no browser".into()))?;
            live.tokens = None;
            let t = self.fetch_shell_rotating(live).await?;
            let bl = t.bl.clone();
            live.tokens = Some(t);
            bl
        };
        let credits = self.credits().await?;
        Ok((credits.credits, bl))
    }

    /// Make sure a working session exists, trying the configured sources in order.
    /// `interactive` allows the visible sign-in window (source `login`).
    pub async fn session_ensure(
        &self,
        interactive: bool,
    ) -> Result<(SessionStatus, Vec<SourceAttempt>)> {
        let mut attempts = Vec::new();
        if self.verify().await.is_ok() {
            return Ok((self.session_status().await?, attempts));
        }
        for source in self.cfg.session.sources.clone() {
            let res = match source {
                SessionSource::Login if !interactive => {
                    attempts.push(SourceAttempt {
                        source,
                        ok: false,
                        detail: "skipped: needs a human (run `flowtap session login`)".into(),
                    });
                    continue;
                }
                SessionSource::Login => self.session_login().await.map(|_| ()),
                other => self.session_import(other).await.map(|_| ()),
            };
            match res {
                Ok(()) => {
                    attempts.push(SourceAttempt {
                        source,
                        ok: true,
                        detail: "Flow accepted the session".into(),
                    });
                    return Ok((self.session_status().await?, attempts));
                }
                Err(e) => attempts.push(SourceAttempt {
                    source,
                    ok: false,
                    detail: crate::redact::redact(&e.to_string()),
                }),
            }
        }
        let summary = attempts
            .iter()
            .map(|a| format!("{:?}: {}", a.source, a.detail))
            .collect::<Vec<_>>()
            .join("; ");
        Err(Error::NoSession(format!(
            "no source gave a working Flow session ({summary}); the owner runs `flowtap session login`"
        )))
    }

    /// Import the session from one browser source, verify it, roll back if Flow rejects it.
    pub async fn session_import(&self, source: SessionSource) -> Result<SessionStatus> {
        let imported = match source {
            SessionSource::T3code => {
                read_t3code(
                    &self.cfg.session.t3code_dir,
                    &self.cfg.session.t3code_keyring_application,
                )
                .await?
            }
            SessionSource::Brave => {
                let db = self.cfg.session.brave_profile_dir.join("Cookies");
                read_chromium(&db, &self.cfg.session.brave_keyring_application).await?
            }
            SessionSource::Login => {
                return Err(Error::InvalidInput(
                    "`login` is not an import source; use `flowtap session login`".into(),
                ));
            }
        };
        let now = cookies::now_unix();
        if !cookies::has_google_signin(&imported, now) {
            return Err(Error::NoSession(format!(
                "{source:?}: no unexpired Google sign-in cookies"
            )));
        }
        // Keep what flowtap's profile had, to restore it if the import fails.
        let previous: Vec<Cookie> = {
            let guard = self.live().await?;
            let live = guard
                .as_ref()
                .ok_or_else(|| Error::Browser("no browser".into()))?;
            live.browser
                .cookies()
                .await?
                .into_iter()
                .filter(|c| cookies::is_flow_session_domain(&c.host_key))
                .collect()
        };
        self.replace_cookies(&imported).await?;
        match self.verify().await {
            Ok(_) => {
                self.ledger
                    .set_setting("session_source", &format!("{source:?}").to_lowercase())?;
                // Load Flow once in the browser so it settles the session (rotates cookies).
                {
                    let mut guard = self.live().await?;
                    if let Some(live) = guard.as_mut() {
                        let _ = live
                            .page
                            .goto(
                                &format!("{}/", self.cfg.flow.origin),
                                Duration::from_secs(45),
                            )
                            .await;
                    }
                }
                self.session_status().await
            }
            Err(e) => {
                let _ = self.replace_cookies(&previous).await;
                Err(Error::NoSession(format!(
                    "{source:?}: Flow did not accept the imported session ({})",
                    crate::redact::redact(&e.to_string())
                )))
            }
        }
    }

    async fn replace_cookies(&self, list: &[Cookie]) -> Result<()> {
        let mut guard = self.live().await?;
        let live = guard
            .as_mut()
            .ok_or_else(|| Error::Browser("no browser".into()))?;
        live.browser.clear_flow_cookies().await?;
        let keep: Vec<Cookie> = list
            .iter()
            .filter(|c| cookies::is_flow_session_domain(&c.host_key))
            .cloned()
            .collect();
        if !keep.is_empty() {
            live.browser.set_cookies(&keep).await?;
        }
        live.tokens = None;
        Ok(())
    }

    /// Open a visible window on Google's sign-in page and wait for the owner to sign in.
    pub async fn session_login(&self) -> Result<SessionStatus> {
        self.close().await;
        let browser = Browser::launch(&self.cfg.browser, Visibility::Visible).await?;
        let page = browser.new_page().await?;
        let next =
            url::form_urlencoded::byte_serialize(format!("{}/", self.cfg.flow.origin).as_bytes())
                .collect::<String>();
        page.goto(
            &format!("https://accounts.google.com/ServiceLogin?continue={next}"),
            Duration::from_secs(60),
        )
        .await?;
        eprintln!(
            "flowtap: sign in to Google in the browser window that just opened (waiting up to {} s)",
            self.cfg.session.login_timeout_s
        );
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.cfg.session.login_timeout_s);
        let mut ok = false;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(3)).await;
            if browser.cdp().is_closed() {
                break;
            }
            let all = browser.cookies().await.unwrap_or_default();
            if !cookies::has_google_signin(&all, cookies::now_unix()) {
                continue;
            }
            let url = page.url().await.unwrap_or_default();
            if url.starts_with(&self.cfg.flow.origin) && !url.contains("/about") {
                ok = true;
                break;
            }
            if !url.contains("accounts.google.com") && !url.starts_with(&self.cfg.flow.origin) {
                let _ = page
                    .goto(
                        &format!("{}/", self.cfg.flow.origin),
                        Duration::from_secs(45),
                    )
                    .await;
            }
        }
        page.close().await;
        browser.close().await;
        if !ok {
            return Err(Error::NeedsOwner(
                "the sign-in was not completed in the browser window".into(),
            ));
        }
        self.ledger.set_setting("session_source", "login")?;
        let status = self.session_status().await?;
        if !status.signed_in {
            return Err(Error::NoSession(
                status
                    .detail
                    .unwrap_or_else(|| "Flow rejected the session".into()),
            ));
        }
        Ok(status)
    }

    /// Health check: browser, headless identity, session, balance, catalog, reCAPTCHA mint,
    /// request shapes, ledger. Spends nothing (a minted token is never sent).
    pub async fn doctor(&self) -> Result<serde_json::Value> {
        use serde_json::json;
        let mut out = serde_json::Map::new();
        out.insert("browser".into(), json!(self.cfg.browser.executable));
        out.insert("profile_dir".into(), json!(self.cfg.browser.profile_dir));
        out.insert("ledger".into(), json!(self.cfg.ledger_path()));
        let status = self.session_status().await?;
        out.insert("session".into(), serde_json::to_value(&status)?);
        out.insert("tier".into(), json!(self.tier().await));
        out.insert(
            "catalog_keys".into(),
            json!(
                self.catalog()
                    .await
                    .map(|f| f.iter().map(|x| x.usages.len()).sum::<usize>())
                    .ok()
            ),
        );
        // A project page carries Flow's reCAPTCHA script (the home page does not).
        let project = match self
            .cfg
            .flow
            .default_project
            .clone()
            .or(self.ledger.setting("default_project")?)
        {
            Some(p) => Some(p),
            None if status.signed_in => self.projects().await.ok().and_then(|p| {
                p.into_iter()
                    .map(|x| x.id)
                    .find(|id| crate::wire::is_uuid(id))
            }),
            None => None,
        };
        {
            let mut guard = self.live().await?;
            let live = guard
                .as_mut()
                .ok_or_else(|| Error::Browser("no browser".into()))?;
            if let (true, Some(p)) = (status.signed_in, project) {
                let landed = live
                    .page
                    .goto(
                        &format!("{}/project/{p}", self.cfg.flow.origin),
                        Duration::from_secs(45),
                    )
                    .await?;
                out.insert(
                    "landed_on_project".into(),
                    json!(landed.contains("/project/")),
                );
                let mint = live
                    .page
                    .mint("VIDEO_GENERATION", Duration::from_secs(20))
                    .await;
                out.insert(
                    "recaptcha_mint".into(),
                    json!(match &mint {
                        Ok(t) => format!("ok ({} chars, not sent)", t.expose().len()),
                        Err(e) => e.to_string(),
                    }),
                );
            }
            let ident = live
                .page
                .eval("({ua: navigator.userAgent, brands: (navigator.userAgentData && navigator.userAgentData.brands || []).map(b => b.brand), webdriver: navigator.webdriver})")
                .await?;
            out.insert("page_identity".into(), ident);
        }
        let mut shapes = Vec::new();
        for (mode, model) in [
            (crate::models::Mode::Edit, crate::models::Model::Omni12Flash),
            (crate::models::Mode::T2v, crate::models::Model::Omni12Flash),
            (crate::models::Mode::I2v, crate::models::Model::Omni12Flash),
            (crate::models::Mode::R2v, crate::models::Model::Omni12Flash),
            (crate::models::Mode::T2v, crate::models::Model::Veo31Lite),
            (crate::models::Mode::I2v, crate::models::Model::Veo31Lite),
            (crate::models::Mode::R2v, crate::models::Model::Veo31Lite),
        ] {
            let origin = crate::template::resolve(&self.cfg.templates_dir(), mode, model)
                .map(|t| json!(t.origin))
                .unwrap_or(json!("none (capture needed)"));
            shapes.push(json!({ "mode": mode, "model": model, "shape": origin }));
        }
        out.insert("request_shapes".into(), json!(shapes));
        out.insert("spent_today".into(), json!(self.ledger.spent_today()?));
        out.insert("pending_jobs".into(), json!(self.ledger.pending()?.len()));
        Ok(serde_json::Value::Object(out))
    }

    /// The owner's one-time acceptance of Flow's upload terms ("I hold the rights to the
    /// media I upload"). Only the owner may run this: it records their statement in the
    /// ledger and in Flow's own key in flowtap's profile.
    pub async fn accept_upload_terms(&self, owner_confirmed: bool) -> Result<()> {
        if !owner_confirmed {
            return Err(Error::NeedsOwner(
                "the account owner must confirm they hold the rights to what flowtap uploads (pass --i-own-the-rights)".into(),
            ));
        }
        let mut guard = self.live().await?;
        let live = guard
            .as_mut()
            .ok_or_else(|| Error::Browser("no browser".into()))?;
        let landed = live
            .page
            .goto(
                &format!("{}/", self.cfg.flow.origin),
                Duration::from_secs(45),
            )
            .await?;
        if !landed.starts_with(&self.cfg.flow.origin) || landed.contains("/about") {
            return Err(Error::SessionExpired(
                "Flow's page did not open signed in".into(),
            ));
        }
        live.page
            .local_storage_set(crate::ui::VIDEO_CONSENT_KEY, "true")
            .await?;
        live.page
            .goto(
                &format!("{}/", self.cfg.flow.origin),
                Duration::from_secs(45),
            )
            .await?;
        if live
            .page
            .local_storage_get(crate::ui::VIDEO_CONSENT_KEY)
            .await?
            .as_deref()
            != Some("true")
        {
            return Err(Error::Ui(
                "Flow did not keep the upload acceptance across a reload".into(),
            ));
        }
        drop(guard);
        self.ledger
            .set_setting("upload_terms_accepted_at", &crate::ledger::now_rfc3339())?;
        Ok(())
    }
}

/// Read and decrypt the Flow-session cookies of a Chromium cookie DB.
pub async fn read_chromium(db: &Path, keyring_application: &str) -> Result<Vec<Cookie>> {
    let password = keystore::chromium_safe_storage_password(keyring_application).await?;
    let keys = Keys::new(password.as_ref());
    let (list, failed) = cookies::read_flow_cookies(db, &keys)?;
    if list.is_empty() && failed > 0 {
        return Err(Error::CookieStore(format!(
            "{failed} cookies could not be decrypted (wrong safe-storage key?)"
        )));
    }
    Ok(list)
}

/// T3 Code: the partition (or top-level store) that holds a Google sign-in; the most recent
/// sign-in wins when several do.
pub async fn read_t3code(t3_dir: &Path, keyring_application: &str) -> Result<Vec<Cookie>> {
    let dbs = cookies::t3code_cookie_dbs(t3_dir);
    if dbs.is_empty() {
        return Err(Error::CookieStore(format!(
            "no T3 Code cookie stores under {}",
            t3_dir.display()
        )));
    }
    let password = keystore::chromium_safe_storage_password(keyring_application)
        .await
        .ok()
        .flatten();
    let keys = Keys::new(password.as_ref());
    let now = cookies::now_unix();
    let mut best: Option<(i64, Vec<Cookie>)> = None;
    for db in dbs {
        let Ok((list, _)) = cookies::read_flow_cookies(&db, &keys) else {
            continue;
        };
        if !cookies::has_google_signin(&list, now) {
            continue;
        }
        let score = list
            .iter()
            .filter(|c| c.name.ends_with("PSIDTS"))
            .filter_map(|c| c.expires)
            .max()
            .unwrap_or(0);
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, list));
        }
    }
    best.map(|(_, l)| l)
        .ok_or_else(|| Error::NoSession("the T3 Code browser holds no Google sign-in (sign in once in T3 Code's browser, or use another source)".into()))
}
