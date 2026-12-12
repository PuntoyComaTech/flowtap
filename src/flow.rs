//! The Flow client: the library API `mintlined` links against.
//!
//! ```no_run
//! # async fn demo() -> flowtap::Result<()> {
//! let flow = flowtap::Flow::open(flowtap::Config::load(None)?).await?;
//! let credits = flow.credits().await?;
//! println!("{} credits", credits.credits);
//! let req = flowtap::GenRequest::edit("/clips/a.mp4", "same motion, a different person, a beach at dusk");
//! let plan = flow.plan(&req).await?; // price, caps, shape; spends nothing
//! let done = flow.generate(req).await?; // uploads, submits once, polls, downloads
//! # Ok(()) }
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, MutexGuard};

use crate::browser::{Browser, Page, Visibility, cookie_header};
use crate::config::{Config, WireTransport};
use crate::error::{Charged, Error, Result};
use crate::ledger::{Begin, Job, Ledger, NewJob, State, file_sha256, idempotency_key};
use crate::models::{self, Aspect, Mode, Model, Resolution, Scale};
use crate::payloads::{self, rpc};
use crate::redact::Secret;
use crate::template::{self, Origin, Vars};
use crate::wire::{self, Record, ShellTokens, SubmitOutcome};

/// The live browser and the session tokens read through it.
pub(crate) struct Live {
    pub browser: Browser,
    pub page: Page,
    pub tokens: Option<ShellTokens>,
    pub armed_project: Option<String>,
    pub last_mint: Option<Instant>,
}

/// The client.
pub struct Flow {
    pub(crate) cfg: Config,
    pub(crate) ledger: Arc<Ledger>,
    pub(crate) http: reqwest::Client,
    pub(crate) live: Mutex<Option<Live>>,
    catalog: Mutex<Option<(Instant, Vec<models::Family>)>>,
    reqid: AtomicU32,
}

impl std::fmt::Debug for Flow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Flow")
            .field("origin", &self.cfg.flow.origin)
            .finish_non_exhaustive()
    }
}

/// The account's balance.
#[derive(Debug, Clone, Serialize)]
pub struct Credits {
    pub credits: u32,
    /// When Flow refreshes the allowance (unix seconds), when reported.
    pub refresh_at: Option<i64>,
    /// The same instant as RFC 3339 (UTC), for people and dashboards.
    pub refresh_at_rfc3339: Option<String>,
    /// `nzlxg` slots 1-3: plan codes Flow sends with the balance (meaning unmeasured).
    pub plan_codes: Vec<Option<i64>>,
}

/// A Flow project.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectInfo {
    pub id: String,
    pub title: String,
}

/// One media item in a project.
#[derive(Debug, Clone, Serialize)]
pub struct MediaItem {
    pub media_id: String,
    pub workflow_id: String,
    /// Whether this record is the item's current version (an extended clip has several).
    pub current: bool,
    pub kind: &'static str,
    pub status: Option<i64>,
    pub model_key: Option<String>,
    pub aspect: Option<&'static str>,
    pub caption: Option<String>,
    pub created: Option<i64>,
    pub size_bytes: Option<u64>,
}

/// A generation request (all modes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenRequest {
    pub mode: Mode,
    /// Default: Omni 1.2 Flash.
    #[serde(default)]
    pub model: Option<Model>,
    pub prompt: String,
    /// Edit: the clip to edit (a local file or a Flow media id).
    #[serde(default)]
    pub source_video: Option<String>,
    /// i2v: the start frame (a local file or a Flow media id).
    #[serde(default)]
    pub start_image: Option<String>,
    /// r2v / edit: reference images (local files or Flow media ids).
    #[serde(default)]
    pub references: Vec<String>,
    /// Seconds (Omni 3-15). Must be empty for edit (it lasts as long as its source).
    #[serde(default)]
    pub duration_s: Option<u32>,
    #[serde(default)]
    pub aspect: Option<Aspect>,
    #[serde(default)]
    pub resolution: Option<Resolution>,
    #[serde(default)]
    pub project: Option<String>,
    /// Download the result (default true).
    #[serde(default = "yes")]
    pub download: bool,
    #[serde(default)]
    pub out: Option<PathBuf>,
    /// Caller's idempotency key; default: derived from the request.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Per-call cap for this call (default: config).
    #[serde(default)]
    pub max_credits: Option<u32>,
    /// Send a request shape that was never measured (see `template`).
    #[serde(default)]
    pub allow_unverified_shape: bool,
}

fn yes() -> bool {
    true
}

impl GenRequest {
    fn base(mode: Mode, prompt: &str) -> Self {
        GenRequest {
            mode,
            model: None,
            prompt: prompt.to_string(),
            source_video: None,
            start_image: None,
            references: vec![],
            duration_s: None,
            aspect: None,
            resolution: None,
            project: None,
            download: true,
            out: None,
            idempotency_key: None,
            max_credits: None,
            allow_unverified_shape: false,
        }
    }
    /// Edit `source` (file or media id) with `prompt`.
    #[must_use]
    pub fn edit(source: &str, prompt: &str) -> Self {
        GenRequest {
            source_video: Some(source.into()),
            ..Self::base(Mode::Edit, prompt)
        }
    }
    /// Text to video.
    #[must_use]
    pub fn t2v(prompt: &str, duration_s: u32) -> Self {
        GenRequest {
            duration_s: Some(duration_s),
            ..Self::base(Mode::T2v, prompt)
        }
    }
    /// Image to video.
    #[must_use]
    pub fn i2v(start_image: &str, prompt: &str, duration_s: u32) -> Self {
        GenRequest {
            start_image: Some(start_image.into()),
            duration_s: Some(duration_s),
            ..Self::base(Mode::I2v, prompt)
        }
    }
    /// Reference images to video.
    #[must_use]
    pub fn r2v(references: Vec<String>, prompt: &str, duration_s: u32) -> Self {
        GenRequest {
            references,
            duration_s: Some(duration_s),
            ..Self::base(Mode::R2v, prompt)
        }
    }
}

/// What a request would do, without doing it.
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub mode: Mode,
    pub model: Model,
    pub model_key: String,
    pub rpc: String,
    /// `None` when no shape is known (capture needed).
    pub shape: Option<Origin>,
    pub shape_note: String,
    pub aspect: &'static str,
    pub resolution: &'static str,
    pub duration_s: Option<u32>,
    pub quote_credits: u32,
    pub quote_source: String,
    pub balance: Option<u32>,
    pub per_call_cap: u32,
    pub spent_today: i64,
    pub per_day_cap: u32,
    pub project: Option<String>,
    pub uploads_needed: Vec<String>,
    pub idempotency_key: String,
    pub blocked_by: Vec<String>,
}

/// The outcome of a job.
#[derive(Debug, Clone, Serialize)]
pub struct JobResult {
    pub job_id: String,
    pub state: State,
    pub kind: String,
    pub project_id: Option<String>,
    pub workflow_id: Option<String>,
    pub media_id: Option<String>,
    pub output_path: Option<String>,
    pub quoted_credits: Option<u32>,
    pub charged_credits: Option<i64>,
    pub balance_after: Option<i64>,
    /// True when an earlier identical request was found (nothing new was sent).
    pub reused: bool,
}

impl JobResult {
    fn from_job(j: &Job, reused: bool) -> Self {
        JobResult {
            job_id: j.id.clone(),
            state: j.state,
            kind: j.kind.clone(),
            project_id: j.project_id.clone(),
            workflow_id: j.workflow_id.clone(),
            media_id: j.media_id.clone(),
            output_path: j.output_path.clone(),
            quoted_credits: j.quoted_credits,
            charged_credits: j.charged_credits,
            balance_after: j.balance_after,
            reused,
        }
    }
}

/// An upscale / export request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpscaleRequest {
    /// A flowtap job id or a Flow media id.
    pub source: String,
    pub scale: Scale,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub out: Option<PathBuf>,
}

/// An input that is a local file or a Flow media id.
#[derive(Debug, Clone)]
enum Input {
    File { path: PathBuf, sha: String },
    Media(String),
}

impl Input {
    fn parse(s: &str) -> Result<Self> {
        if wire::is_uuid(s) {
            return Ok(Input::Media(s.to_lowercase()));
        }
        let path = PathBuf::from(s);
        let sha = crate::ledger::path_sha256(&path)
            .map_err(|e| Error::InvalidInput(format!("{s}: {e}")))?;
        Ok(Input::File { path, sha })
    }
    fn key(&self) -> String {
        match self {
            Input::File { sha, .. } => format!("sha256:{sha}"),
            Input::Media(m) => format!("media:{m}"),
        }
    }
}

/// How long a fresh upload may take to process before an edit gives up (nothing sent).
pub const PROCESSING_TIMEOUT_S: u64 = 300;

const SESSION_HINT: &str =
    "run `flowtap session ensure` (imports a session) or `flowtap session login`";

