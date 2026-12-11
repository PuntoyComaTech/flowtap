//! Nano Banana image generation (`ogiZ0b`).
//!
//! Flow's catalog prices the Nano Banana keys at 0 credits on the tiers it offers them, and
//! Flow's own settings panel says "0 points" for them. flowtap reads the price from the live
//! catalog before every send and refuses any key that is not free on the account's tier, so
//! this path can never spend credits. The request shape was measured from Flow's own image
//! submit (2026-12-11): one item per output image, each with its own seed and client ids,
//! the reference images as `[media id, null, null, null, 1]`, and the reply carries the new
//! images (media id, workflow id, size, signed URL) synchronously.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{debug, info};

use crate::error::{Charged, Error, Result};
use crate::flow::Flow;
use crate::payloads::{self, rpc};
use crate::wire;

/// The reCAPTCHA action Flow mints for an image submit (measured).
pub const IMAGE_ACTION: &str = "IMAGE_GENERATION";
/// Most outputs one submit asks for (Flow's x1..x4 selector).
pub const MAX_COUNT: u8 = 4;
/// Most reference images flowtap sends with one image submit.
pub const MAX_REFERENCES: usize = 10;

/// Nano Banana models Flow offers in its image mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageModel {
    /// "Nano Banana 3" (`BELUGA_THINKING_MED`), Flow's default; the only one measured.
    #[default]
    NanoBanana3,
    /// "Nano Banana 2.1" (`BELUGA`).
    NanoBanana21,
    /// "Nano Banana 2 Lite" (`HARBOR_SEAL`).
    NanoBanana2Lite,
    /// "Nano Banana Pro" (`GEM_PIX_2`); Flow lists it on tier 3 only.
    NanoBananaPro,
}

impl ImageModel {
    /// The usage key on the wire and in the catalog.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            ImageModel::NanoBanana3 => "BELUGA_THINKING_MED",
            ImageModel::NanoBanana21 => "BELUGA",
            ImageModel::NanoBanana2Lite => "HARBOR_SEAL",
            ImageModel::NanoBananaPro => "GEM_PIX_2",
        }
    }
}

impl std::str::FromStr for ImageModel {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['_', ' '], "-")
            .as_str()
        {
            "nano-banana-3" | "nb3" | "3" | "beluga-thinking-med" => Ok(ImageModel::NanoBanana3),
            "nano-banana-2.1" | "nano-banana-2-1" | "nb2.1" | "2.1" | "beluga" => {
                Ok(ImageModel::NanoBanana21)
            }
            "nano-banana-2-lite" | "nb2-lite" | "lite" | "harbor-seal" => {
                Ok(ImageModel::NanoBanana2Lite)
            }
            "nano-banana-pro" | "pro" | "gem-pix-2" => Ok(ImageModel::NanoBananaPro),
            other => Err(Error::InvalidInput(format!(
                "unknown image model {other:?} (nano-banana-3, nano-banana-2.1, nano-banana-2-lite, nano-banana-pro)"
            ))),
        }
    }
}

/// Image aspect ratios flowtap sends (the three measured ones).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ImageAspect {
    #[serde(rename = "1:1")]
    Square,
    #[default]
    #[serde(rename = "9:16")]
    Portrait,
    #[serde(rename = "16:9")]
    Landscape,
}

impl ImageAspect {
    /// The aspect slot on the wire (measured: 1:1 = 1, 9:16 = 2, 16:9 = 3).
    #[must_use]
    pub fn slot(self) -> i64 {
        match self {
            ImageAspect::Square => 1,
            ImageAspect::Portrait => 2,
            ImageAspect::Landscape => 3,
        }
    }
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ImageAspect::Square => "1:1",
            ImageAspect::Portrait => "9:16",
            ImageAspect::Landscape => "16:9",
        }
    }
}

impl std::str::FromStr for ImageAspect {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim() {
            "1:1" | "square" => Ok(ImageAspect::Square),
            "9:16" | "portrait" | "vertical" => Ok(ImageAspect::Portrait),
            "16:9" | "landscape" | "horizontal" => Ok(ImageAspect::Landscape),
            other => Err(Error::InvalidInput(format!(
                "image aspect {other:?}: 1:1, 9:16 or 16:9"
            ))),
        }
    }
}

