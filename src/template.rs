//! Generation submit templates.
//!
//! A template is the submit payload Flow's own app sends, with the request's values replaced
//! by placeholders. flowtap renders it with fresh values, so a shape learned once is reused
//! for every later request. Three origins:
//!
//! * `measured`: built in, the shape gflow-cli measured live (t2v Omni 1.2 Flash, i2v Veo Lite);
//! * `captured`: recorded from the owner's own submit in Flow's UI (`flowtap capture`);
//! * `unverified`: built in from neighbouring measured shapes; refused unless allowed, because
//!   a wrong shape could be accepted and billed.
//!
//! Placeholders are JSON strings: `{{PROJECT}}`, `{{TOKEN}}`, `{{PROMPT}}`, `{{MODEL_KEY}}`,
//! `{{ASPECT}}` (int), `{{DURATION}}` (int), `{{SOURCE_WORKFLOW}}`, `{{SOURCE_MEDIA}}`,
//! `{{START_MEDIA}}`, `{{CROP}}` (array), `{{SOURCE_END_FRAME}}` (int, the source clip's last
//! frame at 30 fps), `{{SOURCE_LENGTH}}` (`[seconds, nanos]` of the source clip),
//! `{{UUID1}}`..`{{UUID9}}` (fresh upper-case ids, the
//! same within one render), `{{REF1}}`..`{{REF9}}`, and a list node
//! `{"$each": "REFS", "item": <node using {{REF}}>, "empty": <node>}`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::models::{Mode, Model};

/// Where a template's shape comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Measured,
    Captured,
    Unverified,
}

/// One submit template.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Template {
    /// The RPC id.
    pub rpc: String,
    /// The reCAPTCHA action the token is minted for.
    pub action: String,
    /// `source-path` query value (placeholders allowed).
    pub source_path: String,
    pub origin: Origin,
    /// Free text: where and when the shape was seen.
    pub note: String,
    /// Exactly how many references the template carries when they are not a `$each` list.
    #[serde(default)]
    pub fixed_refs: Option<usize>,
    pub payload: Value,
}

/// Values for one render.
#[derive(Debug, Clone, Default)]
pub struct Vars {
    pub project: String,
    pub token: String,
    pub prompt: String,
    pub model_key: String,
    pub aspect: i64,
    pub duration: Option<u32>,
    pub source_workflow: Option<String>,
    pub source_media: Option<String>,
    pub start_media: Option<String>,
    pub crop: Option<Value>,
    /// Length of the source clip as Flow lists it: whole seconds and nanoseconds.
    pub source_length: Option<(u64, u32)>,
    pub refs: Vec<String>,
}

/// Frames per second Flow counts an edit source's span in (measured: a 6.1 s clip is
/// sent as frames 0..183).
pub const SOURCE_FPS: f64 = 30.0;

/// The last frame index Flow sends for a source of `length`.
#[must_use]
pub fn source_end_frame(length: (u64, u32)) -> u64 {
    // Clip lengths are seconds to minutes: exact in f64, and the result is a small
    // non-negative frame count.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let frames = ((length.0 as f64 + f64::from(length.1) / 1e9) * SOURCE_FPS).round() as u64;
    frames
}

fn ctx() -> Value {
    json!([
        null,
        22,
        null,
        null,
        null,
        "{{PROJECT}}",
        null,
        null,
        null,
        null,
        ["{{TOKEN}}", 1]
    ])
}

fn prompt_doc() -> Value {
    json!([null, null, [[["{{PROMPT}}"]]]])
}

