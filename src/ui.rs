//! The UI steps that have no direct request: uploading a video through Flow's own uploader,
//! and capturing the submit Flow's app sends (to learn a request shape).

use std::path::Path;
use std::time::Duration;

use base64::Engine;
use serde::Serialize;
use serde_json::{Value, json};

use crate::browser::Page;
use crate::cdp::Cdp;
use crate::error::{Error, Result};

/// Where Flow keeps the owner's one-time video upload acceptance (browser localStorage).
pub const VIDEO_CONSENT_KEY: &str = "flow-video-upload-consent-dismissed";
/// Flow's REST video upload path.
pub const VIDEO_UPLOAD_MARKER: &str = "/upload/v1/flow/upload/video/";

/// A video uploaded into a project, in batchexecute coordinates.
#[derive(Debug, Clone, Serialize)]
pub struct UploadedVideo {
    pub media_id: String,
    pub workflow_id: String,
}

/// Read Flow's upload reply. The REST reply names the ids opposite to batchexecute
/// (measured by gflow-cli): REST `media.workflowId` is the batchexecute media id, REST
/// `mediaId` / `media.name` the batchexecute workflow id.
pub fn parse_video_upload_reply(raw: &str, project_id: &str) -> Option<UploadedVideo> {
    let v: Value = serde_json::from_str(raw.trim()).ok()?;
    let media = v.get("media");
    let workflow = v
        .get("mediaId")
        .or_else(|| media.and_then(|m| m.get("name")))
        .and_then(Value::as_str)?;
    let media_id = media
        .and_then(|m| m.get("workflowId"))
        .or_else(|| v.get("workflowId"))
        .and_then(Value::as_str)?;
    let workflow = workflow.rsplit('/').next().unwrap_or(workflow);
    if !crate::wire::is_uuid(media_id)
        || !crate::wire::is_uuid(workflow)
        || media_id.eq_ignore_ascii_case(project_id)
    {
        return None;
    }
    Some(UploadedVideo {
        media_id: media_id.to_string(),
        workflow_id: workflow.to_string(),
    })
}

const CLICK_ADD_JS: &str = r"(() => {
  const icon = el => [...el.querySelectorAll('mat-icon, i, span')].some(i => i.textContent.trim() === 'add');
  const btn = [...document.querySelectorAll('button')].find(b => !b.closest('flow-prompt-box') && icon(b) && b.offsetParent !== null);
  if (!btn) return 'missing';
  btn.click();
  return 'ok';
})()";

const CLICK_UPLOAD_ITEM_JS: &str = r#"(() => {
  const item = [...document.querySelectorAll('.cdk-overlay-pane [role="menuitem"]')]
    .find(m => [...m.querySelectorAll('mat-icon, i, span')].some(i => i.textContent.trim() === 'upload'));
  if (!item) return 'wait';
  item.click();
  return 'ok';
})()"#;

const CONSENT_OPEN_JS: &str = "!!document.querySelector('flow-upload-consent-dialog')";

