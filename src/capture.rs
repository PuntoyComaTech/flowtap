//! `flowtap capture`: learn a submit shape from a request made in Flow's own UI.
//!
//! * Manual: a visible window opens on the project; the owner prepares the request in Flow
//!   (clip, references, prompt, model, resolution) and clicks Generate.
//! * Automatic (`--auto`, Omni edits): flowtap uploads the clip and references, waits until
//!   Flow has processed the clip, prepares the edit in the prompt bar headless and clicks
//!   Generate itself.
//!
//! Either way flowtap pauses Flow's batchexecute requests, picks the submit with
//! [`crate::ui::classify`] (failing closed on anything it cannot read), turns it into a
//! template (values replaced by placeholders, the token dropped) and cancels it so nothing
//! is spent (`--let-through`, manual only, lets the owner's click render). Later requests of
//! the same kind are then built from the template and sent through the ledger.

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
        let policy = crate::ui::CapturePolicy {
            billed: &rpc::BILLED,
            free_tokened: &crate::ui::FREE_TOKENED,
            abort,
        };
        let captured = crate::ui::capture_billed(&page, &policy, timeout, None).await;
        let captured = match captured {
            Ok(c) => c,
            Err(e) => {
                self.close().await;
                return Err(e);
            }
        };
        if abort {
            // The aborting capture closed its page; drop the browser so learn() starts clean.
            self.close().await;
        }
        self.learn(project, captured, abort).await
    }

    /// Capture Flow's Omni edit request without a person: upload the clip and the reference
    /// images, prepare the request in Flow's prompt bar (agent off, video, ingredients, the
    /// clip's aspect, 360p, the prompt), click Generate and cancel the request before it
    /// leaves the browser. Nothing is spent; the learned template then serves `edit`.
    ///
    /// # Errors
    /// Upload, session and UI errors; `Ui` when Flow's page does not match the steps.
    // The UI steps in the order a person takes them; splitting would hide that order.
    #[allow(clippy::too_many_lines)]
    pub async fn capture_edit_auto(
        &self,
        project: &str,
        spec: &AutoEdit,
        timeout: Duration,
    ) -> Result<CaptureResult> {
        if !crate::wire::is_uuid(project) {
            return Err(Error::InvalidInput("capture needs a project id".into()));
        }
        let info = crate::mp4::read_file(&spec.clip)?.ok_or_else(|| {
            Error::InvalidInput(format!("{}: not a readable mp4", spec.clip.display()))
        })?;
        if spec.references.len() > crate::models::max_references(Model::Omni12Flash, Mode::Edit) {
            return Err(Error::InvalidInput(
                "an Omni edit takes at most 5 reference images".into(),
            ));
        }
        // Flow shows an item under the name it was first uploaded with; a cached upload
        // keeps that name, whatever the local file is called now.
        let mut ref_titles = Vec::with_capacity(spec.references.len());
        for r in &spec.references {
            self.upload_image(r, project).await?;
            ref_titles.push(self.uploaded_name(r, project)?);
        }
        let up = self.upload_video(&spec.clip, project).await?;
        let clip_name = self.uploaded_name(&spec.clip, project)?;
        // A video is listed under its file name without the extension.
        let clip_title = std::path::Path::new(&clip_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&clip_name)
            .to_string();
        // Flow lists a clip's size and length once it has processed it; a clip still
        // processing is not attached as the edit source.
        self.wait_processed(project, &up.workflow_id).await?;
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
        tokio::time::sleep(Duration::from_secs(3)).await;
        let setup = crate::ui::EditSetup {
            clip_title: &clip_title,
            ref_titles: &ref_titles,
            prompt: &spec.prompt,
            portrait: info.height >= info.width,
        };
        let prepared = crate::ui::prepare_edit(&page, &setup).await;
        if let Err(e) = &prepared {
            let shot = self
                .cfg
                .templates_dir()
                .join("captures")
                .join(format!("ui-failure-{}.png", uuid::Uuid::new_v4()));
            if crate::ui::screenshot(&page, &shot).await.is_ok() {
                tracing::warn!(error = %e, screenshot = %shot.display(), "automated capture step failed");
            }
        }
        let captured = match prepared {
            Ok(()) => {
                crate::ui::capture_billed(
                    &page,
                    // An automated capture exempts nothing: any other token-bearing
                    // request is held and refused too.
                    &crate::ui::CapturePolicy {
                        billed: &rpc::BILLED,
                        free_tokened: &[],
                        abort: true,
                    },
                    timeout,
                    Some(crate::ui::CLICK_GENERATE_JS),
                )
                .await
            }
            Err(e) => Err(e),
        };
        let captured = match captured {
            Ok(c) => c,
            Err(e) => {
                self.close().await;
                return Err(e);
            }
        };
        tracing::info!(rpc = %captured.rpcid, "captured Flow's submit and cancelled it");
        if captured.rpcid != rpc::EDIT {
            self.close().await;
            return Err(Error::Ui(format!(
                "Flow sent {} instead of an edit (jIps6): the clip was not attached as the source; nothing was saved or spent",
                captured.rpcid
            )));
        }
        // The aborting capture closed its page; drop the browser so learn() starts clean.
        self.close().await;
        self.learn(project, captured, true).await
    }

    /// The name a file was uploaded into `project` under (the ledger's upload cache), else
    /// its own file name.
    fn uploaded_name(&self, path: &std::path::Path, project: &str) -> Result<String> {
        let sha = crate::ledger::file_sha256(&std::fs::read(path)?);
        if let Some(name) = self.ledger.upload_name(&sha, project)? {
            return Ok(name);
        }
        path.file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
            .ok_or_else(|| Error::InvalidInput(format!("{}: no file name", path.display())))
    }

    /// Turn a captured submit into a template (or a raw capture file for an unknown kind).
    async fn learn(
        &self,
        project: &str,
        captured: crate::ui::CapturedCall,
        abort: bool,
    ) -> Result<CaptureResult> {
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
        // Keep the request as Flow sent it (token removed) next to the template, for audits.
        let raw_dir = self.cfg.templates_dir().join("captures");
        std::fs::create_dir_all(&raw_dir)?;
        let raw = redact_tokens(&captured.payload);
        std::fs::write(
            raw_dir.join(format!(
                "{}-{}.raw.json",
                captured.rpcid,
                crate::ledger::now_rfc3339().replace(':', "")
            )),
            serde_json::to_string_pretty(&raw)?,
        )?;
        let (mut payload, report) = template::templatize(&captured.payload, &known);
        if captured.rpcid == rpc::EDIT {
            pin_edit_span(&mut payload, &captured.payload);
        }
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

/// A copy of `v` with every reCAPTCHA token replaced by `<TOKEN>`.
fn redact_tokens(v: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::Array(a)
            if a.len() == 2
                && a[1] == json!(1)
                && a[0].as_str().is_some_and(crate::wire::looks_like_token) =>
        {
            json!(["<TOKEN>", 1])
        }
        Value::Array(a) => Value::Array(a.iter().map(redact_tokens).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| (k.clone(), redact_tokens(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The clip, references and prompt of an automated edit capture.
#[derive(Debug, Clone)]
pub struct AutoEdit {
    pub clip: PathBuf,
    pub references: Vec<PathBuf>,
    pub prompt: String,
}

/// Flow's edit entry names its source as `[null, workflow, 0, end frame, null, [], [s, ns]]`
/// (measured 2026-12-11) and ends with a one-int list that is not the duration (`[4]` for a
/// 6 s clip). The span must follow each new source; the trailing list stays as captured.
fn pin_edit_span(tpl: &mut serde_json::Value, captured: &serde_json::Value) {
    use serde_json::Value;
    let Some(entry) = tpl.pointer_mut("/0/0").and_then(Value::as_array_mut) else {
        return;
    };
    if let Some(src) = entry.first_mut().and_then(Value::as_array_mut)
        && src.get(1) == Some(&json!("{{SOURCE_WORKFLOW}}"))
        && src.len() >= 7
    {
        if src[3].is_u64() {
            src[3] = json!("{{SOURCE_END_FRAME}}");
        }
        // `[seconds, nanos]`; JSPB drops a zero nanos, so a whole-second clip is `[seconds]`.
        if src[6]
            .as_array()
            .is_some_and(|l| (1..=2).contains(&l.len()) && l.iter().all(Value::is_u64))
        {
            src[6] = json!("{{SOURCE_LENGTH}}");
        }
    }
    let last = entry.len().saturating_sub(1);
    if entry.get(last) == Some(&json!(["{{DURATION}}"]))
        && let Some(orig) = captured.pointer(&format!("/0/0/{last}"))
    {
        entry[last] = orig.clone();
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
    fn recorded_edit_becomes_a_reusable_template() {
        // Flow's own jIps6 (token and project redacted), captured 2026-12-11.
        // A token-length stand-in for the redacted reCAPTCHA token.
        let token = "t".repeat(300);
        let captured: serde_json::Value = serde_json::from_str(
            &include_str!("fixtures/jIps6-request.json").replace("<TOKEN>", &token),
        )
        .unwrap();
        let wf = "913f2f73-c225-4d30-8455-d3e43f437484";
        let refs = [
            "a5cf992a-b966-442c-859f-30a3e8bacf81",
            "95a7cf9a-a9c6-4a17-86ff-e9ff0a521edd",
            "57ef8de2-7cd7-4f69-83be-4bae88cebbc1",
        ];
        let mut known = KnownIds {
            project: "00000000-0000-4000-8000-0000000000a1".into(),
            ..Default::default()
        };
        pin_edit_ids(
            &captured,
            Some("/project/x"),
            &[(wf.into(), "67a7110f-b28e-4ad5-b3eb-d4befd489301".into())],
            &mut known,
        );
        assert_eq!(known.image_media, refs.map(String::from).to_vec());
        let (mut tpl, report) = crate::template::templatize(&captured, &known);
        pin_edit_span(&mut tpl, &captured);
        assert!(report.source_workflow_found && report.prompt_found && report.token_found);
        assert_eq!(
            report.model_key.as_deref(),
            Some("macaron_cookie_edit_360p")
        );
        assert_eq!(
            tpl[0][0][0],
            json!([
                null,
                "{{SOURCE_WORKFLOW}}",
                0,
                "{{SOURCE_END_FRAME}}",
                null,
                [],
                "{{SOURCE_LENGTH}}"
            ])
        );
        // The trailing [4] is not the clip's duration: it stays as Flow sent it.
        assert_eq!(tpl[0][0][12], json!([4]));
        let t = Template {
            rpc: "jIps6".into(),
            action: "VIDEO_GENERATION".into(),
            source_path: "/project/{{PROJECT}}".into(),
            origin: Origin::Captured,
            note: String::new(),
            fixed_refs: None,
            payload: tpl,
        };
        // Rendering the same values gives back Flow's request, client ids aside.
        let vars = crate::template::Vars {
            project: "00000000-0000-4000-8000-0000000000a1".into(),
            token: token.clone(),
            prompt: captured[0][0][1][2][0][0][0].as_str().unwrap().into(),
            model_key: "macaron_cookie_edit_360p".into(),
            aspect: 1,
            duration: Some(6),
            source_workflow: Some(wf.into()),
            source_media: Some("67a7110f-b28e-4ad5-b3eb-d4befd489301".into()),
            source_length: Some((6, 100_000_000)),
            refs: refs.map(String::from).to_vec(),
            ..Default::default()
        };
        let mut out = t.render(&vars).map_err(|e| e.to_string()).unwrap();
        let mut want = captured.clone();
        for p in ["/0/0/4/4", "/0/0/4/5", "/2/0"] {
            *out.pointer_mut(p).unwrap() = json!("ID");
            *want.pointer_mut(p).unwrap() = json!("ID");
        }
        assert_eq!(out, want);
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