impl Flow {
    /// Open the client. The browser starts on first use.
    pub async fn open(cfg: Config) -> Result<Self> {
        tokio::fs::create_dir_all(&cfg.data_dir).await?;
        let ledger = Arc::new(Ledger::open(&cfg.ledger_path())?);
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(180))
            .build()
            .map_err(|e| Error::Network {
                detail: format!("http client: {e}"),
                charged: Charged::No,
            })?;
        Ok(Flow {
            cfg,
            ledger,
            http,
            live: Mutex::new(None),
            catalog: Mutex::new(None),
            reqid: AtomicU32::new(100_000 + (std::process::id() % 9000)),
        })
    }

    /// The configuration.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The ledger.
    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// Close the browser (it restarts on the next call).
    pub async fn close(&self) {
        if let Some(live) = self.live.lock().await.take() {
            live.browser.close().await;
        }
    }

    pub(crate) async fn live(&self) -> Result<MutexGuard<'_, Option<Live>>> {
        let mut guard = self.live.lock().await;
        let stale = guard.as_ref().is_some_and(|l| l.browser.cdp().is_closed());
        if stale {
            *guard = None;
        }
        if guard.is_none() {
            let browser = Browser::launch(&self.cfg.browser, Visibility::Headless).await?;
            let page = browser.new_page().await?;
            *guard = Some(Live {
                browser,
                page,
                tokens: None,
                armed_project: None,
                last_mint: None,
            });
        }
        Ok(guard)
    }

    /// Restart the browser (after a refusal, a fresh process gets a fresh reCAPTCHA score).
    pub(crate) async fn relaunch(&self, visibility: Visibility) -> Result<()> {
        let mut guard = self.live.lock().await;
        if let Some(old) = guard.take() {
            old.browser.close().await;
        }
        let browser = Browser::launch(&self.cfg.browser, visibility).await?;
        let page = browser.new_page().await?;
        *guard = Some(Live {
            browser,
            page,
            tokens: None,
            armed_project: None,
            last_mint: None,
        });
        Ok(())
    }

    fn host(&self) -> String {
        url::Url::parse(&self.cfg.flow.origin)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| "flow.google.com".into())
    }

    pub(crate) async fn cookie_header(&self, live: &Live) -> Result<Secret> {
        let cookies = live.browser.cookies().await?;
        cookie_header(&cookies, &self.host(), crate::cookies::now_unix()).ok_or_else(|| {
            Error::NoSession(format!(
                "flowtap's profile holds no Google cookies; {SESSION_HINT}"
            ))
        })
    }

    /// GET the app shell and read the session tokens.
    /// [`Flow::fetch_shell`], but when Flow says signed out, load Flow once in the browser
    /// first (Chromium rotates the session cookies on a page load, as a person's browser
    /// would) and ask again before reporting the session expired.
    pub(crate) async fn fetch_shell_rotating(&self, live: &Live) -> Result<ShellTokens> {
        match self.fetch_shell(live).await {
            Err(Error::SessionExpired(first)) => {
                let landed = live
                    .page
                    .goto(
                        &format!("{}/", self.cfg.flow.origin),
                        Duration::from_secs(45),
                    )
                    .await?;
                if landed.contains("accounts.google.com") || landed.contains("/about") {
                    return Err(Error::SessionExpired(first));
                }
                tracing::info!("Flow's page loaded signed in; reading the session again");
                self.fetch_shell(live).await
            }
            other => other,
        }
    }

    pub(crate) async fn fetch_shell(&self, live: &Live) -> Result<ShellTokens> {
        let cookie = self.cookie_header(live).await?;
        let resp = self
            .http
            .get(format!("{}/", self.cfg.flow.origin))
            .header("cookie", cookie.expose())
            .header("user-agent", live.browser.user_agent())
            .header(
                "accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header("accept-language", "en-US,en;q=0.9")
            .header("upgrade-insecure-requests", "1")
            .header("sec-fetch-dest", "document")
            .header("sec-fetch-mode", "navigate")
            .header("sec-fetch-site", "none")
            .header("sec-fetch-user", "?1")
            .send()
            .await
            .map_err(|e| Error::Network {
                detail: format!("Flow shell: {}", crate::redact::redact(&e.to_string())),
                charged: Charged::No,
            })?;
        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            if loc.contains("labs.google") {
                return Err(Error::Unsupported(
                    "this account is served Flow on labs.google, not flow.google.com".into(),
                ));
            }
            if loc.contains("/about") {
                return Err(Error::SessionExpired(format!(
                    "Flow sent the session to its public /about page (Google may want the account to confirm it is you); {SESSION_HINT}"
                )));
            }
            return Err(Error::SessionExpired(format!(
                "Flow redirected to sign-in; {SESSION_HINT}"
            )));
        }
        if status == 401 || status == 403 {
            return Err(Error::SessionExpired(format!(
                "Flow answered HTTP {status}; {SESSION_HINT}"
            )));
        }
        if status == 429 {
            return Err(Error::RateLimited {
                detail: "Flow shell: HTTP 429".into(),
                retry_after_s: 60,
            });
        }
        let html = resp.text().await.map_err(|e| Error::Network {
            detail: format!("Flow shell body: {e}"),
            charged: Charged::No,
        })?;
        wire::shell_tokens(&html).ok_or_else(|| {
            Error::SessionExpired(format!("Flow's page is signed out; {SESSION_HINT}"))
        })
    }

    pub(crate) async fn tokens(&self, live: &mut Live) -> Result<ShellTokens> {
        if let Some(t) = &live.tokens {
            return Ok(t.clone());
        }
        let t = self.fetch_shell_rotating(live).await?;
        live.tokens = Some(t.clone());
        Ok(t)
    }

    /// Put the live page on a Flow page (a project page when `project` is given).
    pub(crate) async fn arm(&self, live: &mut Live, project: Option<&str>) -> Result<()> {
        let want = match project {
            Some(p) => format!("{}/project/{p}", self.cfg.flow.origin),
            None => format!("{}/", self.cfg.flow.origin),
        };
        let here = live.page.url().await.unwrap_or_default();
        let on_project = project.is_some_and(|p| here.contains(&format!("/project/{p}")));
        let on_origin = project.is_none() && here.starts_with(&self.cfg.flow.origin);
        // A page idle for ten minutes is re-armed (as Flow's own page would reload).
        let stale = live
            .last_mint
            .is_some_and(|t| t.elapsed() > Duration::from_secs(600));
        if !(on_project || on_origin) || stale {
            let landed = live.page.goto(&want, Duration::from_secs(45)).await?;
            if landed.contains("accounts.google.com") || landed.contains("/about") {
                return Err(Error::SessionExpired(format!(
                    "Flow's page landed on sign-in; {SESSION_HINT}"
                )));
            }
            if landed.contains("labs.google") {
                return Err(Error::Unsupported(
                    "this account is served Flow on labs.google, not flow.google.com".into(),
                ));
            }
            live.armed_project = project.map(str::to_string);
        }
        Ok(())
    }

    fn next_reqid(&self) -> u32 {
        self.reqid.fetch_add(100_000, Ordering::Relaxed) % 9_000_000 + 1000
    }

    /// Send one batchexecute call once. Returns HTTP status and body.
    pub(crate) async fn send(
        &self,
        live: &mut Live,
        rpcid: &str,
        payload: &Value,
        source_path: &str,
    ) -> Result<(u16, String)> {
        let tokens = self.tokens(live).await?;
        let body = wire::build_body(rpcid, payload, tokens.at.expose());
        let query = wire::build_query(rpcid, source_path, &tokens, self.next_reqid());
        match self.cfg.flow.transport {
            WireTransport::Page => {
                self.arm(live, None).await?;
                live.page
                    .fetch_post(
                        &format!("{}?{query}", wire::BATCHEXECUTE_PATH),
                        &body,
                        Duration::from_secs(180),
                    )
                    .await
            }
            WireTransport::Http => {
                let cookie = self.cookie_header(live).await?;
                let origin = &self.cfg.flow.origin;
                let resp = self
                    .http
                    .post(format!("{origin}{}?{query}", wire::BATCHEXECUTE_PATH))
                    .header("cookie", cookie.expose())
                    .header("user-agent", live.browser.user_agent())
                    .header(
                        "content-type",
                        "application/x-www-form-urlencoded;charset=UTF-8",
                    )
                    .header("accept", "*/*")
                    .header("accept-language", "en-US,en;q=0.9")
                    .header("x-same-domain", "1")
                    .header("origin", origin.as_str())
                    .header("referer", format!("{origin}{source_path}"))
                    .header("sec-fetch-site", "same-origin")
                    .header("sec-fetch-mode", "cors")
                    .header("sec-fetch-dest", "empty")
                    .body(body)
                    .send()
                    .await
                    .map_err(|e| {
                        let detail = format!("{rpcid}: {}", crate::redact::redact(&e.to_string()));
                        if e.is_connect() {
                            Error::Network {
                                detail,
                                charged: Charged::No,
                            }
                        } else {
                            Error::Network {
                                detail,
                                charged: Charged::Maybe,
                            }
                        }
                    })?;
                let status = resp.status().as_u16();
                let text = resp.text().await.map_err(|e| Error::Network {
                    detail: format!("{rpcid} body: {e}"),
                    charged: Charged::Maybe,
                })?;
                Ok((status, text))
            }
        }
    }

    /// A free read: send, refresh the session tokens once on 400/401, map error frames.
    pub(crate) async fn read(
        &self,
        rpcid: &str,
        payload: Value,
        source_path: &str,
    ) -> Result<(Value, String)> {
        let mut guard = self.live().await?;
        let live = guard
            .as_mut()
            .ok_or_else(|| Error::Browser("no browser".into()))?;
        let mut refreshed = false;
        loop {
            let (status, text) = match self.send(live, rpcid, &payload, source_path).await {
                Ok(v) => v,
                Err(Error::Network { detail, .. }) => {
                    return Err(Error::Network {
                        detail,
                        charged: Charged::No,
                    });
                }
                Err(e) => return Err(e),
            };
            if matches!(status, 400 | 401) && !refreshed {
                live.tokens = None;
                refreshed = true;
                continue;
            }
            if status == 401 || status == 403 {
                return Err(Error::SessionExpired(format!(
                    "{rpcid}: HTTP {status}; {SESSION_HINT}"
                )));
            }
            if status == 429 {
                return Err(Error::RateLimited {
                    detail: format!("{rpcid}: HTTP 429"),
                    retry_after_s: 60,
                });
            }
            if status != 200 {
                return Err(Error::Network {
                    detail: format!("{rpcid}: HTTP {status}"),
                    charged: Charged::No,
                });
            }
            if let Some(frame) = wire::frame_for(&text, rpcid) {
                return Ok((frame, text));
            }
            let errs: Vec<_> = wire::rpc_errors(&text)
                .into_iter()
                .filter(|e| e.rpcid == rpcid)
                .collect();
            if let Some(e) = errs.first() {
                if e.reasons.iter().any(|r| r == wire::UNUSUAL_ACTIVITY) {
                    return Err(Error::Captcha {
                        detail: format!("{rpcid} refused as unusual activity"),
                        charged: Charged::No,
                    });
                }
                return Err(match e.code {
                    Some(wire::code::RESOURCE_EXHAUSTED) => Error::RateLimited {
                        detail: format!("{rpcid}: RPC status 8"),
                        retry_after_s: 60,
                    },
                    Some(wire::code::NOT_FOUND) => {
                        Error::NotFound(format!("{rpcid}: Flow answered NOT_FOUND"))
                    }
                    Some(wire::code::UNAUTHENTICATED) => {
                        Error::SessionExpired(format!("{rpcid}: unauthenticated; {SESSION_HINT}"))
                    }
                    _ => Error::Rejected {
                        code: e.code,
                        reasons: e.reasons.clone(),
                        detail: format!("{rpcid} read failed"),
                        charged: Charged::No,
                    },
                });
            }
            if !refreshed {
                // A stale `at` can also come back as an empty envelope.
                live.tokens = None;
                refreshed = true;
                continue;
            }
            return Err(Error::WireFormat(format!("{rpcid}: no reply frame")));
        }
    }

    // ----- reads ---------------------------------------------------------------------

    /// One free read RPC, raw (debugging). Only read RPCs are allowed.
    pub async fn raw_read(&self, rpcid: &str, payload: Value, source_path: &str) -> Result<Value> {
        const READS: [&str; 7] = [
            rpc::CREDITS,
            rpc::CATALOG,
            rpc::PROJECTS,
            rpc::PROJECT_CONTENTS,
            rpc::PROJECT_READ,
            rpc::POLL,
            rpc::RESULT,
        ];
        if !READS.contains(&rpcid) {
            return Err(Error::InvalidInput(format!(
                "{rpcid} is not a free read ({})",
                READS.join(", ")
            )));
        }
        Ok(self.read(rpcid, payload, source_path).await?.0)
    }

    /// The credit balance (free).
    pub async fn credits(&self) -> Result<Credits> {
        let (frame, _) = self.read(rpc::CREDITS, json!([]), "/").await?;
        parse_credits(&frame)
    }

    /// The account's Flow tier: the configured one, else the third plan code `nzlxg` sends
    /// (1 on a free-credit account, 2 on a Pro account in the measurements so far; an
    /// inference, so a key Flow then refuses is an unbilled refusal).
    pub async fn tier(&self) -> Option<u8> {
        if let Some(t) = self.cfg.flow.tier {
            return Some(t);
        }
        let c = self.credits().await.ok()?;
        c.plan_codes
            .get(2)
            .copied()
            .flatten()
            .and_then(|t| u8::try_from(t).ok())
            .filter(|t| (1..=3).contains(t))
    }

    /// Flow's model catalog with prices (free; kept in memory for 10 minutes per `Flow`).
    pub async fn catalog(&self) -> Result<Vec<models::Family>> {
        {
            let c = self.catalog.lock().await;
            if let Some((at, fams)) = c.as_ref()
                && at.elapsed() < Duration::from_secs(600)
            {
                return Ok(fams.clone());
            }
        }
        let (frame, _) = self.read(rpc::CATALOG, json!([]), "/").await?;
        let fams = models::parse_catalog(&frame);
        if fams.is_empty() {
            return Err(Error::WireFormat(
                "HTrJv: no model families in the catalog".into(),
            ));
        }
        *self.catalog.lock().await = Some((Instant::now(), fams.clone()));
        Ok(fams)
    }

    /// Every project of the account (free).
    pub async fn projects(&self) -> Result<Vec<ProjectInfo>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..50 {
            let (frame, _) = self
                .read(
                    rpc::PROJECTS,
                    payloads::projects_page(token.as_deref()),
                    "/",
                )
                .await?;
            for row in frame.get(0).and_then(Value::as_array).into_iter().flatten() {
                if let Some(id) = row.get(0).and_then(Value::as_str) {
                    let title = wire::at(row, &[1, 0])
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    out.push(ProjectInfo {
                        id: id.to_string(),
                        title,
                    });
                }
            }
            token = frame
                .get(1)
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            if token.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// One project's media (free).
    pub async fn media(&self, project: &str) -> Result<Vec<MediaItem>> {
        check_uuid(project, "project id")?;
        let (frame, _) = self
            .read(
                rpc::PROJECT_CONTENTS,
                payloads::project_contents(project),
                &format!("/project/{project}"),
            )
            .await?;
        Ok(parse_media(&frame))
    }

    /// Create a project (free).
    pub async fn create_project(&self, title: &str) -> Result<ProjectInfo> {
        let title = title.trim();
        if title.is_empty() || title.len() > 200 {
            return Err(Error::InvalidInput(
                "project title must be 1-200 characters".into(),
            ));
        }
        let mut guard = self.live().await?;
        let live = guard
            .as_mut()
            .ok_or_else(|| Error::Browser("no browser".into()))?;
        let (status, text) = self
            .send(
                live,
                rpc::PROJECT_CREATE,
                &payloads::project_create(title),
                "/",
            )
            .await?;
        if status != 200 {
            return Err(Error::Indeterminate {
                detail: format!(
                    "project create answered HTTP {status}; list projects before creating again"
                ),
            });
        }
        let frame =
            wire::frame_for(&text, rpc::PROJECT_CREATE).ok_or_else(|| Error::Indeterminate {
                detail: "project create: no reply frame; list projects before creating again"
                    .into(),
            })?;
        let id = frame
            .get(0)
            .and_then(Value::as_str)
            .filter(|s| wire::is_uuid(s))
            .ok_or_else(|| Error::WireFormat("project create: no id".into()))?;
        let saved = wire::at(&frame, &[1, 0])
            .and_then(Value::as_str)
            .unwrap_or(title);
        Ok(ProjectInfo {
            id: id.to_string(),
            title: saved.to_string(),
        })
    }

    /// The project to work in: the argument, the config, the remembered one, or a new one.
    pub async fn ensure_project(&self, project: Option<&str>) -> Result<String> {
        if let Some(p) = project.or(self.cfg.flow.default_project.as_deref()) {
            check_uuid(p, "project id")?;
            return Ok(p.to_lowercase());
        }
        if let Some(p) = self.ledger.setting("default_project")? {
            return Ok(p);
        }
        let created = self.create_project(&self.cfg.flow.project_title).await?;
        self.ledger.set_setting("default_project", &created.id)?;
        Ok(created.id)
    }

    // ----- uploads -------------------------------------------------------------------

    /// Whether the owner recorded their acceptance of Flow's upload terms.
    pub fn upload_terms_accepted(&self) -> Result<bool> {
        Ok(self.ledger.setting("upload_terms_accepted_at")?.is_some())
    }

    pub(crate) fn require_upload_terms(&self) -> Result<()> {
        if self.upload_terms_accepted()? {
            return Ok(());
        }
        Err(Error::UploadTermsRequired(
            "uploading needs the account owner's one-time acceptance of Flow's upload terms; the owner runs \
             `flowtap session accept-upload-terms` (flowtap never accepts it on their behalf)"
                .into(),
        ))
    }

    /// Upload an image into `project` (free); cached per file and project.
    pub async fn upload_image(&self, path: &Path, project: &str) -> Result<String> {
        self.require_upload_terms()?;
        let bytes = tokio::fs::read(path).await?;
        let mime = payloads::image_mime(&bytes).ok_or_else(|| {
            Error::InvalidInput(format!("{}: not a JPEG, PNG, WebP or GIF", path.display()))
        })?;
        let sha = file_sha256(&bytes);
        if let Some((media, _)) = self.ledger.upload_lookup(&sha, project)? {
            return Ok(media);
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image")
            .to_string();
        let (a, b) = (payloads::client_id(), payloads::client_id());
        let mut guard = self.live().await?;
        let live = guard
            .as_mut()
            .ok_or_else(|| Error::Browser("no browser".into()))?;
        self.arm(live, Some(project)).await?;
        let token = live
            .page
            .mint("UPLOAD_IMAGE", Duration::from_secs(15))
            .await?;
        live.last_mint = Some(Instant::now());
        let payload =
            payloads::upload_image(project, token.expose(), &bytes, mime, &name, (&a, &b));
        let (status, text) = self
            .send(
                live,
                rpc::UPLOAD_IMAGE,
                &payload,
                &format!("/project/{project}"),
            )
            .await?;
        drop(guard);
        if status != 200 {
            return Err(Error::Indeterminate {
                detail: format!(
                    "image upload answered HTTP {status}; the image may be in the project"
                ),
            });
        }
        if let Some(e) = wire::rpc_errors(&text)
            .into_iter()
            .find(|e| e.rpcid == rpc::UPLOAD_IMAGE)
        {
            if e.reasons.iter().any(|r| r == wire::UNUSUAL_ACTIVITY) {
                return Err(Error::Captcha {
                    detail: "image upload refused as unusual activity".into(),
                    charged: Charged::No,
                });
            }
            return Err(Error::Rejected {
                code: e.code,
                reasons: e.reasons,
                detail: "Flow refused the image upload".into(),
                charged: Charged::No,
            });
        }
        let frame = wire::frame_for(&text, rpc::UPLOAD_IMAGE)
            .ok_or_else(|| Error::WireFormat("image upload: no reply frame".into()))?;
        let media = first_uuid(&frame)
            .ok_or_else(|| Error::WireFormat("image upload: no media id in the reply".into()))?;
        self.ledger
            .upload_store(&sha, project, "image", &media, None, &name)?;
        Ok(media)
    }

    /// Upload a video into `project` through Flow's own uploader (free); cached.
    pub async fn upload_video(
        &self,
        path: &Path,
        project: &str,
    ) -> Result<crate::ui::UploadedVideo> {
        self.require_upload_terms()?;
        let source = path.to_owned();
        let sha = tokio::task::spawn_blocking(move || crate::ledger::path_sha256(&source))
            .await
            .map_err(|e| Error::InvalidInput(e.to_string()))??;
        if let Some((media, Some(wf))) = self.ledger.upload_lookup(&sha, project)? {
            return Ok(crate::ui::UploadedVideo {
                media_id: media,
                workflow_id: wf,
            });
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !["mp4", "m4v", "mov", "3gp", "avi"].contains(&ext.as_str()) {
            return Err(Error::InvalidInput(format!(
                "{}: Flow takes mp4, m4v, mov, 3gp or avi",
                path.display()
            )));
        }
        let mut guard = self.live().await?;
        let live = guard
            .as_mut()
            .ok_or_else(|| Error::Browser("no browser".into()))?;
        self.arm(live, Some(project)).await?;
        let up = crate::ui::upload_video(&live.page, project, path).await?;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("video");
        self.ledger.upload_store(
            &sha,
            project,
            "video",
            &up.media_id,
            Some(&up.workflow_id),
            name,
        )?;
        Ok(up)
    }

    // ----- generation ----------------------------------------------------------------

    /// Plan a generation: shape, price, caps. Spends nothing and uploads nothing.
    pub async fn plan(&self, req: &GenRequest) -> Result<Plan> {
        let prepared = self.prepare(req).await?;
        let mut blocked = Vec::new();
        let balance = match self.credits().await {
            Ok(c) => Some(c.credits),
            Err(e) => {
                blocked.push(format!(
                    "the balance could not be read ({})",
                    crate::redact::redact(&e.to_string())
                ));
                None
            }
        };
        if prepared.catalog_error.is_some() {
            blocked.push(format!(
                "Flow's catalog could not be read, so the price is not confirmed: {}",
                prepared.quote_source
            ));
        }
        let (rpc_name, shape, shape_note) = match &prepared.template {
            Ok(t) => (t.rpc.clone(), Some(t.origin), t.note.clone()),
            Err(e) => (String::new(), None, e.to_string()),
        };
        match &prepared.template {
            Ok(t) if t.origin == Origin::Unverified && !req.allow_unverified_shape => blocked.push(format!(
                "the {} request shape is not measured ({}); capture it once with `flowtap capture` or pass --allow-unverified-shape",
                t.rpc, t.note
            )),
            Ok(_) => {}
            Err(e) => blocked.push(e.to_string()),
        }
        if prepared.quote > prepared.per_call_cap {
            blocked.push(format!(
                "quote {} > per-call cap {}",
                prepared.quote, prepared.per_call_cap
            ));
        }
        let spent = self.ledger.spent_today()?;
        if spent + i64::from(prepared.quote) > i64::from(self.cfg.spend.max_credits_per_day) {
            blocked.push(format!(
                "daily cap {} reached ({spent} spent or pending)",
                self.cfg.spend.max_credits_per_day
            ));
        }
        if let Some(b) = balance
            && b < prepared.quote
        {
            blocked.push(format!("balance {b} < quote {}", prepared.quote));
        }
        if !prepared.uploads.is_empty() && !self.upload_terms_accepted()? {
            blocked.push(
                "upload terms not accepted by the owner (`flowtap session accept-upload-terms`)"
                    .into(),
            );
        }
        Ok(Plan {
            mode: req.mode,
            model: prepared.model,
            model_key: prepared.key.clone(),
            rpc: rpc_name,
            shape,
            shape_note,
            aspect: prepared.aspect.as_str(),
            resolution: prepared.resolution.as_str(),
            duration_s: prepared.duration,
            quote_credits: prepared.quote,
            quote_source: prepared.quote_source.clone(),
            balance,
            per_call_cap: prepared.per_call_cap,
            spent_today: spent,
            per_day_cap: self.cfg.spend.max_credits_per_day,
            project: prepared.project.clone(),
            uploads_needed: prepared.uploads.clone(),
            idempotency_key: prepared.idem.clone(),
            blocked_by: blocked,
        })
    }

    // One linear sequence of steps with early returns; splitting it would scatter the
    // ledger state transitions it keeps in order.
    #[allow(clippy::too_many_lines)]
    async fn prepare(&self, req: &GenRequest) -> Result<Prepared> {
        let model = req.model.unwrap_or(Model::Omni12Flash);
        if req.prompt.trim().is_empty() {
            return Err(Error::InvalidInput("the prompt is empty".into()));
        }
        let resolution = match req.resolution {
            Some(r) => r,
            None if model == Model::Veo31Lite => Resolution::P720,
            None => self.cfg.defaults.resolution.parse()?,
        };
        let refs: Vec<Input> = req
            .references
            .iter()
            .map(|r| Input::parse(r))
            .collect::<Result<_>>()?;
        let cap = models::max_references(model, req.mode);
        if refs.len() > cap {
            return Err(Error::InvalidInput(format!(
                "{:?} {} takes at most {cap} reference images, {} given",
                model,
                req.mode.as_str(),
                refs.len()
            )));
        }
        let source = match (req.mode, &req.source_video) {
            (Mode::Edit, Some(s)) => Some(Input::parse(s)?),
            (Mode::Edit, None) => {
                return Err(Error::InvalidInput(
                    "edit needs a source video (a file or a Flow media id)".into(),
                ));
            }
            (_, Some(_)) => {
                return Err(Error::InvalidInput(
                    "a source video is only used by edit".into(),
                ));
            }
            _ => None,
        };
        let start = match (req.mode, &req.start_image) {
            (Mode::I2v, Some(s)) => Some(Input::parse(s)?),
            (Mode::I2v, None) => return Err(Error::InvalidInput("i2v needs a start image".into())),
            (_, Some(_)) => {
                return Err(Error::InvalidInput(
                    "a start image is only used by i2v".into(),
                ));
            }
            _ => None,
        };
        if req.mode == Mode::R2v && refs.is_empty() {
            return Err(Error::InvalidInput(
                "r2v needs at least one reference image".into(),
            ));
        }
        // Source clip facts: duration and aspect from a local file.
        let mut src_info = None;
        if let Some(Input::File { path, .. }) = &source {
            src_info = crate::mp4::read_file(path)?;
            if src_info.is_none() {
                return Err(Error::InvalidInput(format!(
                    "{}: not a readable mp4/mov",
                    path.display()
                )));
            }
        }
        let aspect = match req.aspect {
            Some(a) => a,
            None => match src_info {
                Some(i) if i.width > 0 && i.height > 0 => {
                    if i.width > i.height {
                        Aspect::Landscape
                    } else {
                        Aspect::Portrait
                    }
                }
                _ => self.cfg.defaults.aspect.parse()?,
            },
        };
        if req.mode == Mode::Edit && req.duration_s.is_some() {
            return Err(Error::InvalidInput(
                "an edit lasts as long as its source clip; drop the duration".into(),
            ));
        }
        let duration = match req.mode {
            Mode::Edit => src_info.map(|i| whole_seconds(i.duration_s)),
            _ if model == Model::Veo31Lite => None,
            _ => Some(
                req.duration_s
                    .ok_or_else(|| Error::InvalidInput("a duration (3-15 s) is needed".into()))?,
            ),
        };
        if req.mode == Mode::Edit
            && let Some(d) = duration
            && !(3..=15).contains(&d)
        {
            return Err(Error::InvalidInput(format!(
                "Omni 1.2 Flash edits clips of 3-15 s; the source is {d} s"
            )));
        }
        let tier = self.tier().await;
        let mut key = models::wire_key(
            model,
            req.mode,
            if req.mode == Mode::Edit {
                None
            } else {
                duration
            },
            resolution,
        )?;
        if req.mode == Mode::Edit && tier == Some(1) {
            // Flow's catalog offers the edit on tier 1 under its own key.
            key = key.replacen("macaron_cookie_edit", "macaron_cookie_edit_entry", 1);
        }
        let template = template::resolve(&self.cfg.templates_dir(), req.mode, model);

        // Price: Flow's catalog (when readable) and the per-second estimate; the higher wins.
        let estimate = models::estimate_credits(model, duration.unwrap_or(15), resolution);
        let mut catalog_error = None;
        let (quote, quote_source) = match self.catalog().await {
            Ok(fams) => match models::catalog_price(&fams, &key, tier)? {
                Some(p) if req.mode == Mode::Edit => (
                    p.max(estimate),
                    format!("catalog {p} / estimate {estimate}"),
                ),
                Some(p) => (p.max(estimate), format!("catalog {p}")),
                None => (estimate, "estimate (catalog lists no price)".into()),
            },
            Err(Error::Unsupported(m)) => return Err(Error::Unsupported(m)),
            Err(e) => {
                let source = format!(
                    "estimate only: catalog unreadable ({})",
                    crate::redact::redact(&e.to_string())
                );
                catalog_error = Some(e);
                (estimate, source)
            }
        };
        let per_call_cap = req
            .max_credits
            .unwrap_or(self.cfg.spend.max_credits_per_call);

        let mut uploads = Vec::new();
        for i in source.iter().chain(start.iter()).chain(refs.iter()) {
            if let Input::File { path, .. } = i {
                uploads.push(path.display().to_string());
            }
        }
        let project = req
            .project
            .clone()
            .or(self.cfg.flow.default_project.clone())
            .or(self.ledger.setting("default_project")?);
        let idem = req.idempotency_key.clone().unwrap_or_else(|| {
            idempotency_key(
                req.mode.as_str(),
                // Only an explicit project enters the key: the default project may be created
                // on the first run, and a retry must find the same job.
                &json!({
                    "key": key, "prompt": req.prompt, "aspect": aspect.as_str(), "project": req.project.as_deref().map(str::to_lowercase),
                    "source": source.as_ref().map(Input::key), "start": start.as_ref().map(Input::key),
                    "refs": refs.iter().map(Input::key).collect::<Vec<_>>(), "duration": duration,
                }),
            )
        });
        Ok(Prepared {
            catalog_error,
            model,
            resolution,
            aspect,
            duration,
            key,
            template,
            quote,
            quote_source,
            per_call_cap,
            uploads,
            project,
            idem,
            source,
            start,
            refs,
        })
    }

    /// Run a generation: plan, record, upload, submit once, poll, download.
    pub async fn generate(&self, req: GenRequest) -> Result<JobResult> {
        // An explicit key that already finished needs nothing else: no reads, no uploads.
        if let Some(key) = &req.idempotency_key
            && let Some(j) = self.ledger.by_key(key)?
            && j.state == State::Done
        {
            return self.reuse_done(j, req.download, req.out.as_deref()).await;
        }
        let mut p = self.prepare(&req).await?;
        // No spend without Flow's live price: the catalog's own error (session, network,
        // rate limit...) says why.
        if let Some(e) = p.catalog_error.take() {
            return Err(e);
        }
        let template = std::mem::replace(&mut p.template, Err(Error::Config("taken".into())))?;
        if template.origin == Origin::Unverified && !req.allow_unverified_shape {
            return Err(Error::UnverifiedShape {
                rpc: template.rpc.clone(),
                hint: format!(
                    "{}. Capture the shape once from Flow's UI (`flowtap capture --project <id>`, $0 with the default abort) \
                     or pass --allow-unverified-shape to send it anyway",
                    template.note
                ),
            });
        }
        let project = self.ensure_project(p.project.as_deref()).await?;
        let request_json = json!({
            "mode": req.mode, "model": p.model, "key": p.key, "prompt": req.prompt, "aspect": p.aspect.as_str(),
            "resolution": p.resolution.as_str(), "duration_s": p.duration, "source": req.source_video,
            "start_image": req.start_image, "references": req.references, "shape": template.origin,
        });
        // The generation slot first: a caller waiting for it holds no planned row.
        let slot = crate::slots::acquire(
            &self.cfg.locks_dir(),
            self.cfg.spend.concurrency,
            Duration::from_secs(1800),
        )
        .await?;
        let begin = self.ledger.begin(
            &NewJob {
                key: &p.idem,
                kind: req.mode.as_str(),
                project_id: Some(&project),
                model_key: Some(&p.key),
                request: &request_json,
                quote: Some(p.quote),
            },
            p.per_call_cap,
            self.cfg.spend.max_credits_per_day,
        )?;
        let job = match begin {
            Begin::AlreadyDone(j) => {
                drop(slot);
                return self.reuse_done(j, req.download, req.out.as_deref()).await;
            }
            Begin::AlreadySent(j) => {
                drop(slot);
                return self
                    .resume_job(&j.id, req.download, req.out.as_deref())
                    .await
                    .map(|mut r| {
                        r.reused = true;
                        r
                    });
            }
            Begin::Submit(j) => j,
        };
        let outcome = self.run_job(&job, &req, &p, &template, &project).await;
        drop(slot);
        match outcome {
            Ok(r) => Ok(r),
            Err(e) => {
                let current = self.ledger.get(&job.id).ok().flatten().map(|j| j.state);
                let state = state_after_error(&e, current);
                // Only while the row is still this call's (a lost claim means another call
                // owns it now).
                let noted = self.ledger.mark_claimed(&job, state, Some(&e));
                Err(keep_primary(e, noted))
            }
        }
    }

    /// A finished job found again: download it if its file is gone, copy it to `out` when
    /// another path is asked for. Never sends anything billed.
    async fn reuse_done(
        &self,
        mut j: Job,
        download: bool,
        out: Option<&Path>,
    ) -> Result<JobResult> {
        if download {
            let have = j.output_path.as_deref().map(PathBuf::from).filter(|p| {
                if j.kind == "gif" {
                    p.metadata().is_ok_and(|m| m.len() > 0)
                } else {
                    crate::mp4::read_file(p).ok().flatten().is_some()
                }
            });
            match (have, out) {
                (Some(src), Some(dst)) if src != dst => {
                    if let Some(dir) = dst.parent() {
                        tokio::fs::create_dir_all(dir).await?;
                    }
                    let tmp = dst.with_extension("part");
                    tokio::fs::copy(&src, &tmp).await?;
                    tokio::fs::rename(&tmp, dst).await?;
                    j.output_path = Some(dst.display().to_string());
                }
                (Some(_), _) => {}
                (None, _) => {
                    if j.kind == "gif" {
                        return Err(Error::NotFound("GIF missing, export it again".into()));
                    }
                    let (Some(wf), Some(project)) = (j.workflow_id.clone(), j.project_id.clone())
                    else {
                        return Err(Error::NotFound(
                            "cached video invalid and no workflow available".into(),
                        ));
                    };
                    {
                        let path = self.output_path(&j, out);
                        let saved = self.download_workflow(&wf, &project, &path, None).await?;
                        self.ledger
                            .set_output(&j.id, &saved.display().to_string())?;
                        j.output_path = Some(saved.display().to_string());
                    }
                }
            }
        }
        Ok(JobResult::from_job(&j, true))
    }

    async fn run_job(
        &self,
        job: &Job,
        req: &GenRequest,
        p: &Prepared,
        template: &template::Template,
        project: &str,
    ) -> Result<JobResult> {
        let balance = self.credits().await?;
        if balance.credits < p.quote {
            return Err(Error::InsufficientCredits {
                needed: Some(p.quote),
                balance: Some(balance.credits),
            });
        }
        // Inputs (free, cached).
        let mut vars = Vars {
            project: project.to_string(),
            prompt: req.prompt.clone(),
            model_key: p.key.clone(),
            aspect: p.aspect.slot(),
            duration: p.duration,
            ..Default::default()
        };
        if let Some(src) = &p.source {
            let (media, wf) = match src {
                Input::File { path, .. } => {
                    let up = self.upload_video(path, project).await?;
                    (up.media_id, up.workflow_id)
                }
                Input::Media(m) => {
                    let item = self.find_media(project, m).await?;
                    (item.media_id, item.workflow_id)
                }
            };
            self.ledger.event(&job.id, "source", Some(&media))?;
            // The span Flow's edit request carries is the length Flow lists for the clip,
            // which appears once Flow has processed it; an edit of a clip still processing
            // would not be an edit.
            vars.source_length = Some(self.wait_processed(project, &wf).await?);
            vars.source_media = Some(media);
            vars.source_workflow = Some(wf);
        }
        if let Some(start) = &p.start {
            let (media, crop) = match start {
                Input::File { path, .. } => {
                    let (w, h) = image_size(path)?;
                    (
                        self.upload_image(path, project).await?,
                        payloads::centred_crop(w, h, p.aspect.slot()),
                    )
                }
                Input::Media(m) => (m.clone(), json!([null, null, 1, 1])),
            };
            vars.start_media = Some(media);
            vars.crop = Some(crop);
        }
        for r in &p.refs {
            let id = match r {
                Input::File { path, .. } => self.upload_image(path, project).await?,
                Input::Media(m) => m.clone(),
            };
            vars.refs.push(id);
        }
        // The billed submit.
        let record = self
            .submit_billed(job, template, vars, Some(i64::from(balance.credits)))
            .await?;
        self.finish(job, project, &record, req.download, req.out.as_deref())
            .await
    }

    /// Mint, record, send once; retry once from a fresh browser on an unbilled WAF refusal.
    async fn submit_billed(
        &self,
        job: &Job,
        tpl: &template::Template,
        mut vars: Vars,
        balance: Option<i64>,
    ) -> Result<Record> {
        if !rpc::BILLED.contains(&tpl.rpc.as_str()) && tpl.rpc != rpc::EXPORT {
            return Err(Error::Config(format!(
                "refusing to send {}: not a known submit",
                tpl.rpc
            )));
        }
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut guard = self.live().await?;
            let live = guard
                .as_mut()
                .ok_or_else(|| Error::Browser("no browser".into()))?;
            self.arm(live, Some(&vars.project)).await?;
            let token = live.page.mint(&tpl.action, Duration::from_secs(15)).await?;
            live.last_mint = Some(Instant::now());
            vars.token = token.expose().to_string();
            let payload = tpl.render(&vars)?;
            vars.token.clear();
            let source_path = tpl.render_source_path(&vars);
            // Fresh session tokens for the billed call (a stale `at` would make its reply ambiguous).
            live.tokens = None;
            self.tokens(live).await?;
            // Durable BEFORE the request leaves the process.
            self.ledger.mark_submitting(job, balance)?;
            let sent = self.send(live, &tpl.rpc, &payload, &source_path).await;
            drop(payload);
            let (status, text) = sent.map_err(after_send)?;
            match wire::classify_submit(&tpl.rpc, status, &text) {
                Ok(SubmitOutcome::Accepted) => {
                    let record = wire::submitted_record(&text, &tpl.rpc)?;
                    self.ledger
                        .mark_running(&job.id, &record.workflow_id, &record.media_id)
                        .map_err(|e| accepted_unrecorded(&record.workflow_id, &e))?;
                    return Ok(record);
                }
                Ok(SubmitOutcome::Refused { code, reasons }) => {
                    live.tokens = None;
                    return Err(Error::Rejected {
                        code,
                        reasons,
                        detail: format!(
                            "Flow refused the {} request before accepting it (shape or input)",
                            tpl.rpc
                        ),
                        charged: Charged::No,
                    });
                }
                Ok(SubmitOutcome::Indeterminate { cause }) => {
                    return Err(Error::Indeterminate {
                        detail: format!(
                            "{}: {cause}; check `flowtap job status {}`",
                            tpl.rpc, job.id
                        ),
                    });
                }
                Err(Error::Captcha { detail, .. }) if attempt == 1 => {
                    self.ledger.event(&job.id, "captcha_retry", Some(&detail))?;
                    self.ledger.mark(&job.id, State::Planned, None)?;
                    drop(guard);
                    self.relaunch(Visibility::Headless).await?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn finish(
        &self,
        job: &Job,
        project: &str,
        record: &Record,
        download: bool,
        out: Option<&Path>,
    ) -> Result<JobResult> {
        let done = self.poll(&record.workflow_id, project).await?;
        let mut output = None;
        if download {
            let path = self.output_path(job, out);
            let saved = self
                .download_workflow(&done.workflow_id, project, &path, done.size_bytes)
                .await?;
            output = Some(saved.display().to_string());
        }
        let after = self.credits().await.ok().map(|c| i64::from(c.credits));
        // Flow finished the job: a ledger that cannot record it must not make it look unbilled.
        let unrecorded = |e: &Error| accepted_unrecorded(&record.workflow_id, e);
        self.ledger
            .mark_done(&job.id, output.as_deref(), after)
            .map_err(|e| unrecorded(&e))?;
        let j = self
            .ledger
            .get(&job.id)
            .map_err(|e| unrecorded(&e))?
            .ok_or_else(|| unrecorded(&Error::Ledger("job vanished".into())))?;
        Ok(JobResult::from_job(&j, false))
    }

    /// Poll a record until done, failed or the configured timeout.
    pub async fn poll(&self, workflow_id: &str, project: &str) -> Result<Record> {
        let start = Instant::now();
        let mut interval = self.cfg.poll.initial_interval_s;
        loop {
            let (_, text) = self
                .read(
                    rpc::POLL,
                    payloads::poll(workflow_id),
                    &format!("/project/{project}"),
                )
                .await?;
            if let Some(r) = wire::record_in_reply(&text, rpc::POLL, workflow_id) {
                if r.is_done() {
                    return Ok(r);
                }
                if r.is_failed() {
                    return Err(Error::GenerationFailed(
                        match (r.error_code, r.error_message) {
                            (Some(c), Some(m)) => format!("code {c}: {m}"),
                            _ => format!("status {:?}", r.status),
                        },
                    ));
                }
            }
            if start.elapsed() > Duration::from_secs(self.cfg.poll.timeout_s) {
                return Err(Error::Timeout {
                    detail: format!(
                        "{workflow_id} still rendering after {} s; `flowtap job resume` picks it up",
                        self.cfg.poll.timeout_s
                    ),
                    charged: Charged::Maybe,
                });
            }
            tokio::time::sleep(Duration::from_secs_f64(interval)).await;
            interval = (interval * self.cfg.poll.backoff).min(self.cfg.poll.max_interval_s);
        }
    }

    fn output_path(&self, job: &Job, out: Option<&Path>) -> PathBuf {
        if let Some(o) = out {
            return o.to_path_buf();
        }
        let day = job
            .created_at
            .get(0..10)
            .unwrap_or("0000-00-00")
            .replace('-', "");
        self.cfg
            .defaults
            .download_dir
            .join(format!("{day}-{}-{}.mp4", job.kind, &job.id[..8]))
    }

    /// Download a record's original mp4 to `out` (free). Only Google media hosts, no cookies.
    pub async fn download_workflow(
        &self,
        workflow_id: &str,
        project: &str,
        out: &Path,
        expected: Option<u64>,
    ) -> Result<PathBuf> {
        let (_, text) = self
            .read(
                rpc::RESULT,
                payloads::result(workflow_id),
                &format!("/project/{project}"),
            )
            .await?;
        let url = wire::original_video_url(&text, workflow_id)
            .ok_or_else(|| Error::WireFormat(format!("as29s named no mp4 for {workflow_id}")))?;
        let expected = expected.or_else(|| {
            wire::record_in_reply(&text, rpc::RESULT, workflow_id).and_then(|r| r.size_bytes)
        });
        self.fetch_media(&url, out, expected).await
    }

    /// Fetch a small media file (an image) into memory. Only Google media hosts, no cookies.
    pub(crate) async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>> {
        if !wire::is_allowed_media_host(url) {
            return Err(Error::WireFormat(
                "refusing a media URL outside Google's hosts".into(),
            ));
        }
        let net = |e: reqwest::Error| Error::Network {
            detail: format!("download: {}", crate::redact::redact(&e.to_string())),
            charged: Charged::No,
        };
        let resp = self.http.get(url).send().await.map_err(net)?;
        if resp.status().as_u16() != 200 {
            return Err(Error::Network {
                detail: format!("download answered HTTP {}", resp.status().as_u16()),
                charged: Charged::No,
            });
        }
        Ok(resp.bytes().await.map_err(net)?.to_vec())
    }

    async fn fetch_media(&self, url: &str, out: &Path, expected: Option<u64>) -> Result<PathBuf> {
        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;
        if !wire::is_allowed_media_host(url) {
            return Err(Error::WireFormat(
                "refusing a media URL outside Google's hosts".into(),
            ));
        }
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| Error::Network {
                detail: format!("download: {}", crate::redact::redact(&e.to_string())),
                charged: Charged::No,
            })?;
        if resp.status().as_u16() != 200 {
            return Err(Error::Network {
                detail: format!("download answered HTTP {}", resp.status().as_u16()),
                charged: Charged::No,
            });
        }
        if let Some(dir) = out.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let tmp = out.with_extension("part");
        let mut file = tokio::fs::File::create(&tmp).await?;
        let mut stream = resp.bytes_stream();
        let mut written: u64 = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| Error::Network {
                detail: format!("download: {e}"),
                charged: Charged::No,
            })?;
            written += chunk.len() as u64;
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        drop(file);
        if let Some(n) = expected
            && n > 0
            && n != written
        {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(Error::Network {
                detail: format!("download size {written} != expected {n}"),
                charged: Charged::No,
            });
        }
        if crate::mp4::read_file(&tmp)?.is_none() {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(Error::WireFormat(
                "incomplete or invalid downloaded video".into(),
            ));
        }
        tokio::fs::rename(&tmp, out).await?;
        Ok(out.to_path_buf())
    }

    /// The length Flow lists for a video record, `(seconds, nanos)` (free read).
    ///
    /// # Errors
    /// Read errors from Flow.
    pub async fn source_length(
        &self,
        project: &str,
        workflow_id: &str,
    ) -> Result<Option<(u64, u32)>> {
        check_uuid(project, "project id")?;
        let (frame, _) = self
            .read(
                rpc::PROJECT_CONTENTS,
                payloads::project_contents(project),
                &format!("/project/{project}"),
            )
            .await?;
        Ok(wire::video_length(&frame, workflow_id))
    }

    /// Wait (bounded) until Flow lists a clip's length, i.e. has processed it.
    pub async fn wait_processed(&self, project: &str, workflow_id: &str) -> Result<(u64, u32)> {
        let deadline = Instant::now() + Duration::from_secs(PROCESSING_TIMEOUT_S);
        loop {
            if let Some(l) = self.source_length(project, workflow_id).await? {
                return Ok(l);
            }
            if Instant::now() > deadline {
                return Err(Error::Timeout {
                    detail: format!(
                        "Flow did not finish processing clip {workflow_id} in {PROCESSING_TIMEOUT_S} s; nothing was sent"
                    ),
                    charged: Charged::No,
                });
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    /// Look a media id up in a project; the current version of the item.
    pub async fn find_media(&self, project: &str, media_id: &str) -> Result<MediaItem> {
        let items = self.media(project).await?;
        items
            .iter()
            .filter(|i| i.media_id.eq_ignore_ascii_case(media_id))
            .max_by_key(|i| (i.current, i.created.unwrap_or(0)))
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("media {media_id} is not in project {project}")))
    }

    /// Download a media id (or a job's result) to `out` (free).
    pub async fn download(
        &self,
        source: &str,
        project: Option<&str>,
        out: Option<&Path>,
    ) -> Result<PathBuf> {
        if let Some(job) = self.ledger.get(source)? {
            let project = job
                .project_id
                .clone()
                .ok_or_else(|| Error::NotFound("job has no project".into()))?;
            let wf = job
                .workflow_id
                .clone()
                .ok_or_else(|| Error::NotFound("job has no Flow record yet".into()))?;
            let path = self.output_path(&job, out);
            let saved = self.download_workflow(&wf, &project, &path, None).await?;
            self.ledger
                .set_output(&job.id, &saved.display().to_string())?;
            return Ok(saved);
        }
        check_uuid(source, "media id")?;
        let project = self.ensure_project(project).await?;
        let item = self.find_media(&project, source).await?;
        let path = out.map_or_else(
            || {
                self.cfg
                    .defaults
                    .download_dir
                    .join(format!("{}.mp4", item.media_id))
            },
            Path::to_path_buf,
        );
        self.download_workflow(&item.workflow_id, &project, &path, item.size_bytes)
            .await
    }

    // ----- upscale -------------------------------------------------------------------

    /// Upscale / export a clip (1080p and 720p are free; 4K is billed and capped).
    // One linear sequence of steps with early returns; splitting it would scatter the
    // ledger state transitions it keeps in order.
    #[allow(clippy::too_many_lines)]
    pub async fn upscale(&self, req: UpscaleRequest) -> Result<JobResult> {
        // Resolve the clip's media id and project without reading Flow yet.
        let (project, media) = if let Some(job) = self.ledger.get(&req.source)? {
            let project = job
                .project_id
                .clone()
                .ok_or_else(|| Error::NotFound("job has no project".into()))?;
            let media = job
                .media_id
                .clone()
                .ok_or_else(|| Error::NotFound("job has no media yet".into()))?;
            (project, media)
        } else {
            check_uuid(&req.source, "media id or job id")?;
            let project = self.ensure_project(req.project.as_deref()).await?;
            (project, req.source.to_lowercase())
        };
        let out = req.out.clone().unwrap_or_else(|| {
            let ext = if req.scale == Scale::Gif {
                "gif"
            } else {
                "mp4"
            };
            self.cfg
                .defaults
                .download_dir
                .join(format!("{media}-{}.{ext}", req.scale.as_str()))
        });
        let idem = idempotency_key(
            "upscale",
            &json!({"media": media, "scale": req.scale.as_str()}),
        );
        // A finished export is reused before anything is read from Flow.
        if req.scale != Scale::Gif
            && let Some(j) = self.ledger.by_key(&idem)?
            && j.state == State::Done
        {
            return self.reuse_done(j, true, Some(&out)).await;
        }
        let listed = self.find_media(&project, &media).await?;
        let (workflow, aspect_slot) = (listed.workflow_id, listed.aspect);
        if req.scale == Scale::Gif {
            let (frame, _) = self
                .read(
                    rpc::GIF,
                    payloads::gif(&workflow),
                    &format!("/project/{project}"),
                )
                .await?;
            let b64 = frame
                .get(0)
                .and_then(Value::as_str)
                .ok_or_else(|| Error::WireFormat("QZasKb: no GIF in the reply".into()))?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|_| Error::WireFormat("QZasKb: bad base64".into()))?;
            if let Some(dir) = out.parent() {
                tokio::fs::create_dir_all(dir).await?;
            }
            tokio::fs::write(&out, bytes).await?;
            let job = self.record_free_job("gif", &project, &media, &workflow, &out)?;
            return Ok(JobResult::from_job(&job, false));
        }
        let (key, slot6, suffix) = req
            .scale
            .export()
            .ok_or_else(|| Error::InvalidInput("no export for this scale".into()))?;
        let aspect = aspect_slot
            .and_then(|a| {
                if a == "9:16" {
                    Some(1)
                } else if a == "16:9" {
                    Some(2)
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                Error::Unsupported("the clip's aspect is not 9:16 or 16:9 (or not listed)".into())
            })?;
        let derived = format!("{workflow}{suffix}");
        // Price: free scales are 0; a billed scale takes Flow's live catalog price and must
        // fit the balance.
        let mut balance_before = None;
        let quote = if req.scale.is_billed() {
            let tier = self.tier().await;
            let price =
                models::catalog_price(&self.catalog().await?, key, tier)?.ok_or_else(|| {
                    Error::Unsupported(format!(
                        "Flow's catalog lists no price for {key} on this tier"
                    ))
                })?;
            let balance = self.credits().await?.credits;
            if balance < price {
                return Err(Error::InsufficientCredits {
                    needed: Some(price),
                    balance: Some(balance),
                });
            }
            balance_before = Some(i64::from(balance));
            price
        } else {
            0
        };
        let request_json =
            json!({"media": media, "workflow": workflow, "scale": req.scale.as_str()});
        let slot = crate::slots::acquire(
            &self.cfg.locks_dir(),
            self.cfg.spend.concurrency,
            Duration::from_secs(1800),
        )
        .await?;
        let begin = self.ledger.begin(
            &NewJob {
                key: &idem,
                kind: "upscale",
                project_id: Some(&project),
                model_key: Some(key),
                request: &request_json,
                quote: Some(quote),
            },
            self.cfg.spend.max_credits_per_call,
            self.cfg.spend.max_credits_per_day,
        )?;
        let (job, sent_before) = match begin {
            Begin::AlreadyDone(j) => {
                drop(slot);
                return self.reuse_done(j, true, Some(&out)).await;
            }
            Begin::AlreadySent(j)
                if j.state == State::Submitting
                    && j.workflow_id.is_none()
                    && seconds_since(&j.updated_at) < 180 =>
            {
                return Err(Error::Busy(format!(
                    "export job {} is being submitted right now (another call); check it again shortly",
                    j.id
                )));
            }
            Begin::AlreadySent(j) => (j, true),
            Begin::Submit(j) => (j, false),
        };
        // An export Flow already holds (or one rendering) is reused, never resubmitted.
        let text = match self
            .read(
                rpc::POLL,
                payloads::poll(&derived),
                &format!("/project/{project}"),
            )
            .await
        {
            Ok((_, text)) => text,
            Err(e) => {
                // Nothing was sent for a fresh job: release its planned row at once (no
                // hour-long Busy, no day-cap reservation left behind).
                let noted = if sent_before {
                    Ok(())
                } else {
                    self.ledger.mark_claimed(&job, State::Refused, Some(&e))
                };
                return Err(keep_primary(e, noted));
            }
        };
        let existing = wire::record_in_reply(&text, rpc::POLL, &derived).filter(|r| !r.is_stub());
        let record = match existing {
            Some(r) if r.is_failed() => {
                let e = Error::GenerationFailed(format!(
                    "Flow's earlier {} export failed: {:?}",
                    req.scale.as_str(),
                    r.error_message
                ));
                let noted = self.ledger.mark(&job.id, State::Failed, Some(&e));
                return Err(keep_primary(e, noted));
            }
            Some(r) => {
                self.ledger.mark_running(&job.id, &r.workflow_id, &media)?;
                r
            }
            None if sent_before && req.scale.is_billed() => {
                // A billed export that was sent but that Flow does not list: never resend.
                let e = Error::Indeterminate {
                    detail: format!(
                        "the {} export of {media} was sent before and Flow lists no result; check Flow before asking again",
                        req.scale.as_str()
                    ),
                };
                let noted = self.ledger.mark(&job.id, State::Indeterminate, Some(&e));
                return Err(keep_primary(e, noted));
            }
            None => {
                let job = if sent_before {
                    // A free export left submitting or running that Flow does not list (the
                    // Busy guard above passed, so it is older than 180 s): its outcome is
                    // unknown; record that, then send it again for free.
                    if matches!(job.state, State::Submitting | State::Running) {
                        self.ledger.mark(
                            &job.id,
                            State::Indeterminate,
                            Some(&Error::Indeterminate {
                                detail: "free export absent from Flow; sending it again".into(),
                            }),
                        )?;
                    }
                    self.ledger.reopen_free(&job)?
                } else {
                    job.clone()
                };
                let tpl = template::Template {
                    rpc: rpc::EXPORT.into(),
                    action: "VIDEO_GENERATION".into(),
                    source_path: "/project/{{PROJECT}}/edit/{{SOURCE_MEDIA}}".into(),
                    origin: Origin::Measured,
                    note: "Flow download menu request (gflow-cli spike 2026-12-07)".into(),
                    fixed_refs: None,
                    payload: Value::Null,
                };
                match self
                    .submit_export(
                        &job,
                        &tpl,
                        &project,
                        &ExportTarget {
                            workflow: &workflow,
                            media: &media,
                            aspect,
                            slot6,
                            key,
                            derived: &derived,
                            balance_before,
                        },
                    )
                    .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        let current = self.ledger.get(&job.id).ok().flatten().map(|j| j.state);
                        let st = state_after_error(&e, current);
                        let noted = self.ledger.mark_claimed(&job, st, Some(&e));
                        return Err(keep_primary(e, noted));
                    }
                }
            }
        };
        drop(slot);
        let done = match self.poll(&record.workflow_id, &project).await {
            Ok(d) => d,
            Err(e) => {
                let st = if matches!(e, Error::GenerationFailed(_)) {
                    State::Failed
                } else {
                    State::Running
                };
                let noted = self.ledger.mark(&job.id, st, Some(&e));
                return Err(keep_primary(e, noted));
            }
        };
        let saved = self
            .download_workflow(&done.workflow_id, &project, &out, done.size_bytes)
            .await?;
        let after = if req.scale.is_billed() {
            self.credits().await.ok().map(|c| i64::from(c.credits))
        } else {
            None
        };
        if let Some(info) = crate::mp4::read_file(&saved)? {
            let short = info.width.min(info.height);
            let want = match req.scale {
                Scale::P1080 => 1080,
                Scale::P720 => 720,
                Scale::P4k => 2160,
                Scale::Gif => 0,
            };
            if short + 8 < want {
                self.ledger.event(
                    &job.id,
                    "size_warning",
                    Some(&format!("{}x{}", info.width, info.height)),
                )?;
            }
        }
        self.ledger
            .mark_done(&job.id, Some(&saved.display().to_string()), after)?;
        let j = self
            .ledger
            .get(&job.id)?
            .ok_or_else(|| Error::Ledger("job vanished".into()))?;
        Ok(JobResult::from_job(&j, false))
    }

    async fn submit_export(
        &self,
        job: &Job,
        tpl: &template::Template,
        project: &str,
        t: &ExportTarget<'_>,
    ) -> Result<Record> {
        let ExportTarget {
            workflow,
            media,
            aspect,
            slot6,
            key,
            derived,
            balance_before,
        } = *t;
        let mut guard = self.live().await?;
        let live = guard
            .as_mut()
            .ok_or_else(|| Error::Browser("no browser".into()))?;
        self.arm(live, Some(project)).await?;
        let token = live.page.mint(&tpl.action, Duration::from_secs(15)).await?;
        live.last_mint = Some(Instant::now());
        let (a, b) = (payloads::client_id(), payloads::client_id());
        let payload = payloads::export(
            project,
            token.expose(),
            workflow,
            media,
            aspect,
            slot6,
            key,
            (&a, &b),
        );
        live.tokens = None;
        self.tokens(live).await?;
        self.ledger.mark_submitting(job, balance_before)?;
        let (status, text) = self
            .send(
                live,
                rpc::EXPORT,
                &payload,
                &format!("/project/{project}/edit/{media}"),
            )
            .await
            .map_err(after_send)?;
        match wire::classify_submit(rpc::EXPORT, status, &text)? {
            SubmitOutcome::Accepted => {
                let id = wire::parse_frames(&text)
                    .into_iter()
                    .find_map(|(_, p)| {
                        let s = p.to_string();
                        let re = regex::Regex::new(&format!(
                            r"{}(?:_[a-z0-9]+)?_upsampled",
                            regex::escape(workflow)
                        ))
                        .ok()?;
                        re.find(&s).map(|m| m.as_str().to_string())
                    })
                    .unwrap_or_else(|| derived.to_string());
                self.ledger
                    .mark_running(&job.id, &id, media)
                    .map_err(|e| accepted_unrecorded(&id, &e))?;
                Ok(Record {
                    workflow_id: id,
                    project_id: project.into(),
                    media_id: media.into(),
                    status: Some(wire::status::SUBMITTED),
                    size_bytes: None,
                    error_code: None,
                    error_message: None,
                    model_key: Some(key.into()),
                    aspect_slot: Some(aspect),
                    prompt: None,
                    created: None,
                    has_media_info: false,
                })
            }
            SubmitOutcome::Refused { code, reasons } => Err(Error::Rejected {
                code,
                reasons,
                detail: "Flow refused the export (is this scale offered for the clip?)".into(),
                charged: Charged::No,
            }),
            SubmitOutcome::Indeterminate { cause } => Err(Error::Indeterminate {
                detail: format!("p0UkFb: {cause}"),
            }),
        }
    }

    fn record_free_job(
        &self,
        kind: &str,
        project: &str,
        media: &str,
        workflow: &str,
        out: &Path,
    ) -> Result<Job> {
        let idem = idempotency_key(
            kind,
            &json!({"workflow": workflow, "at": crate::ledger::now_rfc3339()}),
        );
        let request = json!({"media": media});
        let new = NewJob {
            key: &idem,
            kind,
            project_id: Some(project),
            model_key: None,
            request: &request,
            quote: Some(0),
        };
        let Begin::Submit(job) = self.ledger.begin(&new, 0, u32::MAX)? else {
            return Err(Error::Ledger("unexpected duplicate".into()));
        };
        self.ledger.mark_running(&job.id, workflow, media)?;
        self.ledger
            .mark_done(&job.id, Some(&out.display().to_string()), None)?;
        self.ledger
            .get(&job.id)?
            .ok_or_else(|| Error::Ledger("job vanished".into()))
    }

    // ----- jobs ----------------------------------------------------------------------

    /// One job.
    pub fn job(&self, id: &str) -> Result<Job> {
        self.ledger
            .get(id)?
            .ok_or_else(|| Error::NotFound(format!("no job {id}")))
    }

    /// Recent jobs.
    pub fn jobs(&self, limit: u32) -> Result<Vec<Job>> {
        self.ledger.list(limit, &[])
    }

    /// Continue one job that was sent but not finished: poll and download. A job whose
    /// submit reply was lost is looked for in the project; it is never resent.
    pub async fn resume_job(
        &self,
        id: &str,
        download: bool,
        out: Option<&Path>,
    ) -> Result<JobResult> {
        let job = self.job(id)?;
        let project = job
            .project_id
            .clone()
            .ok_or_else(|| Error::NotFound("job has no project".into()))?;
        match job.state {
            State::Done => return self.reuse_done(job, download, out).await,
            State::Planned | State::Refused => {
                return Err(Error::InvalidInput(format!(
                    "job {id} was never accepted by Flow; run the request again"
                )));
            }
            State::Submitting
                if job.workflow_id.is_none() && seconds_since(&job.updated_at) < 180 =>
            {
                return Err(Error::Busy(format!(
                    "job {id} is being submitted right now (another call); check it again shortly"
                )));
            }
            _ => {}
        }
        let workflow = match &job.workflow_id {
            Some(w) => w.clone(),
            None => {
                if let Some(r) = self.reconcile(&job).await? {
                    self.ledger
                        .mark_running(&job.id, &r.workflow_id, &r.media_id)?;
                    r.workflow_id
                } else {
                    let e = Error::Indeterminate {
                        detail: format!(
                            "job {id}: no matching clip in project {project}; check Flow before running it again"
                        ),
                    };
                    let noted = self.ledger.mark(&job.id, State::Indeterminate, Some(&e));
                    return Err(keep_primary(e, noted));
                }
            }
        };
        let job = self.job(id)?;
        let record = Record {
            workflow_id: workflow,
            project_id: project.clone(),
            media_id: job.media_id.clone().unwrap_or_default(),
            status: None,
            size_bytes: None,
            error_code: None,
            error_message: None,
            model_key: job.model_key.clone(),
            aspect_slot: None,
            prompt: None,
            created: None,
            has_media_info: false,
        };
        match self.finish(&job, &project, &record, download, out).await {
            Ok(r) => Ok(r),
            Err(e) => {
                let st = match &e {
                    Error::GenerationFailed(_) => State::Failed,
                    Error::Timeout { .. } => State::Running,
                    _ => job.state,
                };
                let noted = self.ledger.mark(&job.id, st, Some(&e));
                Err(keep_primary(e, noted))
            }
        }
    }

    /// Find the record a lost submit made: same project, model key and prompt, created after
    /// the submit was recorded.
    async fn reconcile(&self, job: &Job) -> Result<Option<Record>> {
        let Some(project) = &job.project_id else {
            return Ok(None);
        };
        let (frame, _) = self
            .read(
                rpc::PROJECT_CONTENTS,
                payloads::project_contents(project),
                &format!("/project/{project}"),
            )
            .await?;
        let since = job
            .submitted_at
            .as_deref()
            .and_then(|s| {
                time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
            })
            .map_or(0, |t| t.unix_timestamp() - 120);
        let prompt = job.request.get("prompt").and_then(Value::as_str);
        unique_match(
            wire::find_records(&frame),
            project,
            job.model_key.as_deref(),
            prompt,
            since,
        )
    }

    /// Resume every job left running by an earlier process.
    pub async fn resume_all(&self, download: bool) -> Vec<(String, Result<JobResult>)> {
        let pending = self.ledger.pending().unwrap_or_default();
        let mut out = Vec::new();
        for j in pending {
            let r = self.resume_job(&j.id, download, None).await;
            out.push((j.id, r));
        }
        out
    }
}

/// What one export submit targets.
#[derive(Debug, Clone, Copy)]
struct ExportTarget<'a> {
    workflow: &'a str,
    media: &'a str,
    aspect: i64,
    slot6: i64,
    key: &'a str,
    derived: &'a str,
    balance_before: Option<i64>,
}

/// Everything `prepare` resolved.
struct Prepared {
    /// Why Flow's live catalog could not be read (a generation refuses to spend then).
    catalog_error: Option<Error>,
    model: Model,
    resolution: Resolution,
    aspect: Aspect,
    duration: Option<u32>,
    key: String,
    template: Result<template::Template>,
    quote: u32,
    quote_source: String,
    per_call_cap: u32,
    uploads: Vec<String>,
    project: Option<String>,
    idem: String,
    source: Option<Input>,
    start: Option<Input>,
    refs: Vec<Input>,
}

/// Return `primary`: a failure of the cleanup that records it (a ledger write) is logged
/// and never replaces it, so an `Indeterminate` with its workflow id stays what the caller
/// sees.
fn keep_primary(primary: Error, cleanup: Result<()>) -> Error {
    if let Err(c) = cleanup {
        tracing::warn!(
            cleanup = %crate::redact::redact(&c.to_string()),
            error = %crate::redact::redact(&primary.to_string()),
            "the ledger could not record this error; returning the original"
        );
    }
    primary
}

/// Flow accepted a submit but the ledger could not record it: the outcome is known to Flow
/// only, so it is never treated as unbilled.
fn accepted_unrecorded(workflow_id: &str, e: &Error) -> Error {
    Error::Indeterminate {
        detail: format!(
            "Flow accepted the request ({workflow_id}) but the ledger could not record it ({}); never resend it",
            crate::redact::redact(&e.to_string())
        ),
    }
}

/// The ledger state a failed generation ends in. A row whose request already left
/// (`submitting`) only becomes `refused` when Flow's own reply refused it; any other
/// unbilled-looking error there is `indeterminate`, never a retryable refusal.
fn state_after_error(e: &Error, current: Option<State>) -> State {
    match (e.charged(), current) {
        (Charged::No, Some(State::Running)) => State::Running,
        (Charged::No, Some(State::Submitting)) => match e {
            Error::Rejected { .. }
            | Error::Captcha { .. }
            | Error::PolicyRefusal(_)
            | Error::RateLimited { .. }
            | Error::InsufficientCredits { .. } => State::Refused,
            _ => State::Indeterminate,
        },
        (Charged::No, _) => State::Refused,
        (Charged::Maybe, _) => match e {
            Error::GenerationFailed(_) => State::Failed,
            Error::Timeout { .. } => State::Running,
            _ => State::Indeterminate,
        },
    }
}

/// How an error from sending a billed request reads: only a connection that never opened
/// (or a session read before the send) is certainly unbilled; anything else may have reached
/// Flow and must be reconciled, never resent.
fn after_send(e: Error) -> Error {
    match e {
        Error::Network {
            detail,
            charged: Charged::No,
        } => Error::Network {
            detail,
            charged: Charged::No,
        },
        e @ (Error::NoSession(_) | Error::SessionExpired(_)) => e,
        other => Error::Indeterminate {
            detail: crate::redact::redact(&other.to_string()),
        },
    }
}

fn unique_match(
    records: Vec<Record>,
    project: &str,
    model: Option<&str>,
    prompt: Option<&str>,
    since: i64,
) -> Result<Option<Record>> {
    let mut found = records.into_iter().filter(|r| {
        r.project_id == project
            && r.model_key.as_deref() == model
            && r.created.unwrap_or(0) >= since
            && (prompt.is_none() || r.prompt.as_deref() == prompt)
    });
    let Some(first) = found.next() else {
        return Ok(None);
    };
    if found.any(|r| r.workflow_id != first.workflow_id) {
        return Err(Error::Indeterminate {
            detail: "multiple matching clips; review the project before resuming".into(),
        });
    }
    Ok(Some(first))
}

/// A clip length in whole seconds, 1-60 (what the edit key and quote are priced on).
fn whole_seconds(secs: f64) -> u32 {
    // Clamped to 1-60 first, so the cast is exact.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let s = secs.round().clamp(1.0, 60.0) as u32;
    s
}

fn seconds_since(rfc3339: &str) -> i64 {
    time::OffsetDateTime::parse(rfc3339, &time::format_description::well_known::Rfc3339)
        .map_or(i64::MAX, |t| {
            (time::OffsetDateTime::now_utc() - t).whole_seconds()
        })
}

fn check_uuid(s: &str, what: &str) -> Result<()> {
    if wire::is_uuid(s) {
        Ok(())
    } else {
        Err(Error::InvalidInput(format!(
            "{what} must be a UUID, got {s:?}"
        )))
    }
}

fn first_uuid(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if wire::is_uuid(s) => Some(s.clone()),
        Value::Array(a) => a.iter().find_map(first_uuid),
        _ => None,
    }
}