async fn poll_js(page: &Page, js: &str, want: &str, timeout: Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let v = page.eval(js).await?;
        if v.as_str() == Some(want) {
            return Ok(());
        }
        if tokio::time::Instant::now() > deadline {
            return Err(Error::Ui(format!(
                "Flow's page did not reach the expected state ({})",
                v.as_str().unwrap_or("?")
            )));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Upload a local video through Flow's own toolbar uploader on a project page.
///
/// The page must already be on `/project/<id>`. Requires the owner's recorded acceptance of
/// Flow's upload terms in this profile; flowtap never clicks that dialog.
// One event loop over the upload's network events; splitting it would split that loop.
#[allow(clippy::too_many_lines)]
pub async fn upload_video(page: &Page, project_id: &str, path: &Path) -> Result<UploadedVideo> {
    if page.local_storage_get(VIDEO_CONSENT_KEY).await?.as_deref() != Some("true") {
        return Err(Error::UploadTermsRequired(
            "Flow asks the account owner once to confirm they hold the rights to uploaded videos; \
             the owner runs `flowtap session accept-upload-terms` (see README)"
                .into(),
        ));
    }
    let abs = std::fs::canonicalize(path)?;
    let size = std::fs::metadata(&abs)?.len();
    let cdp: &Cdp = page.cdp();
    let mut events = cdp.events();
    page.call("Network.enable", json!({ "maxPostDataSize": 0 }))
        .await?;
    page.call(
        "Page.setInterceptFileChooserDialog",
        json!({ "enabled": true }),
    )
    .await?;

    let result = async {
        // The project page renders its toolbar a moment after navigation.
        poll_js(page, CLICK_ADD_JS, "ok", Duration::from_secs(20))
            .await
            .map_err(|_| Error::Ui("Flow's toolbar add button was not found (UI changed?)".into()))?;
        poll_js(page, CLICK_UPLOAD_ITEM_JS, "ok", Duration::from_secs(8)).await?;
        let chooser = Cdp::wait_event(&mut events, "Page.fileChooserOpened", Some(&page.session_id), Duration::from_secs(10), |_| true).await?;
        let node = chooser.get("backendNodeId").and_then(Value::as_i64).ok_or_else(|| Error::Ui("file chooser without an input node".into()))?;
        page.call("DOM.setFileInputFiles", json!({ "files": [abs.to_string_lossy()], "backendNodeId": node })).await?;

        let timeout = Duration::from_secs(90 + size / 500_000);
        let deadline = tokio::time::Instant::now() + timeout;
        let mut upload_requests: Vec<String> = Vec::new();
        let mut last_consent_check = tokio::time::Instant::now();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(Error::Timeout {
                    detail: "Flow's video upload did not answer in time; check the project before uploading again".into(),
                    charged: crate::error::Charged::No,
                });
            }
            if last_consent_check.elapsed() > Duration::from_secs(1) {
                last_consent_check = tokio::time::Instant::now();
                if page.eval(CONSENT_OPEN_JS).await?.as_bool() == Some(true) {
                    return Err(Error::UploadTermsRequired(
                        "Flow opened its upload-terms dialog; the owner must accept it (`flowtap session accept-upload-terms`)".into(),
                    ));
                }
            }
            let ev = match tokio::time::timeout(remaining.min(Duration::from_secs(1)), events.recv()).await {
                Ok(Ok(ev)) => ev,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) | Err(_) => continue,
                Ok(Err(_)) => return Err(Error::Browser("DevTools connection closed".into())),
            };
            if ev.session_id.as_deref() != Some(&page.session_id) {
                continue;
            }
            match ev.method.as_str() {
                "Network.responseReceived" => {
                    let url = ev.params.pointer("/response/url").and_then(Value::as_str).unwrap_or_default();
                    if url.contains(VIDEO_UPLOAD_MARKER) {
                        let status = ev.params.pointer("/response/status").and_then(Value::as_i64).unwrap_or(0);
                        if status >= 400 {
                            return Err(Error::Rejected {
                                code: Some(status),
                                reasons: vec![],
                                detail: format!("Flow's video upload answered HTTP {status}"),
                                charged: crate::error::Charged::No,
                            });
                        }
                        if let Some(id) = ev.params.get("requestId").and_then(Value::as_str) {
                            upload_requests.push(id.to_string());
                        }
                    }
                }
                "Network.loadingFinished" => {
                    let id = ev.params.get("requestId").and_then(Value::as_str).unwrap_or_default();
                    if upload_requests.iter().any(|r| r == id) {
                        let body = page.call("Network.getResponseBody", json!({ "requestId": id })).await?;
                        let text = match body.get("base64Encoded").and_then(Value::as_bool) {
                            Some(true) => String::from_utf8_lossy(
                                &base64::engine::general_purpose::STANDARD
                                    .decode(body.get("body").and_then(Value::as_str).unwrap_or_default())
                                    .unwrap_or_default(),
                            )
                            .into_owned(),
                            _ => body.get("body").and_then(Value::as_str).unwrap_or_default().to_string(),
                        };
                        // A resumable upload first answers 200 with an empty body.
                        if text.trim_start().starts_with('{') {
                            return parse_video_upload_reply(&text, project_id).ok_or_else(|| {
                                Error::WireFormat("Flow's upload reply carries no media/workflow ids flowtap can bind".into())
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }
    .await;
    let _ = page
        .call(
            "Page.setInterceptFileChooserDialog",
            json!({ "enabled": false }),
        )
        .await;
    result
}

/// What the automated capture puts in Flow's prompt bar.
#[derive(Debug, Clone)]
pub struct EditSetup<'a> {
    /// Title Flow shows for the uploaded clip (the file name without its extension).
    pub clip_title: &'a str,
    /// Titles of the reference images (an uploaded image keeps its file name).
    pub ref_titles: &'a [String],
    pub prompt: &'a str,
    /// 9:16 (true) or 16:9.
    pub portrait: bool,
}

/// The desktop viewport the automated steps run in (Flow's mobile layout differs).
pub const DESKTOP_VIEWPORT: (u32, u32) = (1300, 950);

/// Shared page helpers for the automated steps. Selectors use classes, roles and Material
/// icon names, never visible labels (the account's UI language varies).
const HELPERS_JS: &str = r"
const ftIcon = (el, name) => [...el.querySelectorAll('mat-icon, i')].some(i => i.textContent.trim() === name);
const ftVisible = el => !!el && el.offsetParent !== null;
const ftClickable = el => el.closest('button, [role=button], [role=tab], [role=radio], [role=option], mat-button-toggle') || el;
const ftOverlay = () => document.querySelector('.cdk-overlay-container');
";

fn js(body: &str) -> String {
    format!("(async () => {{ {HELPERS_JS}\n{body}\n}})()")
}

/// Close the agent side panel and switch the prompt bar's agent off, so the bar sends
/// generation requests directly with explicit settings.
const AGENT_OFF_JS: &str = r"
const close = [...document.querySelectorAll('button')].find(b => ftVisible(b) && ftIcon(b, 'right_panel_close'));
if (close) { close.click(); await new Promise(r => setTimeout(r, 800)); }
const sw = [...document.querySelectorAll('button.switch[aria-pressed]')].find(b => ftVisible(b) && (ftIcon(b, 'spark') || ftIcon(b, 'spark_off')));
if (!sw) return 'no_switch';
if (sw.getAttribute('aria-pressed') === 'true') { sw.click(); await new Promise(r => setTimeout(r, 800)); }
return document.querySelector('flow-prompt-box button.settings-trigger-button') ? 'ok' : 'no_settings';
";

/// Open the settings popover and pick video, ingredients, the aspect and 360p.
fn settings_js(portrait: bool) -> String {
    let crop = if portrait { "crop_9_16" } else { "crop_16_9" };
    js(&format!(
        r"
const sleep = ms => new Promise(r => setTimeout(r, ms));
const trigger = [...document.querySelectorAll('flow-prompt-box button.settings-trigger-button')].find(ftVisible);
if (!trigger) return 'no_trigger';
trigger.click();
await sleep(900);
const pickIcon = async (name) => {{
  const el = [...ftOverlay().querySelectorAll('mat-icon')].find(i => ftVisible(i) && i.textContent.trim() === name);
  if (!el) return false;
  ftClickable(el).click();
  await sleep(500);
  return true;
}};
if (!await pickIcon('videocam')) return 'no_video_tab';
await pickIcon('chrome_extension');
if (!await pickIcon('{crop}')) return 'no_aspect';
const res = [...ftOverlay().querySelectorAll('*')].find(e => e.children.length === 0 && ftVisible(e) && e.textContent.trim() === '360p');
if (!res) return 'no_360p';
ftClickable(res).click();
await sleep(500);
return 'ok';
"
    ))
}

/// Add one project item (by its title) to the prompt through the bar's add menu.
fn add_item_js(title: &str) -> String {
    let t = serde_json::to_string(title).unwrap_or_else(|_| "\"\"".into());
    js(&format!(
        r"
const sleep = ms => new Promise(r => setTimeout(r, ms));
const chips = () => document.querySelectorAll('flow-prompt-box button.chip-container').length;
const before = chips();
const trigger = [...document.querySelectorAll('flow-prompt-box button.add-menu-trigger')].find(ftVisible);
if (!trigger) return 'no_add_trigger';
trigger.click();
await sleep(1200);
const want = {t};
const item = [...ftOverlay().querySelectorAll('button[role=option].asset-item')]
  .find(b => {{ const tt = b.querySelector('.asset-title'); return tt && tt.textContent.trim() === want; }});
if (!item) return 'missing';
item.click();
// Activating an item adds it at once; a picker that shows a detail pane instead needs its
// add button.
for (let i = 0; i < 40; i++) {{
  await sleep(250);
  if (chips() > before) return 'ok';
  const add = [...ftOverlay().querySelectorAll('button.detail-add-to-prompt-btn')].find(b => ftVisible(b) && !b.disabled);
  if (add) {{ add.click(); await sleep(900); return chips() > before ? 'ok' : 'not_added'; }}
}}
return 'not_added';
"
    ))
}

const CLEAR_DRAFT_JS: &str = r"
const clear = [...document.querySelectorAll('flow-prompt-box button.clear-button')].find(ftVisible);
if (clear) { clear.click(); await new Promise(r => setTimeout(r, 800)); }
return document.querySelectorAll('flow-prompt-box button.chip-container').length === 0 ? 'ok' : 'draft_kept';
";

const FOCUS_PROMPT_JS: &str = r"
const pm = [...document.querySelectorAll('.ProseMirror')].find(ftVisible);
if (!pm) return 'no_prompt';
pm.focus();
return 'ok';
";

/// Click the prompt bar's generate button.
pub const CLICK_GENERATE_JS: &str = r"(() => {
  const b = [...document.querySelectorAll('flow-prompt-box button.generate-icon-button')].find(b => b.offsetParent !== null && !b.disabled);
  if (!b) return 'no_generate';
  b.click();
  return 'ok';
})()";

async fn step(page: &Page, script: &str, what: &str) -> Result<()> {
    let v = page.eval_timeout(script, Duration::from_secs(60)).await?;
    match v.as_str() {
        Some("ok") => Ok(()),
        other => Err(Error::Ui(format!(
            "{what}: Flow's page did not match ({})",
            other.unwrap_or("?")
        ))),
    }
}

/// Prepare an Omni edit in Flow's prompt bar exactly as a person would: agent off, video,
/// ingredients, aspect, 360p, the clip and the reference images, the prompt. Stops before
/// Generate. The page must be on the project.
pub async fn prepare_edit(page: &Page, setup: &EditSetup<'_>) -> Result<()> {
    let (w, h) = DESKTOP_VIEWPORT;
    page.call(
        "Emulation.setDeviceMetricsOverride",
        json!({ "width": w, "height": h, "deviceScaleFactor": 1, "mobile": false }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(800)).await;
    step(page, &js(AGENT_OFF_JS), "switching Flow's agent off").await?;
    step(page, &js(CLEAR_DRAFT_JS), "clearing the prompt draft").await?;
    step(
        page,
        &settings_js(setup.portrait),
        "picking video, 360p and the aspect",
    )
    .await?;
    press_escape(page).await?;
    let titles =
        std::iter::once(setup.clip_title).chain(setup.ref_titles.iter().map(String::as_str));
    for title in titles {
        // A clip that is still processing is not listed yet: retry for a while.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
        loop {
            let v = page
                .eval_timeout(&add_item_js(title), Duration::from_secs(60))
                .await?;
            match v.as_str() {
                Some("ok") => break,
                Some("missing") if tokio::time::Instant::now() < deadline => {
                    press_escape(page).await?;
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
                other => {
                    return Err(Error::Ui(format!(
                        "adding {title:?} to the prompt: {}",
                        other.unwrap_or("?")
                    )));
                }
            }
        }
        tracing::debug!(title, "added to the prompt");
    }
    step(page, &js(FOCUS_PROMPT_JS), "focusing the prompt").await?;
    page.call("Input.insertText", json!({ "text": setup.prompt }))
        .await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    Ok(())
}

/// Save a PNG of the page (for diagnosing a UI step that did not match).
pub async fn screenshot(page: &Page, path: &Path) -> Result<()> {
    let shot = page
        .call("Page.captureScreenshot", json!({ "format": "png" }))
        .await?;
    let data = shot
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Browser("captureScreenshot returned no data".into()))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| Error::Browser("captureScreenshot returned bad base64".into()))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

async fn press_escape(page: &Page) -> Result<()> {
    for kind in ["keyDown", "keyUp"] {
        page.call(
            "Input.dispatchKeyEvent",
            json!({ "type": kind, "key": "Escape", "code": "Escape", "windowsVirtualKeyCode": 27 }),
        )
        .await?;
    }
    tokio::time::sleep(Duration::from_millis(400)).await;
    Ok(())
}

/// Token-bearing requests known to be free (uploads, Nano Banana images).
const FREE_TOKENED: [&str; 2] = [
    crate::payloads::rpc::UPLOAD_IMAGE,
    crate::payloads::rpc::IMAGE,
];

/// One request Flow's app tried to send while capturing.
#[derive(Debug, Clone)]
pub struct CapturedCall {
    pub rpcid: String,
    pub payload: Value,
    pub source_path: Option<String>,
}

/// Pause every batchexecute request of `page`; return the first billed submit. Non-billed
/// requests continue untouched. The billed one is aborted (`abort = true`, nothing spent) or
/// let through (the owner's own click spends as usual).
pub async fn capture_billed(
    page: &Page,
    abort: bool,
    timeout: Duration,
    billed: &[&str],
    trigger: Option<&str>,
) -> Result<CapturedCall> {
    let mut events = page.cdp().events();
    page.call(
        "Fetch.enable",
        json!({ "patterns": [{ "urlPattern": "*batchexecute*", "requestStage": "Request" }] }),
    )
    .await?;
    if let Some(script) = trigger {
        let clicked = page.eval(script).await;
        if !matches!(clicked.as_ref().map(|v| v.as_str()), Ok(Some("ok"))) {
            let _ = page.call("Fetch.disable", json!({})).await;
            return Err(Error::Ui(format!(
                "Flow's generate button did not respond ({})",
                clicked.map_or_else(|e| e.to_string(), |v| v.to_string())
            )));
        }
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let out = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break Err(Error::Timeout {
                detail: "no submit was made in Flow's window".into(),
                charged: crate::error::Charged::No,
            });
        }
        let ev = match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(ev)) => ev,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) | Err(_) => continue,
            Ok(Err(_)) => break Err(Error::Browser("DevTools connection closed".into())),
        };
        if ev.method != "Fetch.requestPaused" || ev.session_id.as_deref() != Some(&page.session_id)
        {
            continue;
        }
        let request_id = ev
            .params
            .get("requestId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let url = ev
            .params
            .pointer("/request/url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let body = request_body(&ev.params);
        let calls = crate::wire::decode_body(&body);
        let parsed = url::Url::parse(&url).ok();
        let url_rpc = parsed
            .as_ref()
            .and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "rpcids")
                    .map(|(_, v)| v.into_owned())
            })
            .unwrap_or_default();
        let source_path = parsed.as_ref().and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "source-path")
                .map(|(_, v)| v.into_owned())
        });
        // Any other request that carries a reCAPTCHA token is a submit flowtap does not know
        // to be free: it is held like a billed one, never let through unseen.
        let tokened = crate::wire::carries_token(&body);
        let hit = calls.into_iter().find(|(r, _)| {
            billed.contains(&r.as_str())
                || (billed.contains(&url_rpc.as_str()) && url_rpc == *r)
                || (tokened && !FREE_TOKENED.contains(&r.as_str()))
        });
        match hit {
            Some((rpcid, payload)) => {
                let method = if abort {
                    "Fetch.failRequest"
                } else {
                    "Fetch.continueRequest"
                };
                let params = if abort {
                    json!({ "requestId": request_id, "errorReason": "Aborted" })
                } else {
                    json!({ "requestId": request_id })
                };
                page.call(method, params).await?;
                break Ok(CapturedCall {
                    rpcid,
                    payload,
                    source_path,
                });
            }
            None => {
                page.call("Fetch.continueRequest", json!({ "requestId": request_id }))
                    .await?;
            }
        }
    };
    let _ = page.call("Fetch.disable", json!({})).await;
    out
}

