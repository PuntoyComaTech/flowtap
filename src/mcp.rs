//! MCP server over stdio (official Rust SDK, `rmcp`).
//!
//! `flowtap mcp --no-spend` registers no tool that can spend credits: edit, t2v, i2v and r2v
//! are left out and `upscale` refuses the billed 4K scale. `image` stays: it refuses any model
//! Flow's live catalog does not price at 0 credits.

// rmcp's `tool_handler` macro generates an async method with no await in it; the lint cannot
// be scoped to the generated item, so it is allowed for this module.
#![allow(clippy::unused_async_trait_impl)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use flowtap::config::SessionSource;
use flowtap::{
    Aspect, Config, Flow, GenRequest, ImageRequest, Mode, Model, Resolution, Scale, UpscaleRequest,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;

const SPEND_TOOLS: [&str; 4] = ["edit", "t2v", "i2v", "r2v"];

#[derive(Clone)]
struct Server {
    flow: Arc<Flow>,
    no_spend: bool,
    in_flight: Arc<AtomicUsize>,
    last_used: Arc<Mutex<Instant>>,
    tool_router: ToolRouter<Self>,
}

struct CallGuard {
    in_flight: Arc<AtomicUsize>,
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

// The helpers return the tool handlers' own type so a handler can `return fail(..)`.
#[allow(clippy::unnecessary_wraps)]
fn ok<T: Serialize>(v: &T) -> Result<CallToolResult, ErrorData> {
    let text =
        serde_json::to_string_pretty(&json!({ "ok": true, "result": v })).unwrap_or_default();
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

#[allow(clippy::unnecessary_wraps)]
fn fail(e: &flowtap::Error) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::error(vec![ContentBlock::text(
        e.to_json().to_string(),
    )]))
}

fn done<T: Serialize>(r: flowtap::Result<T>) -> Result<CallToolResult, ErrorData> {
    match r {
        Ok(v) => ok(&v),
        Err(e) => fail(&e),
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct Empty {}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ProjectArg {
    /// Flow project id (UUID); default: the configured or remembered project.
    project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TitleArg {
    title: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct FilterArg {
    /// Only model keys containing this text (e.g. "`macaron_cookie_edit`").
    filter: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ImportArg {
    /// "t3code" or "brave".
    source: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct UploadArg {
    /// Local image or video path.
    path: String,
    project: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct JobArg {
    id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ListArg {
    limit: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ResumeArg {
    /// One job id; default every pending job.
    id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DownloadArg {
    /// A flowtap job id or a Flow media id.
    source: String,
    project: Option<String>,
    /// Output path.
    out: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct UpscaleArg {
    /// A flowtap job id or a Flow media id.
    source: String,
    /// "1080p" (default, free), "720p" (free), "gif" (free) or "4k" (billed).
    scale: Option<String>,
    project: Option<String>,
    out: Option<String>,
}

/// One Nano Banana image request (free).
#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ImageArg {
    /// What to make.
    prompt: String,
    /// Reference images (local paths or Flow media ids), up to 10.
    references: Option<Vec<String>>,
    /// "9:16" (default), "1:1" or "16:9".
    aspect: Option<String>,
    /// Images to make, 1-4 (default 1).
    count: Option<u8>,
    /// "nano-banana-3" (default), "nano-banana-2.1", "nano-banana-2-lite", "nano-banana-pro".
    model: Option<String>,
    /// "4k" (default) or "1k".
    size: Option<String>,
    /// Reasoning level: "low", "medium" (default) or "high".
    thinking: Option<String>,
    project: Option<String>,
    /// Output file (one image) or directory (several).
    out: Option<String>,
    /// Plan only (catalog price, tier, uploads); sends nothing.
    dry_run: Option<bool>,
}

fn to_image_request(a: ImageArg) -> flowtap::Result<ImageRequest> {
    Ok(ImageRequest {
        prompt: a.prompt,
        references: a.references.unwrap_or_default(),
        aspect: a.aspect.as_deref().unwrap_or("9:16").parse()?,
        count: a.count.unwrap_or(1),
        model: a.model.as_deref().unwrap_or("nano-banana-3").parse()?,
        size: a.size.as_deref().unwrap_or("4k").parse()?,
        thinking: a.thinking.as_deref().unwrap_or("medium").parse()?,
        project: a.project,
        out: a.out.map(Into::into),
    })
}

/// One generation. Unused fields are ignored by the mode.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
struct GenArg {
    /// What to make (for edit: what to change, e.g. "same motion, a woman in her 30s, a sunlit kitchen").
    prompt: String,
    /// edit: the clip (local path or Flow media id).
    source_video: Option<String>,
    /// i2v: the start frame (local path or media id).
    start_image: Option<String>,
    /// Reference images (local paths or media ids). Edit: up to 5; r2v: up to 7 (Veo Lite 3).
    references: Option<Vec<String>>,
    /// "omni-1.2-flash" (default) or "veo-3.1-lite".
    model: Option<String>,
    /// Seconds, 3-15, for t2v/i2v/r2v. Not for edit: an edit lasts as long as its source and
    /// is refused when a duration is given.
    duration_s: Option<u32>,
    /// "9:16" (default) or "16:9".
    aspect: Option<String>,
    /// "360p" (default) or "720p".
    resolution: Option<String>,
    project: Option<String>,
    /// Output mp4 path.
    out: Option<String>,
    /// Same key = same job: a retry never pays twice.
    idempotency_key: Option<String>,
    /// Per-call credit cap for this call.
    max_credits: Option<u32>,
    /// Send a request shape that was never measured.
    allow_unverified_shape: Option<bool>,
    /// Download the result (default true).
    download: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct QuoteArg {
    /// "edit", "t2v", "i2v" or "r2v".
    mode: String,
    #[serde(flatten)]
    gen_arg: GenArg,
}

fn to_request(mode: Mode, a: GenArg) -> flowtap::Result<GenRequest> {
    Ok(GenRequest {
        mode,
        model: a.model.as_deref().map(str::parse::<Model>).transpose()?,
        prompt: a.prompt,
        source_video: a.source_video,
        start_image: a.start_image,
        references: a.references.unwrap_or_default(),
        duration_s: a.duration_s,
        aspect: a.aspect.as_deref().map(str::parse::<Aspect>).transpose()?,
        resolution: a
            .resolution
            .as_deref()
            .map(str::parse::<Resolution>)
            .transpose()?,
        project: a.project,
        download: a.download.unwrap_or(true),
        out: a.out.map(Into::into),
        idempotency_key: a.idempotency_key,
        max_credits: a.max_credits,
        allow_unverified_shape: a.allow_unverified_shape.unwrap_or(false),
    })
}

impl Server {
    async fn enter(&self) -> CallGuard {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        *self.last_used.lock().await = Instant::now();
        CallGuard {
            in_flight: Arc::clone(&self.in_flight),
        }
    }

    async fn generate(&self, mode: Mode, a: GenArg) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        if self.no_spend {
            return fail(&flowtap::Error::SpendCap(
                "this MCP server runs with --no-spend".into(),
            ));
        }
        match to_request(mode, a) {
            Ok(req) => done(self.flow.generate(req).await),
            Err(e) => fail(&e),
        }
    }
}

#[tool_router(router = tool_router)]
impl Server {
    #[tool(
        description = "Is flowtap's browser profile signed in to Google Flow? Returns balance and whether upload terms are accepted. Free."
    )]
    async fn session_status(
        &self,
        Parameters(_): Parameters<Empty>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        done(self.flow.session_status().await)
    }

    #[tool(
        description = "Make sure a Flow session works by importing it from the configured browsers (T3 Code, Brave). Never opens a sign-in window; if it fails, the owner runs `flowtap session login`."
    )]
    async fn session_ensure(
        &self,
        Parameters(_): Parameters<Empty>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        done(
            self.flow
                .session_ensure(false)
                .await
                .map(|(s, a)| json!({ "status": s, "attempts": a })),
        )
    }

    #[tool(
        description = "Import the Google session from one browser: \"t3code\" or \"brave\". Verified against Flow; rolled back if rejected."
    )]
    async fn session_import(
        &self,
        Parameters(a): Parameters<ImportArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        match a.source.parse::<SessionSource>() {
            Ok(s) => done(self.flow.session_import(s).await),
            Err(e) => fail(&e),
        }
    }

    #[tool(description = "Flow credit balance. Free.")]
    async fn credits(&self, Parameters(_): Parameters<Empty>) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        done(self.flow.credits().await)
    }

    #[tool(description = "Flow's model catalog: model keys and credit price per tier. Free.")]
    async fn models(
        &self,
        Parameters(a): Parameters<FilterArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        done(self.flow.catalog().await.map(|fams| {
            fams.iter()
                .flat_map(|f| {
                    f.usages.iter().map(
                        move |(k, t)| json!({ "family": f.display_name, "key": k, "tiers": t }),
                    )
                })
                .filter(|r| {
                    a.filter
                        .as_deref()
                        .is_none_or(|f| r["key"].as_str().unwrap_or_default().contains(f))
                })
                .collect::<Vec<_>>()
        }))
    }

    #[tool(
        description = "Price, request shape and spend caps of a generation, without spending anything. mode: edit, t2v, i2v, r2v."
    )]
    async fn quote(
        &self,
        Parameters(a): Parameters<QuoteArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        let mode = match a.mode.as_str() {
            "edit" => Mode::Edit,
            "t2v" => Mode::T2v,
            "i2v" => Mode::I2v,
            "r2v" => Mode::R2v,
            other => return fail(&flowtap::Error::InvalidInput(format!("mode {other:?}"))),
        };
        match to_request(mode, a.gen_arg) {
            Ok(req) => done(self.flow.plan(&req).await),
            Err(e) => fail(&e),
        }
    }

    #[tool(description = "List the account's Flow projects. Free.")]
    async fn projects_list(
        &self,
        Parameters(_): Parameters<Empty>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        done(self.flow.projects().await)
    }

    #[tool(description = "Create a Flow project. Free.")]
    async fn project_create(
        &self,
        Parameters(a): Parameters<TitleArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        done(self.flow.create_project(&a.title).await)
    }

    #[tool(
        description = "List the media (clips, images) in a Flow project with media ids, workflow ids, model keys and aspect. Free."
    )]
    async fn media_list(
        &self,
        Parameters(a): Parameters<ProjectArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        let r = async {
            let p = self.flow.ensure_project(a.project.as_deref()).await?;
            self.flow.media(&p).await
        };
        done(r.await)
    }

    #[tool(
        description = "Upload a local image or video into a Flow project (free; needs the owner's one-time upload-terms acceptance). Cached per file."
    )]
    async fn upload(
        &self,
        Parameters(a): Parameters<UploadArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        let r = async {
            let p = self.flow.ensure_project(a.project.as_deref()).await?;
            let path = Path::new(&a.path);
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if ["mp4", "m4v", "mov", "3gp", "avi"].contains(&ext.as_str()) {
                Ok(
                    serde_json::to_value(self.flow.upload_video(path, &p).await?)
                        .unwrap_or_default(),
                )
            } else {
                Ok(json!({ "media_id": self.flow.upload_image(path, &p).await?, "project": p }))
            }
        };
        done(r.await)
    }

    #[tool(
        description = "SPENDS CREDITS. Edit a clip with Omni 1.2 Flash: keep the exact motion, change the person and/or background per the prompt, with up to 5 reference images. Defaults 9:16, 360p, source length. Uploads, submits once (ledgered, capped), polls, downloads the mp4."
    )]
    async fn edit(&self, Parameters(a): Parameters<GenArg>) -> Result<CallToolResult, ErrorData> {
        self.generate(Mode::Edit, a).await
    }

    #[tool(
        description = "SPENDS CREDITS. Text to video (Omni 1.2 Flash 3-15 s, or Veo 3.1 Lite). Ledgered and capped."
    )]
    async fn t2v(&self, Parameters(a): Parameters<GenArg>) -> Result<CallToolResult, ErrorData> {
        self.generate(Mode::T2v, a).await
    }

    #[tool(description = "SPENDS CREDITS. Image to video from a start frame. Ledgered and capped.")]
    async fn i2v(&self, Parameters(a): Parameters<GenArg>) -> Result<CallToolResult, ErrorData> {
        self.generate(Mode::I2v, a).await
    }

    #[tool(
        description = "SPENDS CREDITS. Reference images to video (Omni up to 7 images, Veo Lite 3). Ledgered and capped."
    )]
    async fn r2v(&self, Parameters(a): Parameters<GenArg>) -> Result<CallToolResult, ErrorData> {
        self.generate(Mode::R2v, a).await
    }

    #[tool(
        description = "Upscale/export a clip (a job id or media id) and download it: 1080p (default, free), 720p (free), gif (free), 4k (billed; refused with --no-spend)."
    )]
    async fn upscale(
        &self,
        Parameters(a): Parameters<UpscaleArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        let scale = match a.scale.as_deref().unwrap_or("1080p").parse::<Scale>() {
            Ok(s) => s,
            Err(e) => return fail(&e),
        };
        if self.no_spend && scale.is_billed() {
            return fail(&flowtap::Error::SpendCap(
                "4K export is billed; this MCP server runs with --no-spend".into(),
            ));
        }
        done(
            self.flow
                .upscale(UpscaleRequest {
                    source: a.source,
                    scale,
                    project: a.project,
                    out: a.out.map(Into::into),
                })
                .await,
        )
    }

    #[tool(
        description = "Generate images with Nano Banana and download them. Free: refused unless Flow's live catalog prices the model at 0 credits on this account's tier (so it is available with --no-spend). dry_run plans only."
    )]
    async fn image(
        &self,
        Parameters(a): Parameters<ImageArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        let dry_run = a.dry_run.unwrap_or(false);
        let req = match to_image_request(a) {
            Ok(r) => r,
            Err(e) => return fail(&e),
        };
        if dry_run {
            return done(self.flow.image_plan(&req).await);
        }
        done(self.flow.image(req).await)
    }

    #[tool(description = "Download a clip (a job id or media id) as mp4. Free.")]
    async fn download(
        &self,
        Parameters(a): Parameters<DownloadArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        done(
            self.flow
                .download(
                    &a.source,
                    a.project.as_deref(),
                    a.out.as_deref().map(Path::new),
                )
                .await
                .map(|p| json!({ "path": p })),
        )
    }

    #[tool(
        description = "One job from the local ledger: state, credits quoted and charged, workflow/media ids, output path."
    )]
    async fn job_status(
        &self,
        Parameters(a): Parameters<JobArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        done(self.flow.job(&a.id))
    }

    #[tool(description = "Recent jobs from the local ledger.")]
    async fn job_list(
        &self,
        Parameters(a): Parameters<ListArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        done(self.flow.jobs(a.limit.unwrap_or(20)))
    }

    #[tool(
        description = "Continue jobs left running (poll and download). Never resends a request."
    )]
    async fn job_resume(
        &self,
        Parameters(a): Parameters<ResumeArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        if let Some(id) = a.id {
            done(self.flow.resume_job(&id, true, None).await)
        } else {
            let all = self.flow.resume_all(true).await;
            let rows: Vec<_> = all
                .into_iter()
                .map(|(id, r)| match r {
                    Ok(v) => json!({ "job": id, "ok": true, "result": v }),
                    Err(e) => json!({ "job": id, "ok": false, "error": e.to_json()["error"] }),
                })
                .collect();
            ok(&rows)
        }
    }

    #[tool(description = "Spend summary: credits spent or pending today, caps, recent jobs.")]
    async fn ledger(
        &self,
        Parameters(a): Parameters<ListArg>,
    ) -> Result<CallToolResult, ErrorData> {
        let _g = self.enter().await;
        let cfg = self.flow.config();
        let r = (|| -> flowtap::Result<serde_json::Value> {
            Ok(json!({
                "spent_today": self.flow.ledger().spent_today()?,
                "max_credits_per_day": cfg.spend.max_credits_per_day,
                "max_credits_per_call": cfg.spend.max_credits_per_call,
                "no_spend": self.no_spend,
                "jobs": self.flow.jobs(a.limit.unwrap_or(20))?,
            }))
        })();
        done(r)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        let mode = if self.no_spend {
            "no-spend mode: generation tools are not registered"
        } else {
            "generation tools spend Flow credits"
        };
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("flowtap", env!("CARGO_PKG_VERSION")))
            .with_instructions(format!(
            "flowtap drives Google Flow on the owner's account ({mode}). Call `quote` before a generation; \
             every billable call is ledgered with an idempotency key and capped per call and per day."
        ))
    }
}