/// The built-in template for `(mode, model)`, if any.
#[must_use]
pub fn builtin(mode: Mode, model: Model) -> Option<Template> {
    let ids = json!([null, null, null, null, "{{UUID1}}", "{{UUID2}}"]);
    match (mode, model) {
        (Mode::T2v, Model::Omni12Flash) => Some(Template {
            rpc: "YhhmEf".into(),
            action: "VIDEO_GENERATION".into(),
            source_path: "/project/{{PROJECT}}".into(),
            origin: Origin::Measured,
            note: "Flow app frame replayed and accepted (gflow-cli spike 2026-11-27)".into(),
            fixed_refs: Some(0),
            payload: json!([[[prompt_doc(), "{{MODEL_KEY}}", "{{ASPECT}}", null, ids, null, null, ["{{DURATION}}"]]], ctx(), ["{{UUID3}}", 1]]),
        }),
        (Mode::T2v, Model::Veo31Lite) => Some(Template {
            rpc: "YhhmEf".into(),
            action: "VIDEO_GENERATION".into(),
            source_path: "/project/{{PROJECT}}".into(),
            origin: Origin::Measured,
            note: "Flow app frame without the duration slot (gflow-cli route-abort capture 2026-11-10)".into(),
            fixed_refs: Some(0),
            payload: json!([[[prompt_doc(), "{{MODEL_KEY}}", "{{ASPECT}}", null, ids]], ctx(), ["{{UUID3}}", 1]]),
        }),
        (Mode::I2v, Model::Veo31Lite) => Some(Template {
            rpc: "eb1hJf".into(),
            action: "VIDEO_GENERATION".into(),
            source_path: "/project/{{PROJECT}}".into(),
            origin: Origin::Measured,
            note: "Flow app frame replayed and accepted (gflow-cli spike 2026-11-27)".into(),
            fixed_refs: Some(0),
            payload: json!([[[prompt_doc(), "{{MODEL_KEY}}", "{{ASPECT}}", null,
                [null, "{{START_MEDIA}}", null, null, null, "{{CROP}}"], ids]], ctx(), ["{{UUID3}}", 1]]),
        }),
        (Mode::I2v, Model::Omni12Flash) => Some(Template {
            rpc: "eb1hJf".into(),
            action: "VIDEO_GENERATION".into(),
            source_path: "/project/{{PROJECT}}".into(),
            origin: Origin::Unverified,
            note: "measured Veo i2v frame plus the t2v duration slot; not measured for Omni".into(),
            fixed_refs: Some(0),
            payload: json!([[[prompt_doc(), "{{MODEL_KEY}}", "{{ASPECT}}", null,
                [null, "{{START_MEDIA}}", null, null, null, "{{CROP}}"], ids, null, null, ["{{DURATION}}"]]], ctx(), ["{{UUID3}}", 1]]),
        }),
        (Mode::Edit, Model::Omni12Flash) => Some(Template {
            rpc: "jIps6".into(),
            action: "VIDEO_GENERATION".into(),
            source_path: "/project/{{PROJECT}}".into(),
            origin: Origin::Measured,
            note: "Flow's own jIps6 captured by `capture --auto` (6.1 s and 10 s clips) and sent \
                   once, accepted and billed as quoted (2026-12-11)"
                .into(),
            fixed_refs: None,
            payload: json!([[[[null, "{{SOURCE_WORKFLOW}}", 0, "{{SOURCE_END_FRAME}}", null, [], "{{SOURCE_LENGTH}}"],
                prompt_doc(), "{{MODEL_KEY}}", "{{ASPECT}}", [null, null, null, null, "{{UUID1}}", "{{UUID2}}"],
                null, null, null, {"$each": "REFS", "item": [null, "{{REF}}"], "empty": null}, null, null, null, [4]]],
                ctx(), ["{{UUID3}}", 2]]),
        }),
        _ => None,
    }
}

/// File name of the captured template for `(mode, model)`.
#[must_use]
pub fn file_name(mode: Mode, model: Model) -> String {
    let m = match model {
        Model::Omni12Flash => "omni",
        Model::Veo31Lite => "veo",
    };
    format!("{}-{m}.json", mode.as_str())
}

/// The template to use: a captured one in `dir` wins over the built-in.
pub fn resolve(dir: &Path, mode: Mode, model: Model) -> Result<Template> {
    let path = dir.join(file_name(mode, model));
    if path.is_file() {
        let text = std::fs::read_to_string(&path)?;
        return serde_json::from_str(&text)
            .map_err(|e| Error::Config(format!("template {}: {e}", path.display())));
    }
    builtin(mode, model).ok_or_else(|| Error::UnverifiedShape {
        rpc: mode.as_str().into(),
        hint: format!(
            "flowtap knows no request shape for {} with {model:?}; capture one from Flow's UI with `flowtap capture --project <id>` (see README)",
            mode.as_str()
        ),
    })
}

