//! Flow's `batchexecute` wire: request envelope, reply frames, error frames and the
//! generation record.
//!
//! Every Flow backend call is `POST /_/AiSandboxAngularFrontend/data/batchexecute?rpcids=<id>`
//! with a form body `f.req=[[["<id>","<json payload>",null,"generic"]]]&at=<csrf>`. Replies
//! start with `)]}'` and carry `["wrb.fr","<id>","<json payload>",...]` rows; a null payload
//! with a status at slot 5 is an error frame. Request and reply shapes were measured by
//! gflow-cli (MIT); see NOTICE.

use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use crate::error::{Error, Result};

/// Path of the batchexecute endpoint on the Flow origin.
pub const BATCHEXECUTE_PATH: &str = "/_/AiSandboxAngularFrontend/data/batchexecute";

/// The reason Flow gives when it refuses a request as bot-like.
pub const UNUSUAL_ACTIVITY: &str = "PUBLIC_ERROR_UNUSUAL_ACTIVITY";
/// The reason Flow gives when the balance is too low.
pub const INSUFFICIENT_CREDITS: &str = "PUBLIC_ERROR_INSUFFICIENT_CREDITS";
/// Content safety reasons.
pub const SAFETY_REASONS: [&str; 4] = [
    "PUBLIC_ERROR_UNSAFE_GENERATION",
    "PUBLIC_ERROR_UNSAFE_CONTENT",
    "PUBLIC_ERROR_UNSAFE_FACE",
    "PUBLIC_ERROR_UNSAFE_IDENTITY",
];

/// gRPC status codes Flow uses in error frames.
pub mod code {
    pub const INVALID_ARGUMENT: i64 = 3;
    pub const NOT_FOUND: i64 = 5;
    pub const PERMISSION_DENIED: i64 = 7;
    pub const RESOURCE_EXHAUSTED: i64 = 8;
    pub const INTERNAL: i64 = 13;
    pub const UNAVAILABLE: i64 = 14;
    pub const UNAUTHENTICATED: i64 = 16;
}

/// Record status values seen on the wire.
pub mod status {
    pub const RUNNING: i64 = 2;
    pub const DONE: i64 = 3;
    pub const STUB: i64 = 4;
    pub const SUBMITTED: i64 = 6;
}

/// Session tokens scraped from the app shell (`WIZ_global_data`).
#[derive(Clone)]
pub struct ShellTokens {
    /// CSRF token (`SNlM0e`), sent as the `at` form field.
    pub at: crate::redact::Secret,
    /// Session id (`FdrFJe`), sent as `f.sid`.
    pub fsid: Option<String>,
    /// Build label (`cfb2h`), sent as `bl`.
    pub bl: Option<String>,
}

impl std::fmt::Debug for ShellTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellTokens")
            .field("bl", &self.bl)
            .finish_non_exhaustive()
    }
}

