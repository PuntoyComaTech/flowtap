//! Models, settings, wire keys, limits and prices.
//!
//! Wire keys follow Flow's naming: Omni 1.2 Flash is the `macaron_cookie` family
//! (`macaron_cookie_t2v_4s_360p`, `macaron_cookie_edit_360p`, ...), Veo 3.1 Lite is
//! `veo_3_1_<mode>_lite`. A key is checked against Flow's live model catalog (`HTrJv`, a
//! free read) before anything is sent, and the catalog also gives the price per output.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};

/// Video models flowtap drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Model {
    /// Gemini Omni 1.2 Flash (`macaron_cookie`): t2v, i2v, r2v (7 refs), edit (5 refs), 3-15 s.
    #[serde(rename = "omni-1.2-flash")]
    Omni12Flash,
    /// Veo 3.1 Lite: t2v, i2v, r2v (3 refs); fixed length.
    #[serde(rename = "veo-3.1-lite")]
    Veo31Lite,
}

impl std::str::FromStr for Model {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['_', ' '], "-")
            .as_str()
        {
            "omni" | "omni-1.2" | "omni-1-2" | "omni-1.2-flash" | "omni-1-2-flash"
            | "omni-flash" | "flash" | "macaron-cookie" => Ok(Model::Omni12Flash),
            "veo" | "veo-lite" | "veo-3.1-lite" | "veo-3-1-lite" | "lite" => Ok(Model::Veo31Lite),
            other => Err(Error::InvalidInput(format!(
                "unknown model {other:?} (omni-1.2-flash, veo-3.1-lite)"
            ))),
        }
    }
}

/// What a generation does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    T2v,
    I2v,
    R2v,
    Edit,
}

impl Mode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::T2v => "t2v",
            Mode::I2v => "i2v",
            Mode::R2v => "r2v",
            Mode::Edit => "edit",
        }
    }
}

/// Video aspect. Flow offers 9:16 and 16:9 only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Aspect {
    #[serde(rename = "9:16")]
    Portrait,
    #[serde(rename = "16:9")]
    Landscape,
}

impl Aspect {
    /// The video aspect slot on the wire.
    #[must_use]
    pub fn slot(self) -> i64 {
        match self {
            Aspect::Portrait => 1,
            Aspect::Landscape => 2,
        }
    }
    #[must_use]
    pub fn from_slot(s: i64) -> Option<Self> {
        match s {
            1 => Some(Aspect::Portrait),
            2 => Some(Aspect::Landscape),
            _ => None,
        }
    }
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Aspect::Portrait => "9:16",
            Aspect::Landscape => "16:9",
        }
    }
}

impl std::str::FromStr for Aspect {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim() {
            "9:16" | "portrait" | "vertical" => Ok(Aspect::Portrait),
            "16:9" | "landscape" | "horizontal" => Ok(Aspect::Landscape),
            other => Err(Error::InvalidInput(format!(
                "aspect {other:?}: Flow offers 9:16 and 16:9"
            ))),
        }
    }
}

/// Output resolution of a generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    #[serde(rename = "360p")]
    P360,
    #[serde(rename = "720p")]
    P720,
}

impl Resolution {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Resolution::P360 => "360p",
            Resolution::P720 => "720p",
        }
    }
}

impl std::str::FromStr for Resolution {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "360p" | "360" => Ok(Resolution::P360),
            "720p" | "720" => Ok(Resolution::P720),
            other => Err(Error::InvalidInput(format!(
                "resolution {other:?}: 360p or 720p"
            ))),
        }
    }
}

/// Upscale / export targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scale {
    /// 1080p (`veo_3_1_upsampler_1080p`): free, measured.
    #[serde(rename = "1080p")]
    P1080,
    /// 720p of a clip below 720p (`omni_upsampler_360p`): free, measured.
    #[serde(rename = "720p")]
    P720,
    /// 270p animated GIF (`QZasKb`): free, token-free read.
    #[serde(rename = "gif")]
    Gif,
    /// 4K (`veo_3_1_upsampler_4k`): billed, priced from the live catalog (50 credits on
    /// tier 3 and not offered on tier 2 on 2026-12-11); request shape unmeasured.
    #[serde(rename = "4k")]
    P4k,
}