/// `nzlxg`: the balance at `[0]`; at a zero balance JSPB omits it (null) and the frame keeps
/// ints at `[2]`, `[3]` and a list at `[6]`.
pub fn parse_credits(frame: &Value) -> Result<Credits> {
    let refresh_at = wire::at(frame, &[6, 0]).and_then(Value::as_i64);
    let refresh_at_rfc3339 = refresh_at
        .and_then(|t| time::OffsetDateTime::from_unix_timestamp(t).ok())
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        });
    let plan_codes = (1..4)
        .map(|i| frame.get(i).and_then(Value::as_i64))
        .collect();
    match frame.get(0) {
        Some(Value::Number(n)) => Ok(Credits {
            credits: n.as_u64().and_then(|c| u32::try_from(c).ok()).unwrap_or(0),
            refresh_at,
            refresh_at_rfc3339,
            plan_codes,
        }),
        Some(Value::Null) | None => {
            let zero_shape = frame.get(2).is_some_and(Value::is_i64)
                && frame.get(3).is_some_and(Value::is_i64)
                && frame.get(6).is_some_and(Value::is_array);
            if zero_shape {
                Ok(Credits {
                    credits: 0,
                    refresh_at,
                    refresh_at_rfc3339,
                    plan_codes,
                })
            } else {
                Err(Error::WireFormat("nzlxg: unexpected balance shape".into()))
            }
        }
        _ => Err(Error::WireFormat("nzlxg: unexpected balance shape".into())),
    }
}