fn wiz_value(html: &str, key: &str) -> Option<String> {
    let re = Regex::new(&format!(r#""{key}":"([^"]*)""#)).ok()?;
    re.captures(html).map(|c| c[1].to_string())
}

/// Read the shell tokens from Flow's HTML; `None` when signed out (no `SNlM0e`).
#[must_use]
pub fn shell_tokens(html: &str) -> Option<ShellTokens> {
    let at = wiz_value(html, "SNlM0e").filter(|s| !s.is_empty())?;
    let bl = wiz_value(html, "cfb2h").filter(|b| b.starts_with("boq_") && b.len() < 120);
    Some(ShellTokens {
        at: crate::redact::Secret::new(at),
        fsid: wiz_value(html, "FdrFJe"),
        bl,
    })
}

/// The form body for one call: `f.req` wrapping `payload`, plus `at`.
#[must_use]
pub fn build_body(rpcid: &str, payload: &Value, at: &str) -> String {
    let inner = serde_json::to_string(payload).unwrap_or_else(|_| "[]".into());
    let freq = serde_json::to_string(&Value::Array(vec![Value::Array(vec![Value::Array(vec![
        Value::String(rpcid.into()),
        Value::String(inner),
        Value::Null,
        Value::String("generic".into()),
    ])])]))
    .unwrap_or_default();
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("f.req", &freq)
        .append_pair("at", at)
        .finish()
}

/// The query string for one call.
#[must_use]
pub fn build_query(rpcid: &str, source_path: &str, tokens: &ShellTokens, reqid: u32) -> String {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    q.append_pair("rpcids", rpcid)
        .append_pair("source-path", source_path);
    if let Some(bl) = &tokens.bl {
        q.append_pair("bl", bl);
    }
    if let Some(sid) = &tokens.fsid {
        q.append_pair("f.sid", sid);
    }
    q.append_pair("hl", "en")
        .append_pair("_reqid", &reqid.to_string())
        .append_pair("rt", "c");
    q.finish()
}

/// Decode an `f.req` form field back into `(rpcid, payload)` pairs (for captures and tests).
pub fn decode_freq(freq: &str) -> Vec<(String, Value)> {
    let Ok(outer) = serde_json::from_str::<Value>(freq) else {
        return vec![];
    };
    let mut out = Vec::new();
    for group in outer.as_array().into_iter().flatten() {
        for call in group.as_array().into_iter().flatten() {
            let rpcid = call.get(0).and_then(Value::as_str);
            let inner = call
                .get(1)
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            if let (Some(r), Some(p)) = (rpcid, inner) {
                out.push((r.to_string(), p));
            }
        }
    }
    out
}

/// A request body decoded, with whether every batched call in it parsed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Decoded {
    pub calls: Vec<(String, Value)>,
    /// `f.req` parsed and no call in it was dropped.
    pub complete: bool,
}

/// Decode a form-encoded request body, reporting dropped calls (`complete = false`).
#[must_use]
pub fn decode_body_checked(body: &str) -> Decoded {
    let Some(freq) = url::form_urlencoded::parse(body.as_bytes())
        .find(|(k, _)| k == "f.req")
        .map(|(_, v)| v.into_owned())
    else {
        return Decoded::default();
    };
    let Ok(outer) = serde_json::from_str::<Value>(&freq) else {
        return Decoded::default();
    };
    let Some(groups) = outer.as_array() else {
        return Decoded::default();
    };
    let mut out = Decoded {
        calls: Vec::new(),
        complete: true,
    };
    for group in groups {
        let Some(calls) = group.as_array() else {
            out.complete = false;
            continue;
        };
        for call in calls {
            let rpcid = call.get(0).and_then(Value::as_str);
            let inner = call
                .get(1)
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            match (rpcid, inner) {
                (Some(r), Some(p)) => out.calls.push((r.to_string(), p)),
                _ => out.complete = false,
            }
        }
    }
    out
}

/// Decode a form-encoded request body into `(rpcid, payload)` pairs.
#[must_use]
pub fn decode_body(body: &str) -> Vec<(String, Value)> {
    url::form_urlencoded::parse(body.as_bytes())
        .find(|(k, _)| k == "f.req")
        .map(|(_, v)| decode_freq(&v))
        .unwrap_or_default()
}

fn wrb_rows(text: &str) -> Vec<Vec<Value>> {
    let body = text.trim_start();
    let body = body.strip_prefix(")]}'").unwrap_or(body);
    let mut rows = Vec::new();
    for line in body.lines() {
        let line = line.trim();
        if !line.starts_with('[') {
            continue;
        }
        let mut de = serde_json::Deserializer::from_str(line).into_iter::<Value>();
        let Some(Ok(Value::Array(items))) = de.next() else {
            continue;
        };
        for item in items {
            if let Value::Array(row) = item
                && row.len() >= 3
                && row[0] == "wrb.fr"
                && row[1].is_string()
            {
                rows.push(row);
            }
        }
    }
    rows
}

/// Every reply frame `(rpcid, payload)`; error frames (null payload) are left out.
#[must_use]
pub fn parse_frames(text: &str) -> Vec<(String, Value)> {
    wrb_rows(text)
        .into_iter()
        .filter_map(|row| {
            let rpcid = row[1].as_str()?.to_string();
            let payload = row[2]
                .as_str()
                .map(|s| serde_json::from_str(s).unwrap_or(Value::Null))?;
            Some((rpcid, payload))
        })
        .collect()
}

/// The first payload for `rpcid`, if any.
#[must_use]
pub fn frame_for(text: &str, rpcid: &str) -> Option<Value> {
    parse_frames(text)
        .into_iter()
        .find(|(r, p)| r == rpcid && !p.is_null())
        .map(|(_, p)| p)
}

/// An error frame.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RpcError {
    pub rpcid: String,
    pub code: Option<i64>,
    pub reasons: Vec<String>,
}