/// Output size as Flow's selector names it. "4K" renders about 2720 px on the long side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ImageSize {
    /// "1K" (slot 1): about 1024 px on the long side.
    #[serde(rename = "1k")]
    K1,
    /// "4K" (slot 2): measured 1530x2720 at 9:16.
    #[default]
    #[serde(rename = "4k")]
    K4,
}

impl ImageSize {
    #[must_use]
    pub fn slot(self) -> i64 {
        match self {
            ImageSize::K1 => 1,
            ImageSize::K4 => 2,
        }
    }
}

impl std::str::FromStr for ImageSize {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "1k" | "1" => Ok(ImageSize::K1),
            "4k" | "2k" | "2" => Ok(ImageSize::K4),
            other => Err(Error::InvalidInput(format!(
                "image size {other:?}: 1k or 4k"
            ))),
        }
    }
}

/// Flow's "reasoning level" for Nano Banana 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Thinking {
    Low,
    #[default]
    Medium,
    High,
}

impl Thinking {
    /// The slot on the wire (measured: low 2, medium 3, high 4).
    #[must_use]
    pub fn slot(self) -> i64 {
        match self {
            Thinking::Low => 2,
            Thinking::Medium => 3,
            Thinking::High => 4,
        }
    }
}

impl std::str::FromStr for Thinking {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" => Ok(Thinking::Low),
            "medium" | "med" => Ok(Thinking::Medium),
            "high" => Ok(Thinking::High),
            other => Err(Error::InvalidInput(format!(
                "thinking {other:?}: low, medium or high"
            ))),
        }
    }
}

/// An image generation request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageRequest {
    pub prompt: String,
    /// Reference images: local files or Flow media ids.
    #[serde(default)]
    pub references: Vec<String>,
    #[serde(default)]
    pub aspect: ImageAspect,
    /// Outputs, 1-4.
    #[serde(default = "one")]
    pub count: u8,
    #[serde(default)]
    pub model: ImageModel,
    #[serde(default)]
    pub size: ImageSize,
    #[serde(default)]
    pub thinking: Thinking,
    #[serde(default)]
    pub project: Option<String>,
    /// Output file (one image) or directory (several). Default: the download directory.
    #[serde(default)]
    pub out: Option<PathBuf>,
}

fn one() -> u8 {
    1
}

impl ImageRequest {
    /// A request for one 9:16 image with the defaults.
    #[must_use]
    pub fn new(prompt: &str) -> Self {
        ImageRequest {
            prompt: prompt.to_string(),
            references: vec![],
            aspect: ImageAspect::default(),
            count: 1,
            model: ImageModel::default(),
            size: ImageSize::default(),
            thinking: Thinking::default(),
            project: None,
            out: None,
        }
    }
}

/// What an image request would do; spends nothing and uploads nothing.
#[derive(Debug, Clone, Serialize)]
pub struct ImagePlan {
    pub model_key: String,
    pub tier: Option<u8>,
    /// Price per image from Flow's live catalog (must be 0).
    pub catalog_credits: Option<u32>,
    pub aspect: &'static str,
    pub count: u8,
    pub project: Option<String>,
    pub uploads_needed: Vec<String>,
    pub blocked_by: Vec<String>,
}

/// One generated image.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GeneratedImage {
    pub media_id: String,
    pub workflow_id: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub path: Option<PathBuf>,
    /// The signed download URL; never serialized (it grants access to the file).
    #[serde(skip)]
    pub url: Option<String>,
}

/// The outcome of an image request.
#[derive(Debug, Clone, Serialize)]
pub struct ImageResult {
    pub project: String,
    pub model_key: String,
    pub images: Vec<GeneratedImage>,
    pub credits_before: Option<u32>,
    pub credits_after: Option<u32>,
}

/// Inputs of [`build_payload`].
#[derive(Debug, Clone)]
pub struct ImagePayload<'a> {
    pub project: &'a str,
    pub token: &'a str,
    pub prompt: &'a str,
    pub model_key: &'a str,
    pub aspect_slot: i64,
    pub thinking_slot: i64,
    pub size_slot: i64,
    pub references: &'a [String],
    /// One `(seed, client id, client id)` per output image.
    pub outputs: &'a [(u32, String, String)],
    pub batch_id: &'a str,
}