/// Parse a `Zzl0ze` project listing into media items.
pub fn parse_media(frame: &Value) -> Vec<MediaItem> {
    // Slot 1: items `[item id, _, _, [caption, ts, archived, _, current workflow, ...], project]`.
    let mut current: std::collections::HashMap<String, (Option<String>, Option<String>)> =
        std::collections::HashMap::default();
    for item in frame.get(1).and_then(Value::as_array).into_iter().flatten() {
        if let Some(id) = item.get(0).and_then(Value::as_str) {
            let caption = wire::at(item, &[3, 0])
                .and_then(Value::as_str)
                .map(str::to_string);
            let cur = wire::at(item, &[3, 4])
                .and_then(Value::as_str)
                .map(str::to_string);
            current.insert(id.to_string(), (caption, cur));
        }
    }
    let mut out: Vec<MediaItem> = Vec::new();
    for r in wire::find_records(frame) {
        if out.iter().any(|m| m.workflow_id == r.workflow_id) {
            continue;
        }
        let video = r.is_video();
        let (caption, cur) = current
            .get(&r.media_id)
            .or_else(|| current.get(&r.workflow_id))
            .cloned()
            .unwrap_or((None, None));
        let is_current = match &cur {
            Some(c) => c == &r.workflow_id,
            None => true,
        };
        out.push(MediaItem {
            media_id: r.media_id.clone(),
            workflow_id: r.workflow_id.clone(),
            current: is_current,
            kind: if video { "video" } else { "image" },
            status: r.status,
            model_key: r.model_key.clone(),
            aspect: r
                .aspect_slot
                .and_then(Aspect::from_slot)
                .map(Aspect::as_str),
            caption: caption.or(r.prompt.clone()),
            created: r.created,
            size_bytes: r.size_bytes,
        });
    }
    out
}