impl std::str::FromStr for Scale {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "1080p" | "1080" => Ok(Scale::P1080),
            "720p" | "720" => Ok(Scale::P720),
            "gif" | "270p" => Ok(Scale::Gif),
            "4k" | "2160p" => Ok(Scale::P4k),
            other => Err(Error::InvalidInput(format!(
                "scale {other:?}: 1080p, 720p, gif, 4k"
            ))),
        }
    }
}

impl Scale {
    /// `(upsampler key, item[6], derived record suffix)` for a `p0UkFb` export.
    #[must_use]
    pub fn export(self) -> Option<(&'static str, i64, &'static str)> {
        match self {
            Scale::P1080 => Some(("veo_3_1_upsampler_1080p", 2, "_upsampled")),
            Scale::P720 => Some(("omni_upsampler_360p", 1, "_720p_upsampled")),
            Scale::P4k => Some(("veo_3_1_upsampler_4k", 2, "_4k_upsampled")),
            Scale::Gif => None,
        }
    }
    /// Whether this export spends credits.
    #[must_use]
    pub fn is_billed(self) -> bool {
        matches!(self, Scale::P4k)
    }
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Scale::P1080 => "1080p",
            Scale::P720 => "720p",
            Scale::Gif => "gif",
            Scale::P4k => "4k",
        }
    }
}

/// The most reference images each model and mode takes.
#[must_use]
pub fn max_references(model: Model, mode: Mode) -> usize {
    match (model, mode) {
        // Flow's own edit request carries at most 5 (`jIps6` entry[8] keeps 5; measured by gflow).
        (Model::Omni12Flash, Mode::Edit) => 5,
        (Model::Omni12Flash, Mode::R2v) => 7,
        (Model::Veo31Lite, Mode::R2v) => 3,
        (_, Mode::T2v | Mode::I2v) | (Model::Veo31Lite, Mode::Edit) => 0,
    }
}

/// Selectable durations in seconds.
#[must_use]
pub fn durations(model: Model) -> std::ops::RangeInclusive<u32> {
    match model {
        Model::Omni12Flash => 3..=15,
        Model::Veo31Lite => 8..=8,
    }
}

/// The wire key for a generation.
pub fn wire_key(
    model: Model,
    mode: Mode,
    duration_s: Option<u32>,
    res: Resolution,
) -> Result<String> {
    let suffix = if res == Resolution::P360 { "_360p" } else { "" };
    match model {
        Model::Omni12Flash => {
            if mode == Mode::Edit {
                return Ok(format!("macaron_cookie_edit{suffix}"));
            }
            let d = duration_s.ok_or_else(|| {
                Error::InvalidInput("Omni 1.2 Flash needs a duration (3-15 s)".into())
            })?;
            if !durations(model).contains(&d) {
                return Err(Error::InvalidInput(format!(
                    "Omni 1.2 Flash takes 3-15 s, not {d}"
                )));
            }
            Ok(format!("macaron_cookie_{}_{d}s{suffix}", mode.as_str()))
        }
        Model::Veo31Lite => {
            if mode == Mode::Edit {
                return Err(Error::Unsupported(
                    "Veo 3.1 Lite has no video edit; use omni-1.2-flash".into(),
                ));
            }
            if res == Resolution::P360 {
                return Err(Error::InvalidInput(
                    "Veo 3.1 Lite renders 720p; pass --resolution 720p".into(),
                ));
            }
            Ok(format!("veo_3_1_{}_lite", mode.as_str()))
        }
    }
}

/// Price estimate when the catalog gives none: Omni 1.2 Flash bills per second, 1 credit at
/// 360p and 3 at 720p, doubled for seconds 11-15; Veo 3.1 Lite 10 per clip.
#[must_use]
pub fn estimate_credits(model: Model, duration_s: u32, res: Resolution) -> u32 {
    match model {
        Model::Omni12Flash => {
            let per = if res == Resolution::P360 { 1 } else { 3 };
            let base = duration_s.min(10) * per;
            let extra = duration_s.saturating_sub(10) * per * 2;
            base + extra
        }
        Model::Veo31Lite => 10,
    }
}