/// `ogiZ0b`: generate images. Shape measured from Flow's own submit.
#[must_use]
pub fn build_payload(p: &ImagePayload<'_>) -> Value {
    let ctx = payloads::context(p.project, p.token);
    let refs = if p.references.is_empty() {
        Value::Null
    } else {
        Value::Array(
            p.references
                .iter()
                .map(|r| json!([r, null, null, null, 1]))
                .collect(),
        )
    };
    let items: Vec<Value> = p
        .outputs
        .iter()
        .map(|(seed, a, b)| {
            json!([
                null,
                null,
                refs,
                seed,
                p.aspect_slot,
                p.model_key,
                null,
                ctx,
                [[[p.prompt]]],
                null,
                null,
                null,
                a,
                b,
                p.thinking_slot,
                null,
                null,
                p.size_slot
            ])
        })
        .collect();
    json!([null, items, 1, ctx, [p.batch_id]])
}

/// Read the images of an `ogiZ0b` reply frame.
#[must_use]
pub fn parse_reply(frame: &Value) -> Vec<GeneratedImage> {
    let Some(rows) = frame.get(0).and_then(Value::as_array) else {
        return vec![];
    };
    rows.iter()
        .filter_map(|row| {
            let media_id = row.get(0)?.as_str().filter(|s| wire::is_uuid(s))?;
            let workflow_id = row.get(2)?.as_str().filter(|s| wire::is_uuid(s))?;
            let body = row.get(6);
            let dims = body.and_then(|b| b.get(2)).and_then(Value::as_array);
            let dim = |i: usize| {
                dims.and_then(|d| d.get(i))
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok())
            };
            let url = body
                .and_then(|b| wire::at(b, &[5, 1]))
                .or_else(|| body.and_then(|b| wire::at(b, &[0, 13])))
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(GeneratedImage {
                media_id: media_id.to_string(),
                workflow_id: workflow_id.to_string(),
                width: dim(0),
                height: dim(1),
                path: None,
                url,
            })
        })
        .collect()
}

/// A seed as Flow's app makes them (a non-negative 31-bit int).
fn seed() -> u32 {
    let b = uuid::Uuid::new_v4().into_bytes();
    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) & 0x7fff_ffff
}

fn extension(mime: Option<&str>) -> &'static str {
    match mime {
        Some("image/png") => "png",
        Some("image/webp") => "webp",
        Some("image/gif") => "gif",
        _ => "jpg",
    }
}

/// Where image `index` of `count` goes.
fn out_path(
    req_out: Option<&Path>,
    default_dir: &Path,
    img: &GeneratedImage,
    index: usize,
    count: usize,
    ext: &str,
) -> PathBuf {
    match req_out {
        Some(dir) if dir.is_dir() => dir.join(format!("{}.{ext}", img.media_id)),
        Some(p) if count == 1 && p.extension().is_some() => p.to_path_buf(),
        Some(p) if p.extension().is_some() => {
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
            let e = p.extension().and_then(|s| s.to_str()).unwrap_or(ext);
            p.with_file_name(format!("{stem}-{}.{e}", index + 1))
        }
        Some(dir) => dir.join(format!("{}.{ext}", img.media_id)),
        None => default_dir.join(format!("image-{}.{ext}", img.media_id)),
    }
}

impl Flow {
    /// Plan an image request: price from the live catalog, uploads. Spends nothing.
    pub async fn image_plan(&self, req: &ImageRequest) -> Result<ImagePlan> {
        validate(req)?;
        let key = req.model.key();
        let tier = self.tier().await;
        let mut blocked = Vec::new();
        let catalog_credits = match self.catalog().await {
            Ok(fams) => match free_price(&fams, key, tier) {
                Ok(()) => Some(0),
                Err(e) => {
                    blocked.push(e.to_string());
                    crate::models::catalog_price(&fams, key, tier)
                        .ok()
                        .flatten()
                }
            },
            Err(e) => {
                blocked.push(format!(
                    "Flow's catalog could not be read ({})",
                    crate::redact::redact(&e.to_string())
                ));
                None
            }
        };
        let uploads_needed: Vec<String> = req
            .references
            .iter()
            .filter(|r| !wire::is_uuid(r))
            .cloned()
            .collect();
        if !uploads_needed.is_empty() && !self.upload_terms_accepted()? {
            blocked.push(
                "upload terms not accepted by the owner (`flowtap session accept-upload-terms`)"
                    .into(),
            );
        }
        let project = match req
            .project
            .clone()
            .or(self.cfg.flow.default_project.clone())
        {
            Some(p) => Some(p),
            None => self.ledger.setting("default_project")?,
        };
        Ok(ImagePlan {
            model_key: key.to_string(),
            tier,
            catalog_credits,
            aspect: req.aspect.as_str(),
            count: req.count,
            project,
            uploads_needed,
            blocked_by: blocked,
        })
    }

