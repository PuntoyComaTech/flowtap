//! Payload builders for the measured, fixed-shape RPCs (reads, uploads, exports).
//! Generation submits are built from templates (see [`crate::template`]).
//!
//! Shapes measured by gflow-cli on flow.google.com (MIT; see NOTICE).

use base64::Engine;
use serde_json::{Value, json};

/// The request context every write carries: project and reCAPTCHA token.
#[must_use]
pub fn context(project_id: &str, token: &str) -> Value {
    json!([
        null,
        22,
        null,
        null,
        null,
        project_id,
        null,
        null,
        null,
        null,
        [token, 1]
    ])
}

/// RPC ids flowtap sends.
pub mod rpc {
    /// Credit balance.
    pub const CREDITS: &str = "nzlxg";
    /// Model catalog with prices.
    pub const CATALOG: &str = "HTrJv";
    /// Project listing (100 per page).
    pub const PROJECTS: &str = "UpteDb";
    /// One project's contents (every generation record).
    pub const PROJECT_CONTENTS: &str = "Zzl0ze";
    /// Read one project (id and title).
    pub const PROJECT_READ: &str = "ngNC2";
    /// Create a project.
    pub const PROJECT_CREATE: &str = "jHPbke";
    /// Image upload.
    pub const UPLOAD_IMAGE: &str = "maseQ";
    /// Status poll.
    pub const POLL: &str = "jwpduf";
    /// Result read (signed URLs).
    pub const RESULT: &str = "as29s";
    /// Video export (upscale).
    pub const EXPORT: &str = "p0UkFb";
    /// 270p GIF export.
    pub const GIF: &str = "QZasKb";
    /// Text-to-video submit.
    pub const T2V: &str = "YhhmEf";
    /// Image-to-video submit.
    pub const I2V: &str = "eb1hJf";
    /// Reference-to-video submit.
    pub const R2V: &str = "MZZa6b";
    /// Video-to-video edit submit.
    pub const EDIT: &str = "jIps6";
    /// Start+end frame submit.
    pub const INTERPOLATE: &str = "nprQif";
    /// Extend submit.
    pub const EXTEND: &str = "fZytfe";
    /// Image generation (Nano Banana; free, priced 0 in the catalog).
    pub const IMAGE: &str = "ogiZ0b";

    /// Every RPC that spends credits (a submit). Nothing else may carry a billed request.
    pub const BILLED: [&str; 6] = [T2V, I2V, R2V, EDIT, INTERPOLATE, EXTEND];
}

/// `UpteDb`: one page of the project listing.
#[must_use]
pub fn projects_page(page_token: Option<&str>) -> Value {
    json!(["projects/*", 100, page_token, null, null, null, [1]])
}

/// `Zzl0ze`: one project's contents.
#[must_use]
pub fn project_contents(project_id: &str) -> Value {
    json!([format!("projects/{project_id}"), null, null, null, [1]])
}

/// `ngNC2`: read one project.
#[must_use]
pub fn project_read(project_id: &str) -> Value {
    json!([format!("tools/PINHOLE/projects/{project_id}")])
}

/// `jHPbke`: create a project titled `title`.
#[must_use]
pub fn project_create(title: &str) -> Value {
    json!(["projects/*", [null, [title]], [null, 22]])
}

/// `jwpduf`: poll one record.
#[must_use]
pub fn poll(workflow_id: &str) -> Value {
    json!([null, null, [[workflow_id]]])
}

/// `as29s`: read one record's signed URLs.
#[must_use]
pub fn result(workflow_id: &str) -> Value {
    json!([workflow_id])
}

/// `QZasKb`: the 270p GIF of one clip.
#[must_use]
pub fn gif(workflow_id: &str) -> Value {
    json!([null, workflow_id])
}

/// `maseQ`: upload one image (bytes inline as base64).
#[must_use]
pub fn upload_image(
    project_id: &str,
    token: &str,
    bytes: &[u8],
    mime: &str,
    display_name: &str,
    ids: (&str, &str),
) -> Value {
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    json!([
        context(project_id, token),
        data,
        mime,
        1,
        null,
        null,
        null,
        null,
        display_name,
        null,
        ids.0,
        ids.1
    ])
}