fn strings(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Value::Object(o) => o.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

/// Every error frame in a reply.
#[must_use]
pub fn rpc_errors(text: &str) -> Vec<RpcError> {
    wrb_rows(text)
        .into_iter()
        .filter_map(|row| {
            if !row[2].is_null() {
                return None;
            }
            let status = row.get(5)?.as_array()?;
            let code = status.first().and_then(Value::as_i64);
            let mut reasons = Vec::new();
            if let Some(details) = status.get(2) {
                strings(details, &mut reasons);
            }
            reasons.retain(|r| !r.starts_with("type.googleapis.com/"));
            Some(RpcError {
                rpcid: row[1].as_str()?.to_string(),
                code,
                reasons,
            })
        })
        .collect()
}

fn uuid_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$").expect("static regex")
    })
}

/// Whether `s` is a Flow id (a UUID).
#[must_use]
pub fn is_uuid(s: &str) -> bool {
    uuid_re().is_match(s)
}

/// Whether `s` looks like a reCAPTCHA Enterprise token (long, no spaces).
#[must_use]
pub fn looks_like_token(s: &str) -> bool {
    s.len() > 100 && !s.contains(char::is_whitespace)
}

/// Whether a payload carries a token the way Flow sends one: a `[token, 1]` pair anywhere
/// (arrays and objects are searched).
#[must_use]
pub fn has_token_pair(v: &Value) -> bool {
    match v {
        Value::Array(a) => {
            (a.len() == 2
                && a[1].as_i64() == Some(1)
                && a[0].as_str().is_some_and(looks_like_token))
                || a.iter().any(has_token_pair)
        }
        Value::Object(o) => o.values().any(has_token_pair),
        _ => false,
    }
}

/// Whether a (form-encoded) request body carries a reCAPTCHA Enterprise token: a
/// `[token, 1]` pair in any decoded call, or, for a body flowtap cannot decode, anything
/// token-shaped at all (fails closed).
///
/// # Panics
/// Never: the pattern is a constant that compiles.
#[must_use]
pub fn carries_token(body: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let decoded = decode_body_checked(body);
    if decoded.calls.iter().any(|(_, p)| has_token_pair(p)) {
        return true;
    }
    // Every call decoded and none carries a pair: no token. Anything dropped or undecodable
    // falls back to the raw shape check (fails closed).
    if decoded.complete && !decoded.calls.is_empty() {
        return false;
    }
    // reCAPTCHA Enterprise tokens start with "0" and a letter ("0cAF..." today).
    let re = RE
        .get_or_init(|| regex::Regex::new(r"0[A-Za-z][A-Za-z0-9_-]{100,}").expect("static regex"));
    re.is_match(body) || url::form_urlencoded::parse(body.as_bytes()).any(|(_, v)| re.is_match(&v))
}

/// The length of a video record as Flow lists it (`[width, height, [seconds, nanos]]` inside
/// the record of `workflow_id`).
#[must_use]
pub fn video_length(frame: &Value, workflow_id: &str) -> Option<(u64, u32)> {
    // `[width, height, [seconds]]` or `[width, height, [seconds, nanos]]` (JSPB drops a zero
    // nanos); anything else is searched deeper, never given up on early.
    fn length(l: &Value) -> Option<(u64, u32)> {
        let l = l.as_array()?;
        match l.as_slice() {
            [s] => Some((s.as_u64()?, 0)),
            [s, n] => Some((s.as_u64()?, u32::try_from(n.as_u64()?).ok()?)),
            _ => None,
        }
    }
    fn span(v: &Value) -> Option<(u64, u32)> {
        let a = v.as_array()?;
        if a.len() >= 3
            && a[0].is_u64()
            && a[1].is_u64()
            && let Some(found) = length(&a[2])
        {
            return Some(found);
        }
        a.iter().find_map(span)
    }
    fn record<'a>(v: &'a Value, id: &str) -> Option<&'a Value> {
        let a = v.as_array()?;
        if a.first().and_then(Value::as_str) == Some(id) && a.len() > 3 {
            return Some(v);
        }
        a.iter().find_map(|c| record(c, id))
    }
    span(record(frame, workflow_id)?)
}