/// Save a captured template; returns its path.
pub fn save(dir: &Path, mode: Mode, model: Model, t: &Template) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(file_name(mode, model));
    std::fs::write(&path, serde_json::to_string_pretty(t)?)?;
    Ok(path)
}

/// Flow closes a 360p edit entry with `[4]` in slot 12 and a 720p one right after the
/// references (captured from Flow's UI on 2026-12-11 and 2026-12-24). It refuses a 720p edit
/// that carries the `[4]`, so the slot follows the model key, not the captured template.
fn fit_edit_resolution(payload: &mut Value, model_key: &str) {
    let Some(entry) = payload.pointer_mut("/0/0").and_then(Value::as_array_mut) else {
        return;
    };
    entry.truncate(9);
    if model_key.ends_with("_360p") {
        entry.resize(12, Value::Null);
        entry.push(json!([4]));
    } else {
        // JSPB sends no trailing nulls: an edit without references ends earlier.
        while entry.last() == Some(&Value::Null) {
            entry.pop();
        }
    }
}

impl Template {
    /// Render with `vars`. Every placeholder must resolve.
    pub fn render(&self, vars: &Vars) -> Result<Value> {
        if let Some(n) = self.fixed_refs
            && n != vars.refs.len()
        {
            return Err(Error::InvalidInput(format!(
                "this {} template carries exactly {n} reference image(s); {} given (capture a template with that many, or match it)",
                self.rpc,
                vars.refs.len()
            )));
        }
        let mut uuids: HashMap<String, String> = HashMap::new();
        let mut payload = render_node(&self.payload, vars, &mut uuids, None)?;
        if self.rpc == crate::payloads::rpc::EDIT {
            fit_edit_resolution(&mut payload, &vars.model_key);
        }
        Ok(payload)
    }

    /// Render the `source-path`.
    #[must_use]
    pub fn render_source_path(&self, vars: &Vars) -> String {
        self.source_path
            .replace("{{PROJECT}}", &vars.project)
            .replace(
                "{{SOURCE_MEDIA}}",
                vars.source_media.as_deref().unwrap_or(""),
            )
    }
}

fn missing(name: &str) -> Error {
    Error::InvalidInput(format!(
        "template needs {name}, which this request does not have"
    ))
}