/// `p0UkFb`: export (upscale) one clip. 32 item slots, as Flow's download menu sends them.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn export(
    project_id: &str,
    token: &str,
    workflow_id: &str,
    media_id: &str,
    aspect_slot: i64,
    slot6: i64,
    key: &str,
    ids: (&str, &str),
) -> Value {
    let mut item = vec![Value::Null; 32];
    item[0] = json!([null, workflow_id]);
    item[2] = json!(aspect_slot);
    item[4] = json!([null, media_id, null, null, ids.0]);
    item[6] = json!(slot6);
    item[31] = json!(key);
    json!([[item], context(project_id, token), [ids.1]])
}

/// The MIME type of an image from its magic bytes.
#[must_use]
pub fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else {
        None
    }
}

/// A fresh client id as Flow's app makes them (upper-case UUID).
#[must_use]
pub fn client_id() -> String {
    uuid::Uuid::new_v4().to_string().to_uppercase()
}

/// The centred crop of a start frame to the video aspect, `[top, left, bottom, right]` in
/// fractions, `0` sent as `null` and `1` as `1`, six decimals (as the app sends it).
#[must_use]
pub fn centred_crop(width: u32, height: u32, aspect_slot: i64) -> Value {
    let target = if aspect_slot == 1 {
        9.0 / 16.0
    } else {
        16.0 / 9.0
    };
    let source = f64::from(width) / f64::from(height.max(1));
    let bx = if source > target {
        let f = target / source;
        [0.0, (1.0 - f) / 2.0, 1.0, f64::midpoint(1.0, f)]
    } else {
        let f = source / target;
        [(1.0 - f) / 2.0, 0.0, f64::midpoint(1.0, f), 1.0]
    };
    Value::Array(
        bx.iter()
            .map(|v| {
                let r = (v * 1e6).round() / 1e6;
                if r.abs() < f64::EPSILON {
                    Value::Null
                } else if (r - 1.0).abs() < f64::EPSILON {
                    json!(1)
                } else {
                    json!(r)
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_matches_app() {
        // A 1200x630 frame into 16:9 (measured by gflow): [null, 0.033333, 1, 0.966667].
        assert_eq!(
            centred_crop(1200, 630, 2),
            json!([null, 0.033_333, 1, 0.966_667])
        );
        // A 9:16 frame into 9:16 is the full frame.
        assert_eq!(centred_crop(720, 1280, 1), json!([null, null, 1, 1]));
    }

    #[test]
    fn export_shape() {
        let p = export(
            "P",
            "T",
            "W",
            "M",
            1,
            2,
            "veo_3_1_upsampler_1080p",
            ("A", "B"),
        );
        let item = &p[0][0];
        assert_eq!(item.as_array().unwrap().len(), 32);
        assert_eq!(item[0], json!([null, "W"]));
        assert_eq!(item[2], json!(1));
        assert_eq!(item[4], json!([null, "M", null, null, "A"]));
        assert_eq!(item[6], json!(2));
        assert_eq!(item[31], json!("veo_3_1_upsampler_1080p"));
        assert_eq!(p[1][5], json!("P"));
        assert_eq!(p[1][10], json!(["T", 1]));
        assert_eq!(p[2], json!(["B"]));
    }

    #[test]
    fn upload_shape() {
        let p = upload_image(
            "P",
            "T",
            b"\x89PNG\r\n\x1a\nxx",
            "image/png",
            "a.png",
            ("A", "B"),
        );
        assert_eq!(p.as_array().unwrap().len(), 12);
        assert_eq!(p[2], json!("image/png"));
        assert_eq!(p[8], json!("a.png"));
        assert_eq!(p[11], json!("B"));
    }

    #[test]
    fn mime_sniff() {
        assert_eq!(image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(image_mime(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(image_mime(b"hello"), None);
    }

    #[test]
    fn reads() {
        assert_eq!(
            projects_page(None),
            json!(["projects/*", 100, null, null, null, null, [1]])
        );
        assert_eq!(
            project_contents("P"),
            json!(["projects/P", null, null, null, [1]])
        );
        assert_eq!(poll("W"), json!([null, null, [["W"]]]));
        assert_eq!(
            project_create("t"),
            json!(["projects/*", [null, ["t"]], [null, 22]])
        );
    }

    #[test]
    fn client_ids_are_upper_uuids() {
        let id = client_id();
        assert!(crate::wire::is_uuid(&id));
        assert_eq!(id, id.to_uppercase());
    }
}