    /// Generate images with Nano Banana (free), download them, return their ids and paths.
    ///
    /// Refuses a key the live catalog does not price at 0 on this account's tier (or, when
    /// the tier is unknown, on every tier). Session, rate-limit, network and upload-terms
    /// problems come back as their own error kinds; nothing here is ever billed.
    pub async fn image(&self, req: ImageRequest) -> Result<ImageResult> {
        self.image_inner(req).await.map_err(free_outcome)
    }

    async fn image_inner(&self, req: ImageRequest) -> Result<ImageResult> {
        validate(&req)?;
        let key = req.model.key();
        let tier = self.tier().await;
        free_price(&self.catalog().await?, key, tier)?;
        if req.references.iter().any(|r| !wire::is_uuid(r)) {
            self.require_upload_terms()?;
        }
        let project = self.ensure_project(req.project.as_deref()).await?;
        let before = self.credits().await.ok().map(|c| c.credits);
        let mut refs = Vec::with_capacity(req.references.len());
        for r in &req.references {
            if wire::is_uuid(r) {
                refs.push(r.to_lowercase());
            } else {
                refs.push(self.upload_image(Path::new(r), &project).await?);
            }
        }
        let text = self.send_image(&req, &project, &refs).await?;
        let Some(frame) = wire::frame_for(&text, rpc::IMAGE) else {
            return Err(image_error(&text));
        };
        let mut images = parse_reply(&frame);
        if images.is_empty() {
            return Err(Error::WireFormat("ogiZ0b: no image in the reply".into()));
        }
        let count = images.len();
        for (i, img) in images.iter_mut().enumerate() {
            let Some(url) = img.url.clone() else { continue };
            let bytes = self.fetch_bytes(&url).await?;
            let ext = extension(payloads::image_mime(&bytes));
            let path = out_path(
                req.out.as_deref(),
                &self.cfg.defaults.download_dir,
                img,
                i,
                count,
                ext,
            );
            write_atomic(&path, &bytes).await?;
            debug!(path = %path.display(), "image saved");
            img.path = Some(path);
        }
        let after = self.credits().await.ok().map(|c| c.credits);
        Ok(ImageResult {
            project,
            model_key: key.to_string(),
            images,
            credits_before: before,
            credits_after: after,
        })
    }

    /// Mint, build and send one image submit; refresh the session tokens once on 400/401.
    /// Every failure is unbilled (`Charged::No`).
    async fn send_image(
        &self,
        req: &ImageRequest,
        project: &str,
        refs: &[String],
    ) -> Result<String> {
        let outputs: Vec<(u32, String, String)> = (0..req.count)
            .map(|_| (seed(), payloads::client_id(), payloads::client_id()))
            .collect();
        let batch_id = payloads::client_id();
        let mut guard = self.live().await?;
        let live = guard
            .as_mut()
            .ok_or_else(|| Error::Browser("no browser".into()))?;
        let mut refreshed = false;
        loop {
            self.arm(live, Some(project)).await?;
            let token = live
                .page
                .mint(IMAGE_ACTION, Duration::from_secs(15))
                .await?;
            live.last_mint = Some(Instant::now());
            let payload = build_payload(&ImagePayload {
                project,
                token: token.expose(),
                prompt: &req.prompt,
                model_key: req.model.key(),
                aspect_slot: req.aspect.slot(),
                thinking_slot: req.thinking.slot(),
                size_slot: req.size.slot(),
                references: refs,
                outputs: &outputs,
                batch_id: &batch_id,
            });
            info!(
                count = req.count,
                refs = refs.len(),
                key = req.model.key(),
                "image submit"
            );
            let (status, text) = self
                .send(live, rpc::IMAGE, &payload, &format!("/project/{project}"))
                .await
                .map_err(unbilled)?;
            if status == 200 {
                return Ok(text);
            }
            live.tokens = None;
            if matches!(status, 400 | 401) && !refreshed {
                refreshed = true;
                continue;
            }
            return Err(image_http_error(status));
        }
    }
}

