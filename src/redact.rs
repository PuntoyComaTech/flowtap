//! Redaction of secrets in any text that may reach a log, an error or the ledger.
//!
//! Cookie values, `at` tokens and reCAPTCHA tokens are long base64url-ish runs; signed CDN
//! URLs carry `Signature=` / `Expires=` query parameters. Anything that looks like one is
//! replaced. Redaction is applied to every error message flowtap prints.

use std::sync::OnceLock;

use regex::Regex;

fn patterns() -> &'static [(Regex, &'static str)] {
    static P: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    P.get_or_init(|| {
        vec![
            // Query parameters that carry credentials or signatures.
            (
                Regex::new(r"(?i)((?:signature|sig|token|at|key|keyname|expires|access_token|auth)=)[^&\s\x22']+")
                    .expect("static regex"),
                "${1}<redacted>",
            ),
            // Cookie header style pairs for Google session cookies.
            (
                Regex::new(r"((?:__Secure-|__Host-)?(?:[0-9A-Z]P)?S?I?D[A-Z]*|SAPISID|APISID|HSID|SSID|NID|OSID|LSID)=[^;\s\x22']+")
                    .expect("static regex"),
                "$1=<redacted>",
            ),
            // Long opaque runs (reCAPTCHA tokens are ~1-2 KB, `at` ~ 40 chars with a colon).
            (
                Regex::new(r"[A-Za-z0-9_\-]{60,}").expect("static regex"),
                "<redacted>",
            ),
            (
                Regex::new(r"[A-Za-z0-9_\-]{20,}:[0-9]{10,}").expect("static regex"),
                "<redacted>",
            ),
        ]
    })
}

/// Return `text` with anything secret-looking replaced.
#[must_use]
pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for (re, rep) in patterns() {
        out = re.replace_all(&out, *rep).into_owned();
    }
    out
}

/// A string that never prints its content through `Debug` or `Display`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wrap a value.
    pub fn new(s: impl Into<String>) -> Self {
        Secret(s.into())
    }
    /// The value. Call only where it is sent to Google.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
    /// Whether it is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secret(<{} bytes>)", self.0.len())
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        // Best-effort wipe of the heap buffer before it is freed.
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        for b in &mut bytes {
            // SAFETY: plain writes through a valid &mut; volatile keeps them from being elided.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_tokens_and_cookies() {
        let token = "A".repeat(200);
        let s = format!(
            "token {token} cookie SID=abc123; __Secure-1PSIDTS=sidts-xyz; url https://x/y?Signature=zzz&Expires=1"
        );
        let r = redact(&s);
        assert!(!r.contains(&token));
        assert!(!r.contains("abc123"));
        assert!(!r.contains("sidts-xyz"));
        assert!(!r.contains("zzz"));
        assert!(r.contains("<redacted>"));
    }

    #[test]
    fn keeps_normal_text() {
        let s = "project 0f0e1d2c-1111-2222-3333-444455556666 has 3 clips";
        assert_eq!(redact(s), s);
    }

    #[test]
    fn secret_debug_hides_value() {
        let s = Secret::new("hunter2");
        assert!(!format!("{s:?}").contains("hunter2"));
    }
}