fn render_node(
    node: &Value,
    vars: &Vars,
    uuids: &mut HashMap<String, String>,
    current_ref: Option<&str>,
) -> Result<Value> {
    match node {
        Value::String(s) if s.starts_with("{{") && s.ends_with("}}") => {
            let name = &s[2..s.len() - 2];
            let out = match name {
                "PROJECT" => json!(vars.project),
                "TOKEN" => json!(vars.token),
                "PROMPT" => json!(vars.prompt),
                "MODEL_KEY" => json!(vars.model_key),
                "ASPECT" => json!(vars.aspect),
                "DURATION" => json!(vars.duration.ok_or_else(|| missing("a duration"))?),
                "SOURCE_WORKFLOW" => json!(
                    vars.source_workflow
                        .as_ref()
                        .ok_or_else(|| missing("a source clip"))?
                ),
                "SOURCE_MEDIA" => json!(
                    vars.source_media
                        .as_ref()
                        .ok_or_else(|| missing("a source clip"))?
                ),
                "START_MEDIA" => json!(
                    vars.start_media
                        .as_ref()
                        .ok_or_else(|| missing("a start frame"))?
                ),
                "CROP" => vars
                    .crop
                    .clone()
                    .ok_or_else(|| missing("a start frame crop"))?,
                "SOURCE_LENGTH" => {
                    let (secs, nanos) = vars
                        .source_length
                        .ok_or_else(|| missing("the source clip's length"))?;
                    // JSPB leaves a zero nanos out (measured: a 10 s clip is `[10]`).
                    if nanos == 0 {
                        json!([secs])
                    } else {
                        json!([secs, nanos])
                    }
                }
                "SOURCE_END_FRAME" => json!(source_end_frame(
                    vars.source_length
                        .ok_or_else(|| missing("the source clip's length"))?
                )),
                "REF" => json!(current_ref.ok_or_else(|| missing("a reference inside $each"))?),
                n if n.starts_with("UUID") => {
                    json!(
                        uuids
                            .entry(n.to_string())
                            .or_insert_with(crate::payloads::client_id)
                            .clone()
                    )
                }
                n if n.starts_with("REF") => {
                    let i: usize = n[3..]
                        .parse()
                        .map_err(|_| Error::Config(format!("bad placeholder {s}")))?;
                    json!(
                        vars.refs
                            .get(i.wrapping_sub(1))
                            .ok_or_else(|| missing(&format!("reference {i}")))?
                    )
                }
                _ => return Err(Error::Config(format!("unknown placeholder {s}"))),
            };
            Ok(out)
        }
        Value::Object(o) if o.get("$each").and_then(Value::as_str) == Some("REFS") => {
            if vars.refs.is_empty() {
                return Ok(o.get("empty").cloned().unwrap_or(Value::Null));
            }
            let item = o
                .get("item")
                .ok_or_else(|| Error::Config("$each without item".into()))?;
            let mut out = Vec::new();
            for r in &vars.refs {
                out.push(render_node(item, vars, uuids, Some(r))?);
            }
            Ok(Value::Array(out))
        }
        Value::Array(a) => Ok(Value::Array(
            a.iter()
                .map(|c| render_node(c, vars, uuids, current_ref))
                .collect::<Result<_>>()?,
        )),
        other => Ok(other.clone()),
    }
}

/// What flowtap knows about the ids in a project when it turns a captured payload into a
/// template.
#[derive(Debug, Default, Clone)]
pub struct KnownIds {
    pub project: String,
    /// Workflow ids of video records.
    pub video_workflows: Vec<String>,
    /// Media ids of video records.
    pub video_media: Vec<String>,
    /// Media ids of images.
    pub image_media: Vec<String>,
}

/// Turn a payload captured from Flow's own submit into a template.
///
/// Values are recognised by what they are: the project id, the token (`[token, 1]` in the
/// context), a model key, the prompt (the longest free-text string), source clip ids and
/// reference image ids (from the project listing), other UUIDs (fresh client ids). The int
/// right after the model key is the aspect slot; a one-int list at the end of an item is the
/// duration.
#[must_use]
pub fn templatize(payload: &Value, known: &KnownIds) -> (Value, TemplatizeReport) {
    let mut strings = Vec::new();
    collect_strings(payload, &mut strings);
    let prompt = strings
        .iter()
        .filter(|s| {
            !crate::wire::is_uuid(s)
                && !crate::wire::key_re().is_match(s)
                && s.len() < 4000
                && s.contains(' ')
        })
        .max_by_key(|s| s.len())
        .cloned();
    let mut report = TemplatizeReport {
        prompt_found: prompt.is_some(),
        ..Default::default()
    };
    let mut uuid_names: HashMap<String, String> = HashMap::new();
    let mut ref_names: HashMap<String, String> = HashMap::new();
    let out = templ_node(
        payload,
        known,
        prompt.as_deref(),
        &mut uuid_names,
        &mut ref_names,
        &mut report,
    );
    report.references = ref_names.len();
    (out, report)
}

/// What [`templatize`] recognised.
// A plain report of independent yes/no findings, printed as JSON; not a state machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Default, Clone, Serialize)]
pub struct TemplatizeReport {
    pub prompt_found: bool,
    pub token_found: bool,
    pub model_key: Option<String>,
    pub aspect_found: bool,
    pub duration_found: bool,
    pub source_workflow_found: bool,
    pub source_media_found: bool,
    pub references: usize,
    pub fresh_ids: usize,
}

fn collect_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|c| collect_strings(c, out)),
        _ => {}
    }
}