/// The key must be free: 0 credits on `tier`, or on every tier Flow lists when the tier is
/// unknown.
pub fn free_price(families: &[crate::models::Family], key: &str, tier: Option<u8>) -> Result<()> {
    let tiers = families
        .iter()
        .flat_map(|f| f.usages.iter())
        .find(|(k, _)| k == key)
        .map(|(_, t)| t)
        .ok_or_else(|| Error::Unsupported(format!("Flow's catalog has no key {key:?}")))?;
    let not_free =
        |why: String| Error::Unsupported(format!("{why}; flowtap only sends free image keys"));
    match tier {
        Some(t) => match tiers
            .iter()
            .find(|p| p.tier == i64::from(t))
            .map(|p| p.credits)
        {
            Some(Some(0)) => Ok(()),
            Some(Some(c)) => Err(not_free(format!("{key} costs {c} credits on tier {t}"))),
            Some(None) => Err(not_free(format!("{key} is not offered on tier {t}"))),
            None => Err(not_free(format!(
                "Flow's catalog lists no tier {t} price for {key}"
            ))),
        },
        None if !tiers.is_empty() && tiers.iter().all(|p| p.credits == Some(0)) => Ok(()),
        None => Err(not_free(format!(
            "the account tier is unknown and {key} is not free on every tier"
        ))),
    }
}

/// An HTTP status from the image submit as an error (all unbilled).
fn image_http_error(status: u16) -> Error {
    match status {
        401 | 403 => Error::SessionExpired(format!(
            "image generation answered HTTP {status}; run `flowtap session ensure`"
        )),
        429 => Error::RateLimited {
            detail: "image generation: HTTP 429".into(),
            retry_after_s: 60,
        },
        _ => Error::Network {
            detail: format!("image generation answered HTTP {status}"),
            charged: Charged::No,
        },
    }
}

/// Every error out of an image request is unbilled: the generation, the reference uploads
/// and a project creation are all free, so no outcome there is "may have spent".
fn free_outcome(e: Error) -> Error {
    const FREE: &str = "images, uploads and projects are free: nothing was billed";
    match e {
        Error::WireFormat(d) => Error::Rejected {
            code: None,
            reasons: vec!["wire_format".into()],
            detail: format!("Flow's reply was not understood ({d}); {FREE}"),
            charged: Charged::No,
        },
        Error::Indeterminate { detail } => Error::Network {
            detail: format!("{detail}; {FREE}"),
            charged: Charged::No,
        },
        Error::Timeout { detail, .. } => Error::Timeout {
            detail,
            charged: Charged::No,
        },
        other => unbilled(other),
    }
}

/// Nothing about an image submit is billed: a network error after the send stays unbilled.
fn unbilled(e: Error) -> Error {
    match e {
        Error::Network { detail, .. } => Error::Network {
            detail,
            charged: Charged::No,
        },
        Error::Captcha { detail, .. } => Error::Captcha {
            detail,
            charged: Charged::No,
        },
        Error::Rejected {
            code,
            reasons,
            detail,
            ..
        } => Error::Rejected {
            code,
            reasons,
            detail,
            charged: Charged::No,
        },
        other => other,
    }
}

/// Write `bytes` to `path` through a `.part` file and a rename.
async fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".part");
    let tmp = PathBuf::from(tmp);
    tokio::fs::write(&tmp, bytes).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