/// The tools this server registers: everything, or with `no_spend` nothing that can spend.
fn tool_router(no_spend: bool) -> ToolRouter<Server> {
    let mut router = Server::tool_router();
    if no_spend {
        for t in SPEND_TOOLS {
            router.remove_route(t);
        }
    }
    router
}

/// Run the server on stdin/stdout until the client disconnects.
pub async fn serve(config: Option<&Path>, no_spend: bool) -> flowtap::Result<()> {
    let cfg = Config::load(config)?;
    let idle = Duration::from_secs(cfg.browser.idle_close_s.max(60));
    let flow = Arc::new(Flow::open(cfg).await?);
    let router = tool_router(no_spend);
    let server = Server {
        flow: Arc::clone(&flow),
        no_spend,
        in_flight: Arc::new(AtomicUsize::new(0)),
        last_used: Arc::new(Mutex::new(Instant::now())),
        tool_router: router,
    };
    // Close the browser when idle; it restarts on the next call.
    let (f2, inflight, last) = (
        Arc::clone(&flow),
        Arc::clone(&server.in_flight),
        Arc::clone(&server.last_used),
    );
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            if inflight.load(Ordering::SeqCst) == 0 && last.lock().await.elapsed() > idle {
                f2.close().await;
            }
        }
    });
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| flowtap::Error::Config(format!("MCP start: {e}")))?;
    let _ = service.waiting().await;
    flow.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(no_spend: bool) -> Vec<String> {
        let mut n: Vec<String> = tool_router(no_spend)
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        n.sort();
        n
    }

    #[test]
    fn no_spend_registers_no_spending_tool() {
        let all = names(false);
        let safe = names(true);
        for t in SPEND_TOOLS {
            assert!(
                all.contains(&t.to_string()),
                "{t} missing from the full server"
            );
            assert!(
                !safe.contains(&t.to_string()),
                "{t} registered under --no-spend"
            );
        }
        // The free-guarded image tool and the free reads stay.
        for t in ["image", "credits", "upscale", "quote", "download"] {
            assert!(
                safe.contains(&t.to_string()),
                "{t} missing under --no-spend"
            );
        }
        assert_eq!(all.len(), safe.len() + SPEND_TOOLS.len());
    }

    #[test]
    fn image_arguments_map_to_a_request() {
        let a: ImageArg =
            serde_json::from_value(json!({"prompt": "x", "aspect": "1:1", "count": 2})).unwrap();
        let r = to_image_request(a).unwrap();
        assert_eq!(r.count, 2);
        assert_eq!(r.aspect, flowtap::ImageAspect::Square);
        let bad: ImageArg =
            serde_json::from_value(json!({"prompt": "x", "aspect": "4:3"})).unwrap();
        assert!(to_image_request(bad).is_err());
    }
}