fn templ_node(
    v: &Value,
    known: &KnownIds,
    prompt: Option<&str>,
    uuids: &mut HashMap<String, String>,
    refs: &mut HashMap<String, String>,
    report: &mut TemplatizeReport,
) -> Value {
    match v {
        Value::String(s) => {
            if s == &known.project {
                return json!("{{PROJECT}}");
            }
            if Some(s.as_str()) == prompt {
                return json!("{{PROMPT}}");
            }
            if crate::wire::key_re().is_match(s) {
                report.model_key = Some(s.clone());
                return json!("{{MODEL_KEY}}");
            }
            if crate::wire::is_uuid(s) {
                if known.video_workflows.contains(s) {
                    report.source_workflow_found = true;
                    return json!("{{SOURCE_WORKFLOW}}");
                }
                if known.video_media.contains(s) {
                    report.source_media_found = true;
                    return json!("{{SOURCE_MEDIA}}");
                }
                if known.image_media.contains(s) {
                    let n = refs.len() + 1;
                    let name = refs
                        .entry(s.clone())
                        .or_insert_with(|| format!("{{{{REF{n}}}}}"))
                        .clone();
                    return json!(name);
                }
                let n = uuids.len() + 1;
                let name = uuids
                    .entry(s.clone())
                    .or_insert_with(|| format!("{{{{UUID{n}}}}}"))
                    .clone();
                report.fresh_ids = uuids.len();
                return json!(name);
            }
            v.clone()
        }
        Value::Array(a) => {
            // The context's token slot: [<long string>, 1].
            if a.len() == 2
                && a[1] == json!(1)
                && a[0]
                    .as_str()
                    .is_some_and(|t| t.len() > 100 && !t.contains(' '))
            {
                report.token_found = true;
                return json!(["{{TOKEN}}", 1]);
            }
            let mut out: Vec<Value> = Vec::with_capacity(a.len());
            let mut prev_was_key = false;
            for (i, c) in a.iter().enumerate() {
                if prev_was_key && (c == &json!(1) || c == &json!(2)) {
                    report.aspect_found = true;
                    out.push(json!("{{ASPECT}}"));
                    prev_was_key = false;
                    continue;
                }
                // A trailing one-int list in an item that carries a model key: the duration.
                let is_last = i + 1 == a.len();
                if is_last
                    && report.model_key.is_some()
                    && let Some(d) = c.as_array()
                    && d.len() == 1
                    && d[0].as_u64().is_some_and(|n| (3..=15).contains(&n))
                    && a.iter().any(|x| {
                        x.as_str()
                            .is_some_and(|s| crate::wire::key_re().is_match(s))
                    })
                {
                    report.duration_found = true;
                    out.push(json!(["{{DURATION}}"]));
                    continue;
                }
                let t = templ_node(c, known, prompt, uuids, refs, report);
                prev_was_key = t == json!("{{MODEL_KEY}}");
                out.push(t);
            }
            // A list whose every element differs only by one reference id becomes `$each`.
            if !out.is_empty() && out.iter().all(|e| ref_only_variant(e).is_some()) {
                let shapes: Vec<Value> = out.iter().filter_map(ref_only_variant).collect();
                if shapes.windows(2).all(|w| w[0] == w[1]) {
                    return json!({"$each": "REFS", "item": shapes[0], "empty": null});
                }
            }
            Value::Array(out)
        }
        other => other.clone(),
    }
}