/// Index into nested arrays.
#[must_use]
pub fn at<'a>(v: &'a Value, path: &[usize]) -> Option<&'a Value> {
    let mut cur = v;
    for &i in path {
        cur = cur.as_array()?.get(i)?;
    }
    Some(cur)
}

/// One generation as Flow reports it:
/// `[workflow_id, project_id, media_id, _, _, DETAILS, _, MEDIA_INFO]`, where `DETAILS[8]` is
/// `[status, [code, text]?]`, `DETAILS[13]` the mp4 size and `DETAILS[6][1]` the request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Record {
    pub workflow_id: String,
    pub project_id: String,
    pub media_id: String,
    pub status: Option<i64>,
    pub size_bytes: Option<u64>,
    pub error_code: Option<i64>,
    pub error_message: Option<String>,
    /// The model key the record was made with, when the request carries it.
    pub model_key: Option<String>,
    /// The aspect slot (1 = 9:16, 2 = 16:9) of a video record.
    pub aspect_slot: Option<i64>,
    /// The prompt, when present.
    pub prompt: Option<String>,
    /// Creation time, unix seconds.
    pub created: Option<i64>,
    /// Whether the record carries a `MEDIA_INFO` block (slot 7): clips do, images do not.
    pub has_media_info: bool,
}

impl Record {
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.status == Some(status::DONE)
    }
    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(self.status, Some(status::RUNNING | status::SUBMITTED))
    }
    /// A stub (`jwpduf` for an id with no record yet): status 4, no media id, no error.
    #[must_use]
    pub fn is_stub(&self) -> bool {
        self.media_id.is_empty() && self.error_code.is_none() && self.status == Some(status::STUB)
    }
    #[must_use]
    pub fn is_failed(&self) -> bool {
        self.status.is_some() && !self.is_done() && !self.is_running() && !self.is_stub()
    }
    /// Whether this record is a video (a video model key, or a `MEDIA_INFO` block).
    #[must_use]
    pub fn is_video(&self) -> bool {
        self.has_media_info
            || self.model_key.as_deref().is_some_and(|k| {
                ["veo_", "omni_", "models/omni_", "macaron_cookie_", "abra_"]
                    .iter()
                    .any(|p| k.starts_with(p))
            })
    }
}

fn record_shaped(node: &[Value], strict: bool) -> bool {
    if node.len() < 6 || !node[5].is_array() || !node[0].is_string() {
        return false;
    }
    if strict {
        (0..3).all(|i| node[i].as_str().is_some_and(is_uuid))
    } else {
        true
    }
}

/// Decode a record-shaped list.
pub fn decode_record(node: &[Value]) -> Record {
    let n = Value::Array(node.to_vec());
    let status_cell = at(&n, &[5, 8]).and_then(Value::as_array);
    let status = status_cell.and_then(|c| c.first()).and_then(Value::as_i64);
    let (error_code, error_message) = status_cell
        .and_then(|c| c.get(1))
        .and_then(Value::as_array)
        .and_then(|p| Some((p.first()?.as_i64()?, p.get(1)?.as_str()?.to_string())))
        .map_or((None, None), |(c, m)| (Some(c), Some(m)));
    let mut req_strings = Vec::new();
    if let Some(req) = at(&n, &[5, 6, 1, 0]) {
        strings(req, &mut req_strings);
    }
    let model_key = req_strings.into_iter().find(|s| key_re().is_match(s));
    Record {
        workflow_id: node[0].as_str().unwrap_or_default().to_string(),
        project_id: node[1].as_str().unwrap_or_default().to_string(),
        media_id: node[2].as_str().unwrap_or_default().to_string(),
        status,
        size_bytes: at(&n, &[5, 13]).and_then(Value::as_u64),
        error_code,
        error_message,
        model_key,
        aspect_slot: at(&n, &[5, 6, 1, 0, 4]).and_then(Value::as_i64),
        prompt: at(&n, &[5, 1]).and_then(Value::as_str).map(str::to_string),
        created: at(&n, &[5, 0, 0]).and_then(Value::as_i64),
        has_media_info: node.get(7).is_some_and(Value::is_array),
    }
}

/// A model key (`macaron_cookie_edit_360p`, `veo_3_1_i2v_lite`, ...).
///
/// # Panics
/// Never: the pattern is a constant that compiles.
pub fn key_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^(models/)?(veo|omni|macaron|abra)_[a-z0-9_]+$").expect("static regex")
    })
}