fn request_body(params: &Value) -> String {
    if let Some(entries) = params
        .pointer("/request/postDataEntries")
        .and_then(Value::as_array)
    {
        let mut bytes = Vec::new();
        for e in entries {
            if let Some(b) = e.get("bytes").and_then(Value::as_str)
                && let Ok(d) = base64::engine::general_purpose::STANDARD.decode(b)
            {
                bytes.extend(d);
            }
        }
        if !bytes.is_empty() {
            return String::from_utf8_lossy(&bytes).into_owned();
        }
    }
    params
        .pointer("/request/postData")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const A: &str = "11111111-1111-1111-1111-111111111111";
    const B: &str = "22222222-2222-2222-2222-222222222222";

    #[test]
    fn upload_reply_swaps_ids() {
        let raw = format!(r#"{{"mediaId":"{A}","media":{{"name":"{A}","workflowId":"{B}"}}}}"#);
        let up = parse_video_upload_reply(&raw, P).unwrap();
        assert_eq!(up.media_id, B);
        assert_eq!(up.workflow_id, A);
        // The project id is never taken for a media id.
        let bad = format!(r#"{{"mediaId":"{A}","workflowId":"{P}"}}"#);
        assert!(parse_video_upload_reply(&bad, P).is_none());
        assert!(parse_video_upload_reply("", P).is_none());
    }

    #[test]
    fn fetch_body_entries() {
        let enc = base64::engine::general_purpose::STANDARD.encode("f.req=x&at=y");
        let p = json!({"request": {"postDataEntries": [{"bytes": enc}]}});
        assert_eq!(request_body(&p), "f.req=x&at=y");
        let p = json!({"request": {"postData": "a=b"}});
        assert_eq!(request_body(&p), "a=b");
    }
}