/// If `v` contains exactly one `{{REFn}}` placeholder, the node with it written as `{{REF}}`.
fn ref_only_variant(v: &Value) -> Option<Value> {
    fn rewrite(v: &Value, count: &mut usize) -> Value {
        match v {
            Value::String(s) if s.starts_with("{{REF") && s.ends_with("}}") && s != "{{REF}}" => {
                *count += 1;
                json!("{{REF}}")
            }
            Value::Array(a) => Value::Array(a.iter().map(|c| rewrite(c, count)).collect()),
            other => other.clone(),
        }
    }
    let mut count = 0;
    let out = rewrite(v, &mut count);
    (count == 1).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> Vars {
        Vars {
            project: "P".into(),
            token: "T".into(),
            prompt: "swap the person".into(),
            model_key: "macaron_cookie_edit_360p".into(),
            aspect: 1,
            duration: Some(8),
            source_workflow: Some("SW".into()),
            source_media: Some("SM".into()),
            refs: vec!["R1".into(), "R2".into()],
            ..Default::default()
        }
    }

    #[test]
    fn edit_builtin_renders() {
        let t = builtin(Mode::Edit, Model::Omni12Flash).unwrap();
        assert_eq!(t.origin, Origin::Measured);
        let mut v = vars();
        v.source_length = Some((6, 100_000_000));
        let p = t.render(&v).unwrap();
        let entry = &p[0][0];
        assert_eq!(
            entry[0],
            json!([null, "SW", 0, 183, null, [], [6, 100_000_000]])
        );
        assert_eq!(entry[1], json!([null, null, [[["swap the person"]]]]));
        assert_eq!(entry[2], json!("macaron_cookie_edit_360p"));
        assert_eq!(entry[3], json!(1));
        assert_eq!(entry[8], json!([[null, "R1"], [null, "R2"]]));
        assert_eq!(entry[12], json!([4]));
        assert_eq!(p[1][10], json!(["T", 1]));
        assert_eq!(p[2][1], json!(2));
        assert_eq!(t.render_source_path(&v), "/project/P");
        // Client ids are fresh UUIDs.
        assert!(crate::wire::is_uuid(entry[4][4].as_str().unwrap()));
        assert_ne!(entry[4][4], p[2][0]);
        // A whole-second clip goes out as JSPB does it: no zero nanos.
        v.source_length = Some((10, 0));
        assert_eq!(
            t.render(&v).unwrap()[0][0][0],
            json!([null, "SW", 0, 300, null, [], [10]])
        );
        // Without the clip's length the request is not built.
        v.source_length = None;
        assert!(t.render(&v).is_err());
    }

    #[test]
    fn edit_at_720p_ends_after_the_references() {
        let mut t = builtin(Mode::Edit, Model::Omni12Flash).unwrap();
        let mut v = vars();
        v.model_key = "macaron_cookie_edit".into();
        v.source_length = Some((8, 830_000_000));
        let p = t.render(&v).unwrap();
        let entry = p[0][0].as_array().unwrap();
        assert_eq!(
            entry[0],
            json!([null, "SW", 0, 265, null, [], [8, 830_000_000]])
        );
        assert_eq!(entry[8], json!([[null, "R1"], [null, "R2"]]));
        assert_eq!(entry.len(), 9);
        // A template captured at 720p still serves 360p.
        t.payload[0][0].as_array_mut().unwrap().truncate(9);
        assert_eq!(t.render(&v).unwrap()[0][0].as_array().unwrap().len(), 9);
        v.model_key = "macaron_cookie_edit_360p".into();
        let p = t.render(&v).unwrap();
        assert_eq!(p[0][0].as_array().unwrap().len(), 13);
        assert_eq!(p[0][0][12], json!([4]));
        v.model_key = "macaron_cookie_edit".into();
        v.refs.clear();
        assert_eq!(t.render(&v).unwrap()[0][0].as_array().unwrap().len(), 5);
    }

    #[test]
    fn edit_without_refs_sends_null() {
        let t = builtin(Mode::Edit, Model::Omni12Flash).unwrap();
        let mut v = vars();
        v.refs.clear();
        v.source_length = Some((6, 0));
        assert_eq!(t.render(&v).unwrap()[0][0][8], Value::Null);
    }

    #[test]
    fn t2v_measured_shape() {
        let t = builtin(Mode::T2v, Model::Omni12Flash).unwrap();
        let mut v = vars();
        v.refs.clear();
        v.model_key = "macaron_cookie_t2v_4s_360p".into();
        v.duration = Some(4);
        let p = t.render(&v).unwrap();
        let item = &p[0][0];
        assert_eq!(item[1], json!("macaron_cookie_t2v_4s_360p"));
        assert_eq!(item[2], json!(1));
        assert_eq!(item[7], json!([4]));
        assert_eq!(p[2][1], json!(1));
        // Refs on a no-ref template are refused.
        assert!(t.render(&vars()).is_err());
    }

    #[test]
    fn missing_value_is_an_error() {
        let t = builtin(Mode::I2v, Model::Veo31Lite).unwrap();
        let mut v = vars();
        v.refs.clear();
        assert!(t.render(&v).is_err());
        v.start_media = Some("S".into());
        v.crop = Some(json!([null, null, 1, 1]));
        assert!(t.render(&v).is_ok());
    }

    #[test]
    fn capture_roundtrip() {
        // A payload as Flow's app might send it.
        let token = "x".repeat(300);
        let captured = json!([
            [[
                [null, "11111111-1111-1111-1111-111111111111"],
                [null, null, [[["make it night time please"]]]],
                "macaron_cookie_edit_360p",
                1,
                null,
                [
                    null,
                    "22222222-2222-2222-2222-222222222222",
                    null,
                    null,
                    "AAAAAAAA-0000-0000-0000-000000000001"
                ],
                null,
                null,
                [
                    [null, "33333333-3333-3333-3333-333333333333"],
                    [null, "44444444-4444-4444-4444-444444444444"]
                ]
            ]],
            [
                null,
                22,
                null,
                null,
                null,
                "55555555-5555-5555-5555-555555555555",
                null,
                null,
                null,
                null,
                [token, 1]
            ],
            ["AAAAAAAA-0000-0000-0000-000000000002", 1]
        ]);
        let known = KnownIds {
            project: "55555555-5555-5555-5555-555555555555".into(),
            video_workflows: vec!["11111111-1111-1111-1111-111111111111".into()],
            video_media: vec!["22222222-2222-2222-2222-222222222222".into()],
            image_media: vec![
                "33333333-3333-3333-3333-333333333333".into(),
                "44444444-4444-4444-4444-444444444444".into(),
            ],
        };
        let (tpl, report) = templatize(&captured, &known);
        assert!(report.prompt_found && report.token_found && report.aspect_found);
        assert!(report.source_workflow_found && report.source_media_found);
        assert_eq!(report.references, 2);
        assert_eq!(
            tpl[0][0][8],
            json!({"$each": "REFS", "item": [null, "{{REF}}"], "empty": null})
        );
        let t = Template {
            rpc: "jIps6".into(),
            action: "VIDEO_GENERATION".into(),
            source_path: "/project/{{PROJECT}}/edit/{{SOURCE_MEDIA}}".into(),
            origin: Origin::Captured,
            note: String::new(),
            fixed_refs: None,
            payload: tpl,
        };
        let mut v = vars();
        v.refs = vec!["R1".into()];
        let out = t.render(&v).unwrap();
        assert_eq!(out[0][0][8], json!([[null, "R1"]]));
        assert_eq!(out[0][0][0], json!([null, "SW"]));
        assert_eq!(out[1][10], json!(["T", 1]));
        assert_eq!(out[1][5], json!("P"));
    }

    #[test]
    fn capture_detects_duration() {
        let token = "y".repeat(200);
        let captured = json!([
            [[
                [null, null, [[["a dog running on a beach"]]]],
                "macaron_cookie_t2v_6s_360p",
                2,
                null,
                [
                    null,
                    null,
                    null,
                    null,
                    "AAAAAAAA-0000-0000-0000-000000000001",
                    "AAAAAAAA-0000-0000-0000-000000000002"
                ],
                null,
                null,
                [6]
            ]],
            [
                null,
                22,
                null,
                null,
                null,
                "P1",
                null,
                null,
                null,
                null,
                [token, 1]
            ],
            ["AAAAAAAA-0000-0000-0000-000000000003", 1]
        ]);
        let (tpl, report) = templatize(
            &captured,
            &KnownIds {
                project: "P1".into(),
                ..Default::default()
            },
        );
        assert!(report.duration_found);
        assert_eq!(tpl[0][0][7], json!(["{{DURATION}}"]));
        assert_eq!(tpl[0][0][2], json!("{{ASPECT}}"));
        assert_eq!(report.fresh_ids, 3);
    }

    #[test]
    fn source_span() {
        assert_eq!(source_end_frame((6, 100_000_000)), 183);
        assert_eq!(source_end_frame((10, 0)), 300);
    }
}
