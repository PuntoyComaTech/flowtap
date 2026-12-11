//! `flowtap capture`: learn a submit shape from the owner's own request in Flow's UI.
//!
//! A visible window opens on the project. The owner prepares the request in Flow as usual
//! (upload the clip, attach references, write a prompt, pick the model and resolution) and
//! clicks Generate. flowtap pauses that request, turns it into a template (values replaced by
//! placeholders, the token dropped) and, by default, cancels it so nothing is spent. Later
//! requests of the same kind are then built from the template and sent directly.

use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use serde_json::json;

use crate::browser::Visibility;
use crate::error::{Error, Result};
use crate::flow::Flow;
use crate::models::{Mode, Model};
use crate::payloads::rpc;
use crate::template::{self, KnownIds, Origin, Template, TemplatizeReport};

/// What a capture produced.
#[derive(Debug, Clone, Serialize)]
pub struct CaptureResult {
    pub rpc: String,
    pub mode: Option<Mode>,
    pub model: Option<Model>,
    pub template_path: Option<PathBuf>,
    pub report: TemplatizeReport,
    pub aborted: bool,
}

fn mode_of(rpcid: &str) -> Option<Mode> {
    match rpcid {
        rpc::EDIT => Some(Mode::Edit),
        rpc::R2V => Some(Mode::R2v),
        rpc::I2V => Some(Mode::I2v),
        rpc::T2V => Some(Mode::T2v),
        _ => None,
    }
}

fn model_of(key: Option<&str>) -> Option<Model> {
    let k = key?;
    if k.starts_with("macaron_cookie") {
        Some(Model::Omni12Flash)
    } else if k.starts_with("veo_3_1") && k.contains("lite") {
        Some(Model::Veo31Lite)
    } else {
        None
    }
}

impl Flow {
    /// Capture one submit from Flow's UI in a visible window. `abort` cancels it ($0).
    pub async fn capture(&self, project: &str, abort: bool, timeout: Duration) -> Result<CaptureResult> {
        if !crate::wire::is_uuid(project) {
            return Err(Error::InvalidInput("capture needs a project id".into()));
        }
        self.relaunch(Visibility::Visible).await?;
        let page = {
            let guard = self.live().await?;
            let live = guard.as_ref().ok_or_else(|| Error::Browser("no browser".into()))?;
            live.page.clone()
        };
        page.goto(&format!("{}/project/{project}", self.cfg.flow.origin), Duration::from_secs(60)).await?;
        eprintln!(
            "flowtap: in the window, prepare the request in Flow (clip, references, prompt, model, resolution) and click Generate.\n\
             flowtap will {} it and learn its shape. Waiting up to {} s.",
            if abort { "cancel (nothing is spent)" } else { "let through (Flow bills it as usual)" },
            timeout.as_secs()
        );
        let captured = crate::ui::capture_billed(&page, abort, timeout, &rpc::BILLED).await;
        let captured = match captured {
            Ok(c) => c,
            Err(e) => {
                self.close().await;
                return Err(e);
            }
        };
        // Learn which ids are what from the project listing.
        let items = self.media(project).await.unwrap_or_default();
        let known = KnownIds {
            project: project.to_string(),
            video_workflows: items.iter().filter(|i| i.kind == "video").map(|i| i.workflow_id.clone()).collect(),
            video_media: items.iter().filter(|i| i.kind == "video").map(|i| i.media_id.clone()).collect(),
            image_media: items.iter().filter(|i| i.kind == "image").map(|i| i.media_id.clone()).collect(),
        };
        self.close().await;
        let (payload, report) = template::templatize(&captured.payload, &known);
        let mode = mode_of(&captured.rpcid);
        let model = model_of(report.model_key.as_deref());
        let mut path = None;
        if let (Some(mode), Some(model)) = (mode, model) {
            let mut source_path = captured.source_path.clone().unwrap_or_else(|| "/project/{{PROJECT}}".into());
            source_path = source_path.replace(project, "{{PROJECT}}");
            for m in &known.video_media {
                source_path = source_path.replace(m.as_str(), "{{SOURCE_MEDIA}}");
            }
            let t = Template {
                rpc: captured.rpcid.clone(),
                action: "VIDEO_GENERATION".into(),
                source_path,
                origin: Origin::Captured,
                note: format!("captured from Flow's UI on {}", crate::ledger::now_rfc3339()),
                fixed_refs: if contains_each(&payload) { None } else { Some(report.references) },
                payload,
            };
            path = Some(template::save(&self.cfg.templates_dir(), mode, model, &t)?);
        } else {
            // Unknown kind: keep the shape (no token) for inspection.
            let dir = self.cfg.templates_dir().join("captures");
            std::fs::create_dir_all(&dir)?;
            let p = dir.join(format!("{}-{}.json", captured.rpcid, uuid::Uuid::new_v4()));
            std::fs::write(&p, serde_json::to_string_pretty(&json!({ "rpc": captured.rpcid, "payload": payload, "report": report }))?)?;
            path = path.or(Some(p));
        }
        Ok(CaptureResult { rpc: captured.rpcid, mode, model, template_path: path, report, aborted: abort })
    }
}

fn contains_each(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Object(o) => o.contains_key("$each"),
        serde_json::Value::Array(a) => a.iter().any(contains_each),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(mode_of("jIps6"), Some(Mode::Edit));
        assert_eq!(mode_of("fZytfe"), None);
        assert_eq!(model_of(Some("macaron_cookie_edit_360p")), Some(Model::Omni12Flash));
        assert_eq!(model_of(Some("veo_3_1_r2v_lite")), Some(Model::Veo31Lite));
        assert_eq!(model_of(Some("abra_edit")), None);
        assert!(contains_each(&json!([1, [{"$each": "REFS"}]])));
    }
}
