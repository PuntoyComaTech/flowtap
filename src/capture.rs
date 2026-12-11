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
    pub async fn capture(
        &self,
        project: &str,
        abort: bool,
        timeout: Duration,
    ) -> Result<CaptureResult> {
        if !crate::wire::is_uuid(project) {
            return Err(Error::InvalidInput("capture needs a project id".into()));
        }
        self.relaunch(Visibility::Visible).await?;
        let page = {
            let guard = self.live().await?;
            let live = guard
                .as_ref()
                .ok_or_else(|| Error::Browser("no browser".into()))?;
            live.page.clone()
        };
        page.goto(
            &format!("{}/project/{project}", self.cfg.flow.origin),
            Duration::from_secs(60),
        )
        .await?;
        eprintln!(
            "flowtap: in the window, prepare the request in Flow (clip, references, prompt, model, resolution) and click Generate.\n\
             flowtap will {} it and learn its shape. Waiting up to {} s.",
            if abort {
                "cancel (nothing is spent)"
            } else {
                "let through (Flow bills it as usual)"
            },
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
        let mut known = KnownIds {
            project: project.to_string(),
            video_workflows: items
                .iter()
                .filter(|i| i.kind == "video")
                .map(|i| i.workflow_id.clone())
                .collect(),
            video_media: items
                .iter()
                .filter(|i| i.kind == "video")
                .map(|i| i.media_id.clone())
                .collect(),
            image_media: items
                .iter()
                .filter(|i| i.kind == "image")
                .map(|i| i.media_id.clone())
                .collect(),
        };
        if captured.rpcid == rpc::EDIT {
            let pairs: Vec<(String, String)> = items
                .iter()
                .map(|i| (i.workflow_id.clone(), i.media_id.clone()))
                .collect();
            pin_edit_ids(
                &captured.payload,
                captured.source_path.as_deref(),
                &pairs,
                &mut known,
            );
        }
        self.close().await;
        let (payload, report) = template::templatize(&captured.payload, &known);
        let mode = mode_of(&captured.rpcid);
        let model = model_of(report.model_key.as_deref());
        let mut path = None;
        if let (Some(mode), Some(model)) = (mode, model) {
            let mut source_path = captured
                .source_path
                .clone()
                .unwrap_or_else(|| "/project/{{PROJECT}}".into());
            source_path = source_path.replace(project, "{{PROJECT}}");
            for m in &known.video_media {
                source_path = source_path.replace(m.as_str(), "{{SOURCE_MEDIA}}");
            }
            let t = Template {
                rpc: captured.rpcid.clone(),
                action: "VIDEO_GENERATION".into(),
                source_path,
                origin: Origin::Captured,
                note: format!(
                    "captured from Flow's UI on {}",
                    crate::ledger::now_rfc3339()
                ),
                fixed_refs: if contains_each(&payload) {
                    None
                } else {
                    Some(report.references)
                },
                payload,
            };
            path = Some(template::save(&self.cfg.templates_dir(), mode, model, &t)?);
        } else {
            // Unknown kind: keep the shape (no token) for inspection.
            let dir = self.cfg.templates_dir().join("captures");
            std::fs::create_dir_all(&dir)?;
            let p = dir.join(format!("{}-{}.json", captured.rpcid, uuid::Uuid::new_v4()));
            std::fs::write(
                &p,
                serde_json::to_string_pretty(
                    &json!({ "rpc": captured.rpcid, "payload": payload, "report": report }),
                )?,
            )?;
            path = path.or(Some(p));
        }
        Ok(CaptureResult {
            rpc: captured.rpcid,
            mode,
            model,
            template_path: path,
            report,
            aborted: abort,
        })
    }
}

/// Flow's edit request names its source clip at `entry[0][1]` (a workflow id) and its
/// reference images at `entry[8][*][1]` (gflow-cli's request check reads them there). Pin
/// those by position, whatever the listing says the items are: an uploaded clip may carry no
/// model key in the listing.
fn pin_edit_ids(
    payload: &serde_json::Value,
    source_path: Option<&str>,
    pairs: &[(String, String)],
    known: &mut KnownIds,
) {
    let entry = crate::wire::at(payload, &[0, 0]);
    let unpin = |k: &mut KnownIds, id: &str| {
        k.video_workflows.retain(|x| x != id);
        k.video_media.retain(|x| x != id);
        k.image_media.retain(|x| x != id);
    };
    if let Some(wf) = entry
        .and_then(|e| crate::wire::at(e, &[0, 1]))
        .and_then(serde_json::Value::as_str)
    {
        unpin(known, wf);
        known.video_workflows.push(wf.to_string());
        let media = pairs
            .iter()
            .find(|(w, _)| w == wf)
            .map(|(_, m)| m.clone())
            .or_else(|| {
                source_path
                    .and_then(|p| p.split("/edit/").nth(1))
                    .map(|m| m.trim_matches('/').to_string())
            });
        if let Some(m) = media.filter(|m| crate::wire::is_uuid(m)) {
            unpin(known, &m);
            known.video_media.push(m);
        }
    }
    if let Some(refs) = entry
        .and_then(|e| e.get(8))
        .and_then(serde_json::Value::as_array)
    {
        for r in refs {
            if let Some(id) = r.get(1).and_then(serde_json::Value::as_str) {
                unpin(known, id);
                known.image_media.push(id.to_string());
            }
        }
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
    fn edit_ids_are_pinned_by_position() {
        let wf = "11111111-1111-1111-1111-111111111111";
        let media = "22222222-2222-2222-2222-222222222222";
        let r1 = "33333333-3333-3333-3333-333333333333";
        let payload = json!([[[
            [null, wf],
            [null, null, [[["x y"]]]],
            "macaron_cookie_edit_360p",
            1,
            null,
            [
                null,
                media,
                null,
                null,
                "AAAAAAAA-0000-0000-0000-000000000001"
            ],
            null,
            null,
            [[null, r1]]
        ]]]);
        // The listing calls the uploaded clip an image (no model key) and knows no reference.
        let mut known = KnownIds {
            project: "P".into(),
            image_media: vec![media.into()],
            ..Default::default()
        };
        pin_edit_ids(
            &payload,
            Some("/project/P/edit/22222222-2222-2222-2222-222222222222"),
            &[],
            &mut known,
        );
        assert_eq!(known.video_workflows, vec![wf.to_string()]);
        assert_eq!(known.video_media, vec![media.to_string()]);
        assert_eq!(known.image_media, vec![r1.to_string()]);
        let (tpl, report) = crate::template::templatize(&payload, &known);
        assert!(report.source_workflow_found && report.source_media_found);
        assert_eq!(
            tpl[0][0][8],
            json!({"$each": "REFS", "item": [null, "{{REF}}"], "empty": null})
        );
    }

    #[test]
    fn kinds() {
        assert_eq!(mode_of("jIps6"), Some(Mode::Edit));
        assert_eq!(mode_of("fZytfe"), None);
        assert_eq!(
            model_of(Some("macaron_cookie_edit_360p")),
            Some(Model::Omni12Flash)
        );
        assert_eq!(model_of(Some("veo_3_1_r2v_lite")), Some(Model::Veo31Lite));
        assert_eq!(model_of(Some("abra_edit")), None);
        assert!(contains_each(&json!([1, [{"$each": "REFS"}]])));
    }
}