/// One usage key's price on one tier (`None` = not offered on that tier).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TierPrice {
    pub tier: i64,
    pub credits: Option<u32>,
}

/// One model family in Flow's catalog.
#[derive(Debug, Clone, Serialize)]
pub struct Family {
    pub key: String,
    pub display_name: String,
    pub enabled: bool,
    pub usages: Vec<(String, Vec<TierPrice>)>,
}

/// Parse Flow's `HTrJv` catalog: families are `[display, usages, enabled, key, ...]`, each
/// usage `[key, _, _, _, [[tier, [[null, credits]]] | [tier, [null, []]], ...]]`.
#[must_use]
pub fn parse_catalog(payload: &Value) -> Vec<Family> {
    fn is_family(n: &[Value]) -> bool {
        n.len() >= 4
            && n[0].is_string()
            && n[3].is_string()
            && n[1]
                .as_array()
                .and_then(|u| u.first())
                .and_then(Value::as_array)
                .and_then(|f| f.first())
                .is_some_and(Value::is_string)
    }
    fn tier(slot: &Value) -> Option<TierPrice> {
        let pair = slot.as_array()?;
        if pair.len() != 2 {
            return None;
        }
        let tier = pair[0].as_i64()?;
        let body = pair[1].as_array()?;
        if body.len() == 1
            && let Some(first) = body[0].as_array()
            && first.len() == 2
            && first[0].is_null()
            && let Some(c) = first[1].as_u64()
        {
            return Some(TierPrice {
                tier,
                credits: Some(u32::try_from(c).ok()?),
            });
        }
        if body.len() == 2 && body[0].is_null() && body[1].as_array().is_some_and(Vec::is_empty) {
            return Some(TierPrice {
                tier,
                credits: None,
            });
        }
        None
    }
    fn walk(v: &Value, out: &mut Vec<Family>) {
        let Some(n) = v.as_array() else { return };
        if is_family(n) {
            let usages = n[1]
                .as_array()
                .map(|us| {
                    us.iter()
                        .filter_map(|u| {
                            let u = u.as_array()?;
                            let key = u.first()?.as_str()?.to_string();
                            let tiers = u
                                .get(4)
                                .and_then(Value::as_array)
                                .map(|t| t.iter().filter_map(tier).collect())
                                .unwrap_or_default();
                            Some((key, tiers))
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.push(Family {
                key: n[3].as_str().unwrap_or_default().to_string(),
                display_name: n[0].as_str().unwrap_or_default().to_string(),
                enabled: n[2].as_bool().unwrap_or(false),
                usages,
            });
            return;
        }
        for c in n {
            walk(c, out);
        }
    }
    let mut out = Vec::new();
    walk(payload, &mut out);
    out
}

/// The catalog price of `key`: the account's `tier`, or the highest offered price.
/// `Ok(None)` when the key is listed with no price; `Err` when the key is not in the catalog
/// or not offered on the tier.
pub fn catalog_price(families: &[Family], key: &str, tier: Option<u8>) -> Result<Option<u32>> {
    let tiers = families
        .iter()
        .flat_map(|f| f.usages.iter())
        .find(|(k, _)| k == key)
        .map(|(_, t)| t)
        .ok_or_else(|| Error::Unsupported(format!("Flow's model catalog has no key {key:?}")))?;
    match tier {
        Some(t) => match tiers.iter().find(|p| p.tier == i64::from(t)) {
            Some(TierPrice {
                credits: Some(c), ..
            }) => Ok(Some(*c)),
            Some(TierPrice { credits: None, .. }) => Err(Error::Unsupported(format!(
                "{key} is not offered on tier {t}"
            ))),
            None => Ok(None),
        },
        None => Ok(tiers.iter().filter_map(|p| p.credits).max()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keys() {
        assert_eq!(
            wire_key(Model::Omni12Flash, Mode::T2v, Some(4), Resolution::P360).unwrap(),
            "macaron_cookie_t2v_4s_360p"
        );
        assert_eq!(
            wire_key(Model::Omni12Flash, Mode::T2v, Some(8), Resolution::P720).unwrap(),
            "macaron_cookie_t2v_8s"
        );
        assert_eq!(
            wire_key(Model::Omni12Flash, Mode::Edit, None, Resolution::P360).unwrap(),
            "macaron_cookie_edit_360p"
        );
        assert_eq!(
            wire_key(Model::Omni12Flash, Mode::Edit, None, Resolution::P720).unwrap(),
            "macaron_cookie_edit"
        );
        assert_eq!(
            wire_key(Model::Veo31Lite, Mode::I2v, None, Resolution::P720).unwrap(),
            "veo_3_1_i2v_lite"
        );
        assert!(wire_key(Model::Omni12Flash, Mode::T2v, Some(16), Resolution::P360).is_err());
        assert!(wire_key(Model::Omni12Flash, Mode::T2v, Some(2), Resolution::P360).is_err());
        assert!(wire_key(Model::Veo31Lite, Mode::Edit, None, Resolution::P720).is_err());
    }

    #[test]
    fn estimates() {
        assert_eq!(estimate_credits(Model::Omni12Flash, 8, Resolution::P360), 8);
        assert_eq!(
            estimate_credits(Model::Omni12Flash, 8, Resolution::P720),
            24
        );
        assert_eq!(
            estimate_credits(Model::Omni12Flash, 15, Resolution::P360),
            20
        );
        assert_eq!(estimate_credits(Model::Veo31Lite, 8, Resolution::P720), 10);
    }

    #[test]
    fn limits() {
        assert_eq!(max_references(Model::Omni12Flash, Mode::R2v), 7);
        assert_eq!(max_references(Model::Omni12Flash, Mode::Edit), 5);
        assert_eq!(max_references(Model::Veo31Lite, Mode::R2v), 3);
    }

    #[test]
    fn parsing() {
        assert_eq!("9:16".parse::<Aspect>().unwrap(), Aspect::Portrait);
        assert_eq!("omni".parse::<Model>().unwrap(), Model::Omni12Flash);
        assert_eq!("veo_3_1_lite".parse::<Model>().unwrap(), Model::Veo31Lite);
        assert_eq!("1080p".parse::<Scale>().unwrap(), Scale::P1080);
        assert!("1:1".parse::<Aspect>().is_err());
    }

    fn catalog() -> Value {
        json!([[
            null,
            null,
            null,
            null,
            [
                [
                    "Omni 1.2 Flash",
                    [
                        [
                            "macaron_cookie_t2v_4s_360p",
                            null,
                            null,
                            null,
                            [[1, [[null, 4]]], [2, [[null, 4]]], [3, [[null, 4]]]]
                        ],
                        [
                            "macaron_cookie_t2v_15s",
                            null,
                            null,
                            null,
                            [[1, [null, []]], [2, [[null, 60]]], [3, [[null, 60]]]]
                        ]
                    ],
                    true,
                    "macaron_cookie",
                    "omni",
                    null,
                    null
                ],
                [
                    "Veo 3.1 - Lite",
                    [[
                        "veo_3_1_t2v_lite",
                        null,
                        null,
                        null,
                        [[1, [[null, 10]]], [2, [[null, 10]]], [3, [[null, 5]]]]
                    ]],
                    true,
                    "veo_3_1_lite",
                    null,
                    null,
                    null
                ]
            ]
        ]])
    }

    #[test]
    fn catalog_prices() {
        let fams = parse_catalog(&catalog());
        assert_eq!(fams.len(), 2);
        assert_eq!(fams[0].key, "macaron_cookie");
        assert_eq!(
            catalog_price(&fams, "macaron_cookie_t2v_4s_360p", None).unwrap(),
            Some(4)
        );
        assert_eq!(
            catalog_price(&fams, "veo_3_1_t2v_lite", None).unwrap(),
            Some(10)
        );
        assert_eq!(
            catalog_price(&fams, "veo_3_1_t2v_lite", Some(3)).unwrap(),
            Some(5)
        );
        assert!(catalog_price(&fams, "macaron_cookie_t2v_15s", Some(1)).is_err());
        assert_eq!(
            catalog_price(&fams, "macaron_cookie_t2v_15s", None).unwrap(),
            Some(60)
        );
        assert!(catalog_price(&fams, "nope", None).is_err());
    }
}
