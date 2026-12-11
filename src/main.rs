//! The `flowtap` command line.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use flowtap::config::SessionSource;
use flowtap::{
    Aspect, Config, Error, Flow, GenRequest, ImageRequest, Mode, Model, Resolution, Scale,
    UpscaleRequest,
};
use serde::Serialize;
use serde_json::json;

#[cfg(feature = "mcp")]
mod mcp;

#[derive(Parser)]
#[command(
    name = "flowtap",
    version,
    about = "Drive Google Flow: session, credits, upload, Omni 1.2 Flash edit, upscale, download"
)]
struct Cli {
    /// Print one JSON object per command (for scripts).
    #[arg(long, global = true)]
    json: bool,
    /// Config file (default ~/.config/flowtap/config.toml).
    #[arg(long, global = true, env = "FLOWTAP_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Google session in flowtap's profile.
    #[command(subcommand)]
    Session(SessionCmd),
    /// Health check: browser, session, balance, catalog, reCAPTCHA mint, request shapes (free).
    Doctor,
    /// Credit balance (free).
    Credits,
    /// Flow's model catalog with credit prices (free).
    Models {
        /// Only keys containing this text.
        #[arg(long)]
        filter: Option<String>,
    },
    /// Projects.
    #[command(subcommand)]
    Projects(ProjectsCmd),
    /// Media in a project (free).
    Media {
        #[arg(long)]
        project: Option<String>,
    },
    /// Upload an image or a video into a project (free; needs the owner's upload-terms acceptance).
    Upload {
        file: PathBuf,
        #[arg(long)]
        project: Option<String>,
    },
    /// Price, shape and caps of a request; spends nothing.
    Quote {
        #[arg(value_enum)]
        mode: ModeArg,
        #[command(flatten)]
        g: GenArgs,
    },
    /// Edit a clip with Omni 1.2 Flash (keep the motion, change person/background).
    Edit {
        /// A local video file or a Flow media id.
        source: String,
        #[command(flatten)]
        g: GenArgs,
    },
    /// Text to video.
    T2v {
        #[command(flatten)]
        g: GenArgs,
    },
    /// Image to video.
    I2v {
        /// Start frame: a local image or a Flow media id.
        image: String,
        #[command(flatten)]
        g: GenArgs,
    },
    /// Reference images to video (Omni: up to 7, Veo Lite: up to 3).
    R2v {
        #[command(flatten)]
        g: GenArgs,
    },
    /// Generate images with Nano Banana (free: refused unless Flow's live catalog prices the
    /// key at 0 credits on this account's tier).
    Image {
        /// What to make.
        #[arg(long, short)]
        prompt: String,
        /// Reference image (file or media id); repeat for several (up to 10).
        #[arg(long = "ref")]
        references: Vec<String>,
        /// 9:16 (default), 1:1 or 16:9.
        #[arg(long, default_value = "9:16")]
        aspect: String,
        /// Images to make, 1-4.
        #[arg(long, default_value_t = 1)]
        count: u8,
        /// nano-banana-3 (default), nano-banana-2.1, nano-banana-2-lite, nano-banana-pro.
        #[arg(long, default_value = "nano-banana-3")]
        model: String,
        /// 4k (default; about 2720 px long side) or 1k.
        #[arg(long, default_value = "4k")]
        size: String,
        /// Reasoning level: low, medium (default) or high.
        #[arg(long, default_value = "medium")]
        thinking: String,
        #[arg(long)]
        project: Option<String>,
        /// Output file (one image) or directory (several).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Plan only: catalog price, tier, uploads; sends nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Upscale / export a clip: 1080p (free), 720p (free), gif (free), 4k (billed).
    Upscale {
        /// A flowtap job id or a Flow media id.
        source: String,
        #[arg(long, default_value = "1080p")]
        scale: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Download a clip (a job id or a media id) as mp4 (free).
    Download {
        source: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Jobs in the ledger.
    #[command(subcommand)]
    Job(JobCmd),
    /// Spend summary: today, caps, recent jobs.
    Ledger {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Learn a submit shape from a request in Flow's UI: your own in a visible window, or
    /// with --auto an Omni edit flowtap prepares itself (always cancelled, nothing spent).
    Capture {
        #[arg(long)]
        project: String,
        /// Let the request through (Flow bills it) instead of cancelling it (manual mode only).
        #[arg(long, conflicts_with = "auto")]
        let_through: bool,
        /// Prepare and submit the edit in Flow's UI automatically (headless), then cancel it.
        #[arg(long, requires_all = ["clip", "prompt"])]
        auto: bool,
        /// --auto: the clip to edit (mp4, 3-15 s).
        #[arg(long)]
        clip: Option<PathBuf>,
        /// --auto: reference image; repeat for several (up to 5).
        #[arg(long = "ref")]
        references: Vec<PathBuf>,
        /// --auto: the edit prompt.
        #[arg(long, short)]
        prompt: Option<String>,
        #[arg(long, default_value_t = 900)]
        timeout_s: u64,
    },
    /// Send one free read RPC and print its reply frame (debugging; read RPCs only).
    RawRead {
        /// nzlxg, `HTrJv`, `UpteDb`, Zzl0ze, ngNC2, jwpduf or as29s.
        rpc: String,
        /// The JSON payload.
        payload: String,
        #[arg(long, default_value = "/")]
        source_path: String,
    },
    /// Configuration.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Run the MCP server over stdio.
    #[cfg(feature = "mcp")]
    Mcp {
        /// Do not register any tool that can spend credits.
        #[arg(long)]
        no_spend: bool,
    },
}

#[derive(Subcommand)]
enum SessionCmd {
    /// Is flowtap's profile signed in to Flow? (free)
    Status,
    /// Make sure a session works: import from the configured sources, else open sign-in.
    Ensure {
        /// Never open the visible sign-in window.
        #[arg(long)]
        no_login: bool,
    },
    /// Import the session from one source (t3code, brave).
    Import { source: String },
    /// Open a visible window and sign in once.
    Login,
    /// OWNER ONLY: record that you hold the rights to what flowtap uploads (Flow's one-time upload terms).
    AcceptUploadTerms {
        #[arg(long)]
        i_own_the_rights: bool,
    },
}

#[derive(Subcommand)]
enum ProjectsCmd {
    /// List projects (free).
    List,
    /// Create a project (free).
    Create { title: String },
    /// Use this project by default.
    Use { id: String },
}

#[derive(Subcommand)]
enum JobCmd {
    /// One job.
    Status { id: String },
    /// Recent jobs.
    List {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Events of one job.
    Events { id: String },
    /// Continue jobs left running (poll and download; never resends).
    Resume {
        /// One job; default every pending job.
        id: Option<String>,
        #[arg(long)]
        no_download: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the effective configuration.
    Show,
    /// Print the config file path.
    Path,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ModeArg {
    Edit,
    T2v,
    I2v,
    R2v,
}

#[derive(Args, Clone)]
struct GenArgs {
    /// What to make.
    #[arg(long, short)]
    prompt: String,
    /// Reference image (file or media id); repeat for several.
    #[arg(long = "ref")]
    references: Vec<String>,
    /// Source clip (for `quote edit`).
    #[arg(long = "source")]
    quote_source: Option<String>,
    /// Start image (for `quote i2v`).
    #[arg(long = "image")]
    quote_image: Option<String>,
    /// omni-1.2-flash (default) or veo-3.1-lite.
    #[arg(long)]
    model: Option<String>,
    /// Seconds (Omni 3-15). Not for edit: an edit lasts as long as its source.
    #[arg(long)]
    duration: Option<u32>,
    /// 9:16 (default) or 16:9.
    #[arg(long)]
    aspect: Option<String>,
    /// 360p (default) or 720p.
    #[arg(long)]
    resolution: Option<String>,
    #[arg(long)]
    project: Option<String>,
    /// Output file.
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    no_download: bool,
    /// Idempotency key (default: derived from the request).
    #[arg(long)]
    key: Option<String>,
    /// Per-call credit cap for this call.
    #[arg(long)]
    max_credits: Option<u32>,
    /// Send a request shape that was never measured.
    #[arg(long)]
    allow_unverified_shape: bool,
    /// Plan only: price, shape and caps; spends nothing.
    #[arg(long)]
    dry_run: bool,
}

impl GenArgs {
    fn request(&self, mode: Mode) -> flowtap::Result<GenRequest> {
        Ok(GenRequest {
            mode,
            model: self.model.as_deref().map(str::parse::<Model>).transpose()?,
            prompt: self.prompt.clone(),
            source_video: self.quote_source.clone(),
            start_image: self.quote_image.clone(),
            references: self.references.clone(),
            duration_s: self.duration,
            aspect: self
                .aspect
                .as_deref()
                .map(str::parse::<Aspect>)
                .transpose()?,
            resolution: self
                .resolution
                .as_deref()
                .map(str::parse::<Resolution>)
                .transpose()?,
            project: self.project.clone(),
            download: !self.no_download,
            out: self.out.clone(),
            idempotency_key: self.key.clone(),
            max_credits: self.max_credits,
            allow_unverified_shape: self.allow_unverified_shape,
        })
    }
}

fn print<T: Serialize>(json_mode: bool, v: &T) {
    let value = json!({ "ok": true, "result": v });
    if json_mode {
        println!("{value}");
    } else {
        println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
    }
}

async fn generate(
    flow: &Flow,
    json_mode: bool,
    req: GenRequest,
    dry_run: bool,
) -> flowtap::Result<()> {
    if dry_run {
        let plan = flow.plan(&req).await?;
        print(json_mode, &plan);
        return Ok(());
    }
    let r = flow.generate(req).await?;
    print(json_mode, &r);
    Ok(())
}

async fn run(cli: Cli) -> flowtap::Result<()> {
    let cfg = Config::load(cli.config.as_deref())?;
    let j = cli.json;
    if let Cmd::Config(c) = &cli.cmd {
        match c {
            ConfigCmd::Show => println!("{}", cfg.to_toml()),
            ConfigCmd::Path => println!("{}", flowtap::config::config_path().display()),
        }
        return Ok(());
    }
    let flow = Flow::open(cfg).await?;
    let result = dispatch(&flow, j, cli.cmd).await;
    flow.close().await;
    result
}

// One match arm per CLI command; splitting it would only move the arms around.
#[allow(clippy::too_many_lines)]
async fn dispatch(flow: &Flow, j: bool, cmd: Cmd) -> flowtap::Result<()> {
    match cmd {
        Cmd::Session(s) => match s {
            SessionCmd::Status => print(j, &flow.session_status().await?),
            SessionCmd::Ensure { no_login } => {
                let (status, attempts) = flow.session_ensure(!no_login).await?;
                print(j, &json!({ "status": status, "attempts": attempts }));
            }
            SessionCmd::Import { source } => {
                let src: SessionSource = source.parse()?;
                print(j, &flow.session_import(src).await?);
            }
            SessionCmd::Login => print(j, &flow.session_login().await?),
            SessionCmd::AcceptUploadTerms { i_own_the_rights } => {
                flow.accept_upload_terms(i_own_the_rights).await?;
                print(j, &json!({ "upload_terms_accepted": true }));
            }
        },
        Cmd::Doctor => print(j, &flow.doctor().await?),
        Cmd::Credits => print(j, &flow.credits().await?),
        Cmd::Models { filter } => {
            let fams = flow.catalog().await?;
            let rows: Vec<_> = fams
                .iter()
                .flat_map(|f| {
                    f.usages.iter().map(
                        move |(k, t)| json!({ "family": f.display_name, "key": k, "tiers": t }),
                    )
                })
                .filter(|r| {
                    filter
                        .as_deref()
                        .is_none_or(|f| r["key"].as_str().unwrap_or_default().contains(f))
                })
                .collect();
            print(j, &rows);
        }
        Cmd::Projects(p) => match p {
            ProjectsCmd::List => print(j, &flow.projects().await?),
            ProjectsCmd::Create { title } => print(j, &flow.create_project(&title).await?),
            ProjectsCmd::Use { id } => {
                if !flowtap::wire::is_uuid(&id) {
                    return Err(Error::InvalidInput("a project id is a UUID".into()));
                }
                flow.ledger()
                    .set_setting("default_project", &id.to_lowercase())?;
                print(j, &json!({ "default_project": id.to_lowercase() }));
            }
        },
        Cmd::Media { project } => {
            let project = flow.ensure_project(project.as_deref()).await?;
            print(j, &flow.media(&project).await?);
        }
        Cmd::Upload { file, project } => {
            let project = flow.ensure_project(project.as_deref()).await?;
            let ext = file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if ["mp4", "m4v", "mov", "3gp", "avi"].contains(&ext.as_str()) {
                print(j, &flow.upload_video(&file, &project).await?);
            } else {
                let media = flow.upload_image(&file, &project).await?;
                print(j, &json!({ "media_id": media, "project": project }));
            }
        }
        Cmd::Quote { mode, g } => {
            let m = match mode {
                ModeArg::Edit => Mode::Edit,
                ModeArg::T2v => Mode::T2v,
                ModeArg::I2v => Mode::I2v,
                ModeArg::R2v => Mode::R2v,
            };
            print(j, &flow.plan(&g.request(m)?).await?);
        }
        Cmd::Edit { source, g } => {
            let mut req = g.request(Mode::Edit)?;
            req.source_video = Some(source);
            generate(flow, j, req, g.dry_run).await?;
        }
        Cmd::T2v { g } => generate(flow, j, g.request(Mode::T2v)?, g.dry_run).await?,
        Cmd::I2v { image, g } => {
            let mut req = g.request(Mode::I2v)?;
            req.start_image = Some(image);
            generate(flow, j, req, g.dry_run).await?;
        }
        Cmd::R2v { g } => generate(flow, j, g.request(Mode::R2v)?, g.dry_run).await?,
        Cmd::Image {
            prompt,
            references,
            aspect,
            count,
            model,
            size,
            thinking,
            project,
            out,
            dry_run,
        } => {
            let req = ImageRequest {
                prompt,
                references,
                aspect: aspect.parse()?,
                count,
                model: model.parse()?,
                size: size.parse()?,
                thinking: thinking.parse()?,
                project,
                out,
            };
            if dry_run {
                print(j, &flow.image_plan(&req).await?);
            } else {
                print(j, &flow.image(req).await?);
            }
        }
        Cmd::Upscale {
            source,
            scale,
            project,
            out,
        } => {
            let scale: Scale = scale.parse()?;
            print(
                j,
                &flow
                    .upscale(UpscaleRequest {
                        source,
                        scale,
                        project,
                        out,
                    })
                    .await?,
            );
        }
        Cmd::Download {
            source,
            project,
            out,
        } => {
            let p = flow
                .download(&source, project.as_deref(), out.as_deref())
                .await?;
            print(j, &json!({ "path": p }));
        }
        Cmd::Job(c) => match c {
            JobCmd::Status { id } => print(j, &flow.job(&id)?),
            JobCmd::List { limit } => print(j, &flow.jobs(limit)?),
            JobCmd::Events { id } => print(j, &flow.ledger().events(&id)?),
            JobCmd::Resume { id, no_download } => {
                if let Some(id) = id {
                    print(j, &flow.resume_job(&id, !no_download, None).await?);
                } else {
                    let all = flow.resume_all(!no_download).await;
                    let rows: Vec<_> = all
                        .into_iter()
                        .map(|(id, r)| match r {
                            Ok(v) => json!({ "job": id, "ok": true, "result": v }),
                            Err(e) => {
                                json!({ "job": id, "ok": false, "error": e.to_json()["error"] })
                            }
                        })
                        .collect();
                    print(j, &rows);
                }
            }
        },
        Cmd::Ledger { limit } => {
            let cfg = flow.config();
            print(
                j,
                &json!({
                    "spent_today": flow.ledger().spent_today()?,
                    "max_credits_per_day": cfg.spend.max_credits_per_day,
                    "max_credits_per_call": cfg.spend.max_credits_per_call,
                    "concurrency": cfg.spend.concurrency,
                    "pending": flow.ledger().pending()?.len(),
                    "jobs": flow.jobs(limit)?,
                }),
            );
        }
        Cmd::Capture {
            project,
            let_through,
            auto,
            clip,
            references,
            prompt,
            timeout_s,
        } => {
            let timeout = Duration::from_secs(timeout_s);
            let result = match (auto, clip, prompt) {
                (true, Some(clip), Some(prompt)) => {
                    let spec = flowtap::capture::AutoEdit {
                        clip,
                        references,
                        prompt,
                    };
                    flow.capture_edit_auto(&project, &spec, timeout).await?
                }
                (true, _, _) => {
                    return Err(Error::InvalidInput(
                        "--auto needs --clip and --prompt".into(),
                    ));
                }
                _ => flow.capture(&project, !let_through, timeout).await?,
            };
            print(j, &result);
        }
        Cmd::RawRead {
            rpc,
            payload,
            source_path,
        } => {
            let payload: serde_json::Value = serde_json::from_str(&payload)?;
            print(j, &flow.raw_read(&rpc, payload, &source_path).await?);
        }
        Cmd::Config(_) => {}
        #[cfg(feature = "mcp")]
        Cmd::Mcp { .. } => {}
    }
    Ok(())
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("FLOWTAP_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

#[tokio::main]
async fn main() {
    init_logging();
    let cli = Cli::parse();
    let json_mode = cli.json;
    #[cfg(feature = "mcp")]
    if let Cmd::Mcp { no_spend } = cli.cmd {
        let code = match mcp::serve(cli.config.as_deref(), no_spend).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("flowtap mcp: {}", flowtap::redact::redact(&e.to_string()));
                1
            }
        };
        std::process::exit(code);
    }
    match run(cli).await {
        Ok(()) => {}
        Err(e) => {
            if json_mode {
                println!("{}", e.to_json());
            } else {
                eprintln!(
                    "error ({}): {}",
                    e.kind(),
                    flowtap::redact::redact(&e.to_string())
                );
                eprintln!("charged: {:?}, next: {:?}", e.charged(), e.next_action());
            }
            std::process::exit(e.exit_code());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn edit_args_parse() {
        let cli = Cli::try_parse_from([
            "flowtap",
            "--json",
            "edit",
            "a.mp4",
            "-p",
            "x",
            "--ref",
            "r.png",
            "--dry-run",
        ])
        .unwrap();
        let Cmd::Edit { source, g } = cli.cmd else {
            panic!()
        };
        assert_eq!(source, "a.mp4");
        let req = g.request(Mode::Edit).unwrap();
        assert_eq!(req.references, vec!["r.png".to_string()]);
        assert!(g.dry_run);
    }

    #[test]
    fn image_args_parse() {
        let cli = Cli::try_parse_from([
            "flowtap",
            "image",
            "-p",
            "a cloth",
            "--ref",
            "a.jpg",
            "--ref",
            "b.jpg",
            "--aspect",
            "1:1",
            "--count",
            "2",
            "--size",
            "1k",
            "--thinking",
            "high",
            "--dry-run",
        ])
        .unwrap();
        let Cmd::Image {
            references,
            count,
            dry_run,
            aspect,
            ..
        } = cli.cmd
        else {
            panic!()
        };
        assert_eq!(references, vec!["a.jpg".to_string(), "b.jpg".to_string()]);
        assert_eq!((count, dry_run, aspect.as_str()), (2, true, "1:1"));
    }

    #[test]
    fn capture_auto_needs_a_clip_and_a_prompt_and_never_lets_through() {
        let ok = Cli::try_parse_from([
            "flowtap",
            "capture",
            "--project",
            "P",
            "--auto",
            "--clip",
            "c.mp4",
            "-p",
            "x",
            "--ref",
            "r.png",
        ]);
        assert!(ok.is_ok());
        assert!(
            Cli::try_parse_from(["flowtap", "capture", "--project", "P", "--auto", "-p", "x"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "flowtap",
                "capture",
                "--project",
                "P",
                "--auto",
                "--clip",
                "c.mp4"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "flowtap",
                "capture",
                "--project",
                "P",
                "--auto",
                "--clip",
                "c.mp4",
                "-p",
                "x",
                "--let-through",
            ])
            .is_err()
        );
    }
}