/// Width and height of a PNG / JPEG / WebP / GIF image.
pub fn image_size(path: &Path) -> Result<(u32, u32)> {
    let b = std::fs::read(path)?;
    let bad = || Error::InvalidInput(format!("{}: cannot read the image size", path.display()));
    if b.starts_with(b"\x89PNG\r\n\x1a\n") && b.len() >= 24 {
        let w = u32::from_be_bytes(b[16..20].try_into().map_err(|_| bad())?);
        let h = u32::from_be_bytes(b[20..24].try_into().map_err(|_| bad())?);
        return Ok((w, h));
    }
    if b.starts_with(b"GIF8") && b.len() >= 10 {
        return Ok((
            u32::from(u16::from_le_bytes([b[6], b[7]])),
            u32::from(u16::from_le_bytes([b[8], b[9]])),
        ));
    }
    if b.len() > 30 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        match &b[12..16] {
            b"VP8X" => {
                let w = 1 + (u32::from(b[24]) | u32::from(b[25]) << 8 | u32::from(b[26]) << 16);
                let h = 1 + (u32::from(b[27]) | u32::from(b[28]) << 8 | u32::from(b[29]) << 16);
                return Ok((w, h));
            }
            b"VP8 " => {
                let w = u32::from(u16::from_le_bytes([b[26], b[27]]) & 0x3fff);
                let h = u32::from(u16::from_le_bytes([b[28], b[29]]) & 0x3fff);
                return Ok((w, h));
            }
            b"VP8L" => {
                let bits = u32::from_le_bytes([b[21], b[22], b[23], b[24]]);
                return Ok(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1));
            }
            _ => return Err(bad()),
        }
    }
    if b.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2;
        while i + 9 < b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            let marker = b[i + 1];
            let len = usize::from(u16::from_be_bytes([b[i + 2], b[i + 3]]));
            if (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker) {
                let h = u32::from(u16::from_be_bytes([b[i + 5], b[i + 6]]));
                let w = u32::from(u16::from_be_bytes([b[i + 7], b[i + 8]]));
                return Ok((w, h));
            }
            i += 2 + len;
        }
    }
    Err(bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(dead_code)]
    fn flow_is_shareable_across_tasks(flow: &'static Flow) {
        fn send_sync<T: Send + Sync>() {}
        fn send<T: Send>(_: T) {}
        send_sync::<Flow>();
        send(flow.generate(GenRequest::t2v("x", 4)));
        send(flow.upscale(UpscaleRequest {
            source: String::new(),
            scale: Scale::P1080,
            project: None,
            out: None,
        }));
        send(flow.resume_all(true));
        send(flow.session_ensure(false));
    }

    #[test]
    fn errors_after_a_send_are_never_unbilled_by_accident() {
        let not_sent = after_send(Error::Network {
            detail: "connect".into(),
            charged: Charged::No,
        });
        assert_eq!(not_sent.charged(), Charged::No);
        let browser = after_send(Error::Browser("page script failed".into()));
        assert!(matches!(browser, Error::Indeterminate { .. }));
        assert_eq!(browser.charged(), Charged::Maybe);
        let timeout = after_send(Error::Network {
            detail: "timeout".into(),
            charged: Charged::Maybe,
        });
        assert_eq!(timeout.next_action(), crate::error::NextAction::Reconcile);
    }

    #[test]
    fn a_broken_ledger_never_replaces_the_original_error() {
        let ledger = Ledger::in_memory().unwrap();
        let req = json!({});
        let Begin::Submit(job) = ledger
            .begin(
                &NewJob {
                    key: "k",
                    kind: "edit",
                    project_id: Some("P"),
                    model_key: Some("m"),
                    request: &req,
                    quote: Some(6),
                },
                60,
                600,
            )
            .unwrap()
        else {
            panic!()
        };
        ledger.break_jobs_for_test();
        let primary = Error::Indeterminate {
            detail: "Flow accepted W-123 but the reply was lost".into(),
        };
        let noted = ledger.mark_claimed(&job, State::Indeterminate, Some(&primary));
        assert!(noted.is_err());
        let back = keep_primary(primary, noted);
        assert!(matches!(&back, Error::Indeterminate { detail } if detail.contains("W-123")));
        assert_eq!(back.charged(), Charged::Maybe);
        // finish(): a mark_done that fails after Flow finished reads as accepted, unrecorded.
        let done = ledger.mark_done(&job.id, None, None).unwrap_err();
        let lost = accepted_unrecorded("W-123", &done);
        assert!(lost.to_string().contains("W-123"));
        assert_eq!(lost.charged(), Charged::Maybe);
        assert!(ledger.get(&job.id).is_err());
    }

    #[test]
    fn a_sent_request_never_ends_refused_without_flows_word() {
        let ledger = Error::Ledger("disk full".into());
        // Before the send: a plain refusal, retryable.
        assert_eq!(
            state_after_error(&ledger, Some(State::Planned)),
            State::Refused
        );
        // After the send: unknown, never retried.
        assert_eq!(
            state_after_error(&ledger, Some(State::Submitting)),
            State::Indeterminate
        );
        let refused = Error::Rejected {
            code: Some(3),
            reasons: vec![],
            detail: String::new(),
            charged: Charged::No,
        };
        assert_eq!(
            state_after_error(&refused, Some(State::Submitting)),
            State::Refused
        );
        // Accepted but not recorded: may have been charged, so indeterminate.
        let lost = accepted_unrecorded("W", &ledger);
        assert_eq!(lost.charged(), Charged::Maybe);
        assert_eq!(
            state_after_error(&lost, Some(State::Submitting)),
            State::Indeterminate
        );
        assert_eq!(
            state_after_error(&ledger, Some(State::Running)),
            State::Running
        );
        let failed = Error::GenerationFailed("x".into());
        assert_eq!(
            state_after_error(&failed, Some(State::Running)),
            State::Failed
        );
    }

    #[test]
    fn credits_shapes() {
        assert_eq!(
            parse_credits(&json!([50, 3, 8, 1, null, 50, [1_765_400_000]]))
                .unwrap()
                .credits,
            50
        );
        assert_eq!(
            parse_credits(&json!([null, 1, 2, 2, null, null, [1_765_400_000]]))
                .unwrap()
                .credits,
            0
        );
        assert_eq!(
            parse_credits(&json!([null, 1, 2, 2, null, null, [1_765_400_000]]))
                .unwrap()
                .refresh_at,
            Some(1_765_400_000)
        );
        // The renewal date as measured live on 2026-12-11 (the plan renews on 2026-12-20).
        let live = parse_credits(&json!([1050, 1, 2, 2, null, 1050, [1_797_811_833]])).unwrap();
        assert_eq!(
            live.refresh_at_rfc3339.as_deref(),
            Some("2026-12-21T00:10:33Z")
        );
        assert!(parse_credits(&json!([null])).is_err());
        assert!(parse_credits(&json!(["x"])).is_err());
    }

    #[test]
    fn media_listing() {
        let wf_old = "11111111-0000-0000-0000-000000000001";
        let wf_new = "11111111-0000-0000-0000-000000000002";
        let pid = "22222222-0000-0000-0000-000000000000";
        let mid = "33333333-0000-0000-0000-000000000000";
        let img = "44444444-0000-0000-0000-000000000000";
        let rec = |wf: &str, media: &str, key: Option<&str>, created: i64| {
            let mut d = vec![Value::Null; 14];
            d[0] = json!([created]);
            d[8] = json!([3]);
            if let Some(k) = key {
                d[6] = json!([null, [[null, null, null, k, 1]]]);
            }
            json!([wf, pid, media, null, null, d])
        };
        let frame = json!([
            null,
            [[mid, null, null, ["my clip", 1, false, null, wf_new], pid]],
            [
                rec(wf_old, mid, Some("macaron_cookie_t2v_4s_360p"), 1),
                rec(wf_new, mid, Some("models/omni_extend"), 2),
                rec(img, img, None, 3)
            ]
        ]);
        let items = parse_media(&frame);
        assert_eq!(items.len(), 3);
        let cur: Vec<_> = items
            .iter()
            .filter(|i| i.media_id == mid && i.current)
            .collect();
        assert_eq!(cur.len(), 1);
        assert_eq!(cur[0].workflow_id, wf_new);
        assert_eq!(cur[0].caption.as_deref(), Some("my clip"));
        assert_eq!(cur[0].aspect, Some("9:16"));
        assert_eq!(
            items.iter().find(|i| i.media_id == img).unwrap().kind,
            "image"
        );
    }

    #[test]
    fn png_and_jpeg_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("a.png");
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        b.extend_from_slice(&720u32.to_be_bytes());
        b.extend_from_slice(&1280u32.to_be_bytes());
        std::fs::write(&png, &b).unwrap();
        assert_eq!(image_size(&png).unwrap(), (720, 1280));
        let jpg = dir.path().join("a.jpg");
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
        j.extend_from_slice(&[
            0xFF, 0xC0, 0x00, 0x11, 0x08, 0x02, 0xD0, 0x05, 0x00, 0x03, 0, 0, 0, 0, 0, 0,
        ]);
        std::fs::write(&jpg, &j).unwrap();
        assert_eq!(image_size(&jpg).unwrap(), (1280, 720));
    }

    #[test]
    fn reconciliation_refuses_multiple_matching_takes() {
        let clip = |name: &str| Record {
            project_id: "p".into(),
            workflow_id: name.into(),
            media_id: "m".into(),
            status: None,
            size_bytes: None,
            error_code: None,
            error_message: None,
            model_key: Some("omni".into()),
            aspect_slot: None,
            prompt: Some("same prompt".into()),
            created: Some(25),
            has_media_info: true,
        };
        let recover = |v| unique_match(v, "p", Some("omni"), Some("same prompt"), 20);
        assert!(matches!(
            recover(vec![clip("one"), clip("two")]),
            Err(Error::Indeterminate { .. })
        ));
        let mut wrong = clip("other");
        wrong.project_id = "elsewhere".into();
        assert_eq!(
            recover(vec![wrong, clip("one"), clip("one")]).unwrap(),
            Some(clip("one"))
        );
    }

    #[tokio::test]
    async fn empty_cached_file_is_never_a_successful_download() {
        let tmp = tempfile::tempdir().unwrap();
        let flow = Flow::open(Config {
            data_dir: tmp.path().to_owned(),
            ..Default::default()
        })
        .await
        .unwrap();
        let Begin::Submit(row) = flow
            .ledger
            .begin(
                &NewJob {
                    key: "cache-test",
                    kind: "edit",
                    project_id: Some("demo"),
                    model_key: None,
                    request: &json!({}),
                    quote: Some(5),
                },
                10,
                10,
            )
            .unwrap()
        else {
            panic!()
        };
        let file = tmp.path().join("clip.mp4");
        std::fs::write(&file, []).unwrap();
        flow.ledger.mark_done(&row.id, file.to_str(), None).unwrap();
        assert!(matches!(
            flow.resume_job(&row.id, true, None).await,
            Err(Error::NotFound(_))
        ));
        std::fs::write(&file, crate::mp4::synth(4000, 360, 640)).unwrap();
        assert!(flow.resume_job(&row.id, true, None).await.unwrap().reused);
        assert_eq!(flow.job(&row.id).unwrap().attempts, 0);
    }

    #[test]
    fn input_parsing() {
        assert!(
            matches!(Input::parse("AAAAAAAA-0000-0000-0000-000000000000").unwrap(), Input::Media(m) if m == "aaaaaaaa-0000-0000-0000-000000000000")
        );
        assert!(Input::parse("/definitely/not/here.png").is_err());
    }

    #[test]
    fn request_json_roundtrip() {
        let r: GenRequest = serde_json::from_value(
            json!({"mode": "edit", "prompt": "x", "source_video": "/a.mp4"}),
        )
        .unwrap();
        assert!(r.download);
        assert_eq!(r.mode, Mode::Edit);
        assert!(r.model.is_none());
    }
}