fn validate(req: &ImageRequest) -> Result<()> {
    if req.prompt.trim().is_empty() {
        return Err(Error::InvalidInput("the prompt is empty".into()));
    }
    if !(1..=MAX_COUNT).contains(&req.count) {
        return Err(Error::InvalidInput(format!("count must be 1-{MAX_COUNT}")));
    }
    if req.references.len() > MAX_REFERENCES {
        return Err(Error::InvalidInput(format!(
            "at most {MAX_REFERENCES} reference images"
        )));
    }
    if let Some(missing) = req
        .references
        .iter()
        .find(|r| !wire::is_uuid(r) && !Path::new(r).is_file())
    {
        return Err(Error::InvalidInput(format!(
            "reference {missing}: no such file (and not a Flow media id)"
        )));
    }
    Ok(())
}

fn image_error(text: &str) -> Error {
    let errs: Vec<_> = wire::rpc_errors(text)
        .into_iter()
        .filter(|e| e.rpcid == rpc::IMAGE)
        .collect();
    let Some(e) = errs.into_iter().next() else {
        return Error::WireFormat("ogiZ0b: no reply frame".into());
    };
    if e.reasons.iter().any(|r| r == wire::UNUSUAL_ACTIVITY) {
        return Error::Captcha {
            detail: "image generation refused as unusual activity".into(),
            charged: Charged::No,
        };
    }
    if e.reasons
        .iter()
        .any(|r| wire::SAFETY_REASONS.contains(&r.as_str()))
    {
        return Error::PolicyRefusal(e.reasons.join(", "));
    }
    match e.code {
        Some(wire::code::RESOURCE_EXHAUSTED) => Error::RateLimited {
            detail: "ogiZ0b: RPC status 8".into(),
            retry_after_s: 60,
        },
        Some(wire::code::UNAUTHENTICATED) => {
            Error::SessionExpired("ogiZ0b: unauthenticated; run `flowtap session ensure`".into())
        }
        code => Error::Rejected {
            code,
            reasons: e.reasons,
            detail: "Flow refused the image request".into(),
            charged: Charged::No,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQ_REFS: &str = include_str!("fixtures/ogiZ0b-request-refs.json");
    const REQ_NOREFS: &str = include_str!("fixtures/ogiZ0b-request-norefs.json");
    const REPLY: &str = include_str!("fixtures/ogiZ0b-reply-refs.txt");

    fn ids(v: &Value) -> (u32, String, String) {
        (
            u32::try_from(v[3].as_u64().unwrap()).unwrap(),
            v[12].as_str().unwrap().to_string(),
            v[13].as_str().unwrap().to_string(),
        )
    }

    #[test]
    fn payload_matches_flow_with_references() {
        let recorded: Value = serde_json::from_str(REQ_REFS).unwrap();
        let items = recorded[1].as_array().unwrap();
        let outputs: Vec<_> = items.iter().map(ids).collect();
        let refs = vec![
            "71103170-5fd3-465c-9a75-cba7f440cb37".to_string(),
            "493612d6-f868-46a3-92c5-9bae2a061f0a".to_string(),
        ];
        let built = build_payload(&ImagePayload {
            project: "00000000-0000-4000-8000-0000000000a1",
            token: "<TOKEN>",
            prompt: items[0][8][0][0][0].as_str().unwrap(),
            model_key: "BELUGA_THINKING_MED",
            aspect_slot: ImageAspect::Square.slot(),
            thinking_slot: Thinking::Low.slot(),
            size_slot: ImageSize::K1.slot(),
            references: &refs,
            outputs: &outputs,
            batch_id: recorded[4][0].as_str().unwrap(),
        });
        assert_eq!(built, recorded);
    }

    #[test]
    fn payload_matches_flow_without_references() {
        let recorded: Value = serde_json::from_str(REQ_NOREFS).unwrap();
        let outputs = vec![ids(&recorded[1][0])];
        let built = build_payload(&ImagePayload {
            project: "00000000-0000-4000-8000-0000000000a1",
            token: "<TOKEN>",
            prompt: recorded[1][0][8][0][0][0].as_str().unwrap(),
            model_key: "BELUGA_THINKING_MED",
            aspect_slot: ImageAspect::Portrait.slot(),
            thinking_slot: Thinking::Medium.slot(),
            size_slot: ImageSize::K4.slot(),
            references: &[],
            outputs: &outputs,
            batch_id: recorded[4][0].as_str().unwrap(),
        });
        assert_eq!(built, recorded);
    }

    #[test]
    fn reply_parses_two_images() {
        let frame = wire::frame_for(REPLY, rpc::IMAGE).unwrap();
        let imgs = parse_reply(&frame);
        assert_eq!(imgs.len(), 2);
        assert_eq!(imgs[0].media_id, "57ef8de2-7cd7-4f69-83be-4bae88cebbc1");
        assert_eq!(imgs[0].workflow_id, "ac03785c-666b-4981-a210-73b937bda5da");
        assert_eq!((imgs[0].width, imgs[0].height), (Some(1024), Some(1024)));
        let url = imgs[0].url.as_deref().unwrap();
        assert!(url.starts_with("https://flow-content.google/image/57ef8de2"));
        assert!(wire::is_allowed_media_host(url));
        // The signed URL never reaches JSON output.
        assert!(
            !serde_json::to_string(&imgs[0])
                .unwrap()
                .contains("flow-content")
        );
    }

    #[test]
    fn errors_map_to_unbilled_kinds() {
        let waf = ")]}'\n[[\"wrb.fr\",\"ogiZ0b\",null,null,null,[7,null,[[\"t\",[\"PUBLIC_ERROR_UNUSUAL_ACTIVITY\"]]]],\"generic\"]]\n";
        assert!(matches!(
            image_error(waf),
            Error::Captcha {
                charged: Charged::No,
                ..
            }
        ));
        let unsafe_ = ")]}'\n[[\"wrb.fr\",\"ogiZ0b\",null,null,null,[3,null,[[\"t\",[\"PUBLIC_ERROR_UNSAFE_GENERATION\"]]]],\"generic\"]]\n";
        assert!(matches!(image_error(unsafe_), Error::PolicyRefusal(_)));
        assert!(matches!(image_error(""), Error::WireFormat(_)));
    }

    #[test]
    fn options_parse_and_validate() {
        assert_eq!(
            "nano-banana-3".parse::<ImageModel>().unwrap().key(),
            "BELUGA_THINKING_MED"
        );
        assert_eq!(
            "pro".parse::<ImageModel>().unwrap(),
            ImageModel::NanoBananaPro
        );
        assert_eq!("16:9".parse::<ImageAspect>().unwrap().slot(), 3);
        assert_eq!("1k".parse::<ImageSize>().unwrap().slot(), 1);
        assert_eq!("high".parse::<Thinking>().unwrap().slot(), 4);
        assert!("4:3".parse::<ImageAspect>().is_err());
        let mut r = ImageRequest::new("a cloth");
        assert!(validate(&r).is_ok());
        r.count = 5;
        assert!(validate(&r).is_err());
        r.count = 1;
        r.prompt = " ".into();
        assert!(validate(&r).is_err());
    }

    #[test]
    fn output_paths() {
        let img = GeneratedImage {
            media_id: "m".into(),
            workflow_id: "w".into(),
            width: None,
            height: None,
            path: None,
            url: None,
        };
        let d = Path::new("/dl");
        assert_eq!(
            out_path(None, d, &img, 0, 1, "png"),
            PathBuf::from("/dl/image-m.png")
        );
        assert_eq!(
            out_path(Some(Path::new("/o/a.png")), d, &img, 0, 1, "jpg"),
            PathBuf::from("/o/a.png")
        );
        assert_eq!(
            out_path(Some(Path::new("/o/a.png")), d, &img, 1, 2, "jpg"),
            PathBuf::from("/o/a-2.png")
        );
        assert_eq!(
            out_path(Some(Path::new("/o")), d, &img, 0, 2, "jpg"),
            PathBuf::from("/o/m.jpg")
        );
        assert_eq!(seed() >> 31, 0);
    }

    fn fams(tiers: &[(i64, Option<u32>)]) -> Vec<crate::models::Family> {
        vec![crate::models::Family {
            key: "paper_volcano".into(),
            display_name: "Nano Banana 3".into(),
            enabled: true,
            usages: vec![(
                "BELUGA_THINKING_MED".into(),
                tiers
                    .iter()
                    .map(|(tier, credits)| crate::models::TierPrice {
                        tier: *tier,
                        credits: *credits,
                    })
                    .collect(),
            )],
        }]
    }

    #[test]
    fn only_free_keys_pass_the_price_guard() {
        let key = "BELUGA_THINKING_MED";
        let free = fams(&[(1, Some(0)), (2, Some(0)), (3, Some(0))]);
        assert!(free_price(&free, key, Some(2)).is_ok());
        assert!(free_price(&free, key, None).is_ok());
        // Priced on this tier, not offered, not listed, or an unknown key: refused.
        let priced = fams(&[(1, Some(0)), (2, Some(5))]);
        assert!(free_price(&priced, key, Some(2)).is_err());
        assert!(free_price(&priced, key, Some(1)).is_ok());
        // Unknown tier: free must hold on every tier.
        assert!(free_price(&priced, key, None).is_err());
        let pro = fams(&[(1, None), (2, None), (3, Some(0))]);
        assert!(free_price(&pro, key, Some(2)).is_err());
        assert!(free_price(&pro, key, None).is_err());
        assert!(free_price(&free, key, Some(4)).is_err());
        assert!(free_price(&free, "GEM_PIX_2", Some(2)).is_err());
        assert!(free_price(&fams(&[]), key, None).is_err());
    }

    #[test]
    fn http_and_rpc_errors_keep_their_kind_and_stay_unbilled() {
        assert!(matches!(image_http_error(401), Error::SessionExpired(_)));
        assert!(matches!(image_http_error(403), Error::SessionExpired(_)));
        assert!(matches!(image_http_error(429), Error::RateLimited { .. }));
        assert!(matches!(
            image_http_error(500),
            Error::Network {
                charged: Charged::No,
                ..
            }
        ));
        let net = unbilled(Error::Network {
            detail: "x".into(),
            charged: Charged::Maybe,
        });
        assert_eq!(net.charged(), Charged::No);
        let rpc = |code: i64| {
            format!(")]}}'\n[[\"wrb.fr\",\"ogiZ0b\",null,null,null,[{code}],\"generic\"]]\n")
        };
        assert!(matches!(image_error(&rpc(8)), Error::RateLimited { .. }));
        assert!(matches!(image_error(&rpc(16)), Error::SessionExpired(_)));
        assert!(matches!(
            image_error(&rpc(3)),
            Error::Rejected {
                charged: Charged::No,
                ..
            }
        ));
    }

    #[test]
    fn missing_reference_files_are_refused_up_front() {
        let mut r = ImageRequest::new("a cloth");
        r.references = vec!["/definitely/not/here.png".into()];
        assert!(matches!(validate(&r), Err(Error::InvalidInput(_))));
        r.references = vec!["AAAAAAAA-0000-0000-0000-000000000000".into()];
        assert!(validate(&r).is_ok());
    }

    #[tokio::test]
    async fn writes_are_atomic_and_directories_are_respected() {
        let dir = tempfile::tempdir().unwrap();
        let img = GeneratedImage {
            media_id: "m".into(),
            workflow_id: "w".into(),
            width: None,
            height: None,
            path: None,
            url: None,
        };
        // An existing directory whose name has a dot is still a directory.
        let dotted = dir.path().join("refs.v2");
        std::fs::create_dir(&dotted).unwrap();
        let p = out_path(Some(&dotted), dir.path(), &img, 0, 1, "jpg");
        assert_eq!(p, dotted.join("m.jpg"));
        write_atomic(&p, b"x").await.unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"x");
        assert!(!dotted.join("m.jpg.part").exists());
    }

    #[test]
    fn no_image_error_reads_as_maybe_charged() {
        let cases = [
            Error::WireFormat("ogiZ0b: no reply frame".into()),
            Error::Indeterminate {
                detail: "image upload answered HTTP 500".into(),
            },
            Error::Timeout {
                detail: "x".into(),
                charged: Charged::Maybe,
            },
            Error::Network {
                detail: "x".into(),
                charged: Charged::Maybe,
            },
            Error::SessionExpired("x".into()),
        ];
        for e in cases {
            let kind = e.kind();
            let mapped = free_outcome(e);
            assert_eq!(mapped.charged(), Charged::No, "{kind}");
        }
        assert!(matches!(
            free_outcome(Error::SessionExpired("x".into())),
            Error::SessionExpired(_)
        ));
    }
}