/// Every record (three UUIDs plus a DETAILS list) anywhere under `node`.
#[must_use]
pub fn find_records(node: &Value) -> Vec<Record> {
    fn walk(v: &Value, out: &mut Vec<Record>) {
        if let Value::Array(a) = v {
            if record_shaped(a, true) {
                out.push(decode_record(a));
                return;
            }
            for c in a {
                walk(c, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(node, &mut out);
    out
}

/// The record whose slot 0 is exactly `id` (works for derived ids like `<wf>_upsampled`).
#[must_use]
pub fn find_record_by_id(node: &Value, id: &str) -> Option<Record> {
    match node {
        Value::Array(a) => {
            if a.len() > 5
                && a[0].as_str() == Some(id)
                && a[5].is_array()
                && record_shaped(a, false)
            {
                return Some(decode_record(a));
            }
            a.iter().find_map(|c| find_record_by_id(c, id))
        }
        _ => None,
    }
}

/// The record for `id` in `rpcid`'s frames of a reply.
#[must_use]
pub fn record_in_reply(text: &str, rpcid: &str, id: &str) -> Option<Record> {
    parse_frames(text)
        .iter()
        .filter(|(r, _)| r == rpcid)
        .find_map(|(_, p)| find_record_by_id(p, id))
}

/// The first record in a submit reply.
pub fn submitted_record(text: &str, rpcid: &str) -> Result<Record> {
    let payload = frame_for(text, rpcid)
        .ok_or_else(|| Error::WireFormat(format!("{rpcid}: no reply frame")))?;
    find_records(&payload).into_iter().next().ok_or_else(|| {
        Error::WireFormat(format!(
            "{rpcid}: no generation record in the reply; check the project before resending"
        ))
    })
}

/// The original mp4 URL in an `as29s` reply: an https URL whose path is `/video/<id>`.
#[must_use]
pub fn original_video_url(text: &str, id: &str) -> Option<String> {
    media_url(text, &format!("/video/{id}"))
}

/// The signed link of a generated image in an `as29s` reply. The link in the generation's own
/// reply needs the account's cookies (HTTP 302 to sign-in, seen on 2026-12-24).
#[must_use]
pub fn original_image_url(text: &str, id: &str) -> Option<String> {
    media_url(text, &format!("/image/{id}"))
}

fn media_url(text: &str, want: &str) -> Option<String> {
    for (r, p) in parse_frames(text) {
        if r != "as29s" {
            continue;
        }
        let mut all = Vec::new();
        strings(&p, &mut all);
        for s in all {
            if let Ok(u) = url::Url::parse(&s)
                && u.scheme() == "https"
                && u.path() == want
            {
                return Some(s);
            }
        }
    }
    None
}

/// Hosts a Flow media URL may point to. Downloads go nowhere else.
#[must_use]
pub fn is_allowed_media_host(u: &str) -> bool {
    let Ok(parsed) = url::Url::parse(u) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    [
        "flow-content.google",
        "googleusercontent.com",
        "googleapis.com",
        "google.com",
        "labs.google",
    ]
    .iter()
    .any(|s| host == *s || host.ends_with(&format!(".{s}")))
}

/// How a billed submit's reply reads.
#[derive(Debug, Clone, PartialEq)]
pub enum SubmitOutcome {
    /// HTTP 200 with a payload frame for the RPC.
    Accepted,
    /// Refused before acceptance; nothing was billed (unusual activity, a named refusal).
    Refused {
        code: Option<i64>,
        reasons: Vec<String>,
    },
    /// Anything else after the send: Flow may have accepted it.
    Indeterminate { cause: String },
}

/// Classify a submit reply (`status` is the HTTP status).
pub fn classify_submit(rpcid: &str, http_status: u16, text: &str) -> Result<SubmitOutcome> {
    let errors: Vec<RpcError> = rpc_errors(text)
        .into_iter()
        .filter(|e| e.rpcid == rpcid)
        .collect();
    if let Some(e) = errors.iter().find(|e| {
        e.reasons
            .iter()
            .any(|r| SAFETY_REASONS.contains(&r.as_str()))
    }) {
        return Err(Error::PolicyRefusal(format!(
            "{} (code {:?})",
            e.reasons.join(", "),
            e.code
        )));
    }
    if http_status == 429 {
        return Err(Error::RateLimited {
            detail: format!("{rpcid}: HTTP 429"),
            retry_after_s: 60,
        });
    }
    if http_status == 401 {
        return Err(Error::SessionExpired(format!("{rpcid}: HTTP 401")));
    }
    if http_status != 200 {
        return Ok(SubmitOutcome::Indeterminate {
            cause: format!("HTTP {http_status}"),
        });
    }
    if let Some(e) = errors.first() {
        let has_record = parse_frames(text)
            .iter()
            .any(|(_, p)| !find_records(p).is_empty());
        if e.reasons.iter().any(|r| r == INSUFFICIENT_CREDITS) {
            return Err(Error::InsufficientCredits {
                needed: None,
                balance: None,
            });
        }
        if e.reasons.iter().any(|r| r == UNUSUAL_ACTIVITY) && !has_record {
            return Err(Error::Captcha {
                detail: format!("{rpcid} refused: {UNUSUAL_ACTIVITY}"),
                charged: crate::error::Charged::No,
            });
        }
        if e.code == Some(code::RESOURCE_EXHAUSTED) && !has_record {
            return Err(Error::RateLimited {
                detail: format!("{rpcid}: RPC status 8"),
                retry_after_s: 60,
            });
        }
        if matches!(
            e.code,
            Some(
                code::INVALID_ARGUMENT
                    | code::NOT_FOUND
                    | code::PERMISSION_DENIED
                    | code::UNAUTHENTICATED
            )
        ) && !has_record
        {
            return Ok(SubmitOutcome::Refused {
                code: e.code,
                reasons: e.reasons.clone(),
            });
        }
        return Ok(SubmitOutcome::Indeterminate {
            cause: format!("rpc error {:?} {:?}", e.code, e.reasons),
        });
    }
    if frame_for(text, rpcid).is_none() {
        return Ok(SubmitOutcome::Indeterminate {
            cause: "no reply frame".into(),
        });
    }
    Ok(SubmitOutcome::Accepted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const WF: &str = "11111111-2222-3333-4444-555555555555";
    const PID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const MID: &str = "99999999-8888-7777-6666-555555555555";

    fn reply(rpcid: &str, payload: &Value) -> String {
        let row = json!([[
            "wrb.fr",
            rpcid,
            payload.to_string(),
            null,
            null,
            null,
            "generic"
        ]]);
        format!(")]}}'\n\n{}\n{}\n", row.to_string().len(), row)
    }

    fn record(status: i64) -> Value {
        let mut details = vec![Value::Null; 14];
        details[0] = json!([1_765_400_000]);
        details[1] = json!("a cat");
        details[6] = json!([null, [[null, null, null, "macaron_cookie_edit_360p", 1]]]);
        details[8] = json!([status]);
        details[13] = json!(123_456);
        json!([
            WF,
            PID,
            MID,
            null,
            null,
            details,
            null,
            [[
                null,
                null,
                null,
                null,
                null,
                null,
                null,
                null,
                "https://flow-content.google/video/x"
            ]]
        ])
    }

    #[test]
    fn body_roundtrip() {
        let body = build_body("nzlxg", &json!([]), "tok");
        let decoded = decode_body(&body);
        assert_eq!(decoded, vec![("nzlxg".to_string(), json!([]))]);
        assert!(body.contains("at=tok"));
    }

    #[test]
    fn shell_token_scrape() {
        let html = r#"<script>window.WIZ_global_data = {"SNlM0e":"AB12:1765","FdrFJe":"-123","cfb2h":"boq_labs-ai-sandbox-frontend_20261210.00_p0"};</script>"#;
        let t = shell_tokens(html).unwrap();
        assert_eq!(t.at.expose(), "AB12:1765");
        assert_eq!(t.fsid.as_deref(), Some("-123"));
        assert!(t.bl.unwrap().starts_with("boq_"));
        assert!(shell_tokens("<html>sign in</html>").is_none());
    }

    #[test]
    fn query_has_fields() {
        let t = shell_tokens(r#""SNlM0e":"x","cfb2h":"boq_x""#).unwrap();
        let q = build_query("jwpduf", "/project/p", &t, 1234);
        assert!(q.starts_with("rpcids=jwpduf&source-path=%2Fproject%2Fp&bl=boq_x"));
        assert!(q.ends_with("hl=en&_reqid=1234&rt=c"));
    }

    #[test]
    fn frames_and_errors() {
        let ok = reply("nzlxg", &json!([50, 3, 8, 1, null, 50, [1765]]));
        assert_eq!(frame_for(&ok, "nzlxg").unwrap()[0], 50);
        let err = ")]}'\n[[\"wrb.fr\",\"ogiZ0b\",null,null,null,[7,null,[[\"type.googleapis.com/google.rpc.ErrorInfo\",[\"PUBLIC_ERROR_UNUSUAL_ACTIVITY\"]]]],\"generic\"]]\n";
        let errs = rpc_errors(err);
        assert_eq!(
            errs,
            vec![RpcError {
                rpcid: "ogiZ0b".into(),
                code: Some(7),
                reasons: vec![UNUSUAL_ACTIVITY.into()]
            }]
        );
        assert_eq!(
            parse_frames(err),
            [] as [(std::string::String, serde_json::Value); 0]
        );
        assert_eq!(
            parse_frames("<html>login</html>"),
            [] as [(std::string::String, serde_json::Value); 0]
        );
    }

    #[test]
    fn record_decode() {
        let text = reply("jwpduf", &json!([null, 1, [[record(3)]]]));
        let r = record_in_reply(&text, "jwpduf", WF).unwrap();
        assert!(r.is_done());
        assert_eq!(r.media_id, MID);
        assert_eq!(r.size_bytes, Some(123_456));
        assert_eq!(r.model_key.as_deref(), Some("macaron_cookie_edit_360p"));
        assert_eq!(r.aspect_slot, Some(1));
        assert_eq!(r.prompt.as_deref(), Some("a cat"));
        assert!(r.is_video());
        let sub = submitted_record(
            &reply("jIps6", &json!([null, 5, [[]], [[record(6)]]])),
            "jIps6",
        )
        .unwrap();
        assert!(sub.is_running());
    }

    #[test]
    fn failed_record_carries_flow_error() {
        let mut rec = record(7);
        rec[5][8] = json!([7, [13, "Internal error"], ["x"]]);
        let r = find_records(&rec).remove(0);
        assert!(r.is_failed());
        assert_eq!(r.error_code, Some(13));
        assert_eq!(r.error_message.as_deref(), Some("Internal error"));
    }

    #[test]
    fn stub_record_for_unknown_derived_id() {
        let id = format!("{WF}_upsampled");
        let mut details = vec![Value::Null; 9];
        details[8] = json!([4]);
        let stub = json!([id, PID, null, null, null, details]);
        let r = find_record_by_id(&json!([null, 1, [[stub]]]), &id).unwrap();
        assert!(r.is_stub());
        assert!(!r.is_failed());
    }

    #[test]
    fn as29s_video_url() {
        let url = format!("https://flow-content.google/video/{WF}?Expires=1&KeyName=k&Signature=s");
        let text = reply(
            "as29s",
            &json!([
                [WF, PID, MID, null, null, [], null, [[url]]],
                "https://flow-content.google/image/x"
            ]),
        );
        assert_eq!(original_video_url(&text, WF).as_deref(), Some(url.as_str()));
        assert!(original_image_url(&text, WF).is_none());
        assert_eq!(
            original_image_url(&text, "x").as_deref(),
            Some("https://flow-content.google/image/x")
        );
        assert!(is_allowed_media_host(&url));
        assert!(!is_allowed_media_host("https://evil.example/video/x"));
        assert!(!is_allowed_media_host("http://flow-content.google/video/x"));
    }

    #[test]
    fn classify() {
        let ok = reply("jIps6", &json!([null, 5, [[]], [[record(6)]]]));
        assert_eq!(
            classify_submit("jIps6", 200, &ok).unwrap(),
            SubmitOutcome::Accepted
        );
        let waf = ")]}'\n[[\"wrb.fr\",\"jIps6\",null,null,null,[7,null,[[\"t\",[\"PUBLIC_ERROR_UNUSUAL_ACTIVITY\"]]]],\"generic\"]]\n";
        assert!(matches!(
            classify_submit("jIps6", 200, waf),
            Err(Error::Captcha { .. })
        ));
        let bad = ")]}'\n[[\"wrb.fr\",\"jIps6\",null,null,null,[3],\"generic\"]]\n";
        assert!(matches!(
            classify_submit("jIps6", 200, bad).unwrap(),
            SubmitOutcome::Refused { code: Some(3), .. }
        ));
        let unsafe_ = ")]}'\n[[\"wrb.fr\",\"jIps6\",null,null,null,[3,null,[[\"t\",[\"PUBLIC_ERROR_UNSAFE_GENERATION\"]]]],\"generic\"]]\n";
        assert!(matches!(
            classify_submit("jIps6", 200, unsafe_),
            Err(Error::PolicyRefusal(_))
        ));
        assert!(matches!(
            classify_submit("jIps6", 502, "").unwrap(),
            SubmitOutcome::Indeterminate { .. }
        ));
        assert!(matches!(
            classify_submit("jIps6", 200, "garbage").unwrap(),
            SubmitOutcome::Indeterminate { .. }
        ));
        let credits = ")]}'\n[[\"wrb.fr\",\"jIps6\",null,null,null,[8,null,[[\"t\",[\"PUBLIC_ERROR_INSUFFICIENT_CREDITS\"]]]],\"generic\"]]\n";
        assert!(matches!(
            classify_submit("jIps6", 200, credits),
            Err(Error::InsufficientCredits { .. })
        ));
    }

    #[test]
    fn key_regex() {
        assert!(key_re().is_match("macaron_cookie_edit_360p"));
        assert!(key_re().is_match("veo_3_1_i2v_lite"));
        assert!(key_re().is_match("models/omni_extend"));
        assert!(!key_re().is_match("a cat on a mat"));
    }

    #[test]
    fn tokens_and_lengths() {
        let tok = format!("0cAF{}", "x".repeat(120));
        // Undecodable body: anything token-shaped counts.
        assert!(carries_token(&format!("f.req=%5B%22{tok}%22%5D&at=y")));
        assert!(!carries_token("f.req=%5B%5D&at=y"));
        // Decodable body: only a [token, 1] pair counts, wherever it sits.
        let freq = |payload: &Value| {
            let outer = json!([[["jIps6", payload.to_string(), null, "generic"]]]);
            format!(
                "f.req={}&at=y",
                url::form_urlencoded::byte_serialize(outer.to_string().as_bytes())
                    .collect::<String>()
            )
        };
        assert!(carries_token(&freq(&json!([
            [1],
            [null, 22, [tok.clone(), 1]]
        ]))));
        assert!(carries_token(&freq(&json!([{"ctx": [tok.clone(), 1]}]))));
        // A batch with a call that did not decode falls back to the raw shape check.
        let partial = format!(
            "f.req={}&at=y",
            url::form_urlencoded::byte_serialize(
                json!([[
                    ["nzlxg", "[]", null, "generic"],
                    ["zzNew", format!("{{bad {tok}"), null, "generic"]
                ]])
                .to_string()
                .as_bytes()
            )
            .collect::<String>()
        );
        assert!(carries_token(&partial));
        // A long base64 image (no pair) is not a token.
        assert!(!carries_token(&freq(&json!([
            [null, 22],
            "A".repeat(500),
            "image/png"
        ]))));
        let wf = "913f2f73-c225-4d30-8455-d3e43f437484";
        // As Zzl0ze lists an uploaded clip once Flow has processed it.
        let frame = json!([
            null,
            [],
            [[
                wf,
                "P",
                "M",
                null,
                null,
                [[1, 2]],
                null,
                [null, [1280, 2274, [6, 100_000_000]], null]
            ]]
        ]);
        assert_eq!(video_length(&frame, wf), Some((6, 100_000_000)));
        assert_eq!(video_length(&frame, "other"), None);
        let processing = json!([null, [], [[wf, "P", "M", null, null, [[1, 2]]]]]);
        assert_eq!(video_length(&processing, wf), None);
        // A whole-second clip: JSPB drops the zero nanos.
        let whole = json!([[wf, "P", "M", null, [null, [1280, 2274, [10]]]]]);
        assert_eq!(video_length(&whole, wf), Some((10, 0)));
        // A size-like triple without a length does not stop the search.
        let decoy = json!([[wf, "P", "M", [1, 2, null, 4], [null, [1280, 2274, [6, 5]]]]]);
        assert_eq!(video_length(&decoy, wf), Some((6, 5)));
    }
}
