//! Chromium (Linux) cookie stores: read-only access and decryption.
//!
//! On Linux, Chromium-family browsers encrypt cookie values with AES-128-CBC:
//! * `v10`: key derived from the fixed password `peanuts`;
//! * `v11`: key derived from the safe-storage password kept in the Secret Service
//!   (see [`crate::keystore`]);
//! * key = PBKDF2-HMAC-SHA1(password, "saltysalt", 1 iteration, 16 bytes), IV = 16 spaces.
//!
//! Since cookie DB schema version 24 the plaintext starts with SHA-256(host_key), which is
//! checked and removed. Electron apps without cookie encryption (T3 Code) keep the value in
//! the plain `value` column with an empty `encrypted_value`.
//!
//! The source database is never opened for writing: it is copied to a private temporary
//! directory and the copy is opened read-only with `immutable=1`.

use std::path::{Path, PathBuf};

use aes::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::redact::Secret;

const SALT: &[u8] = b"saltysalt";
const IV: [u8; 16] = [b' '; 16];
/// Seconds between 1601-01-01 and 1970-01-01.
const WINDOWS_EPOCH_OFFSET_S: i64 = 11_644_473_600;

/// `SameSite` as Chromium stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SameSite {
    Unspecified,
    None,
    Lax,
    Strict,
}

impl SameSite {
    fn from_db(v: i64) -> Self {
        match v {
            0 => SameSite::None,
            1 => SameSite::Lax,
            2 => SameSite::Strict,
            _ => SameSite::Unspecified,
        }
    }

    /// The CDP enum value, if any.
    #[must_use]
    pub fn cdp(self) -> Option<&'static str> {
        match self {
            SameSite::None => Some("None"),
            SameSite::Lax => Some("Lax"),
            SameSite::Strict => Some("Strict"),
            SameSite::Unspecified => None,
        }
    }
}

/// One cookie. The value never prints.
#[derive(Debug, Clone)]
pub struct Cookie {
    pub name: String,
    pub value: Secret,
    /// Chromium `host_key`: a leading dot marks a domain cookie, none a host-only cookie.
    pub host_key: String,
    pub path: String,
    /// Unix seconds; `None` for a session cookie.
    pub expires: Option<i64>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: SameSite,
}

impl Cookie {
    /// Whether the cookie has expired at `now` (unix seconds).
    #[must_use]
    pub fn is_expired(&self, now: i64) -> bool {
        matches!(self.expires, Some(t) if t <= now)
    }

    /// Whether a browser would send this cookie to `host`.
    #[must_use]
    pub fn matches_host(&self, host: &str) -> bool {
        domain_matches(&self.host_key, host)
    }
}

/// Cookie domain matching (RFC 6265 5.1.3), with Chromium's leading-dot convention.
#[must_use]
pub fn domain_matches(host_key: &str, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    match host_key.strip_prefix('.') {
        Some(domain) => host == domain || host.ends_with(&format!(".{domain}")),
        None => host == host_key.to_ascii_lowercase(),
    }
}

/// The cookie domains a Flow session needs. Only these are imported or sent anywhere.
#[must_use]
pub fn is_flow_session_domain(host_key: &str) -> bool {
    matches!(
        host_key,
        ".google.com"
            | "google.com"
            | "accounts.google.com"
            | ".accounts.google.com"
            | "flow.google.com"
            | ".flow.google.com"
            | "labs.google"
            | ".labs.google"
    )
}

/// Whether `cookies` hold a Google sign-in (an unexpired `SID` or `__Secure-1PSID` on
/// `.google.com`).
#[must_use]
pub fn has_google_signin(cookies: &[Cookie], now: i64) -> bool {
    cookies.iter().any(|c| {
        c.host_key == ".google.com"
            && (c.name == "SID" || c.name == "__Secure-1PSID")
            && !c.is_expired(now)
    })
}

/// Derive the AES key from a safe-storage password.
#[must_use]
pub fn derive_key(password: &[u8]) -> [u8; 16] {
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password, SALT, 1, &mut key);
    key
}

/// Keys available for decryption.
pub struct Keys {
    v10: [u8; 16],
    v11: Option<[u8; 16]>,
}

impl Keys {
    /// Keys for a store whose `v11` password is `password` (or none).
    #[must_use]
    pub fn new(password: Option<&Secret>) -> Self {
        Keys {
            v10: derive_key(b"peanuts"),
            v11: password.map(|p| derive_key(p.expose().as_bytes())),
        }
    }
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Keys(v11: {})", self.v11.is_some())
    }
}

/// Decrypt one `encrypted_value`. `host_key` is checked against the v24 hash prefix.
pub fn decrypt_value(
    encrypted: &[u8],
    host_key: &str,
    db_version: i64,
    keys: &Keys,
) -> Result<String> {
    if encrypted.len() < 3 {
        return Err(Error::CookieStore("encrypted value too short".into()));
    }
    let (prefix, body) = encrypted.split_at(3);
    let key = match prefix {
        b"v10" => keys.v10,
        b"v11" => keys.v11.ok_or_else(|| {
            Error::CookieStore(
                "v11 cookie but no safe-storage password in the Secret Service".into(),
            )
        })?,
        b"v20" => {
            return Err(Error::CookieStore(
                "v20 (app-bound) cookie encryption is not supported".into(),
            ));
        }
        _ => {
            return Err(Error::CookieStore(
                "unknown cookie encryption prefix".into(),
            ));
        }
    };
    let dec = cbc::Decryptor::<aes::Aes128>::new(&key.into(), &IV.into());
    let mut plain = dec
        .decrypt_padded_vec::<Pkcs7>(body)
        .map_err(|_| Error::CookieStore("cookie decryption failed (wrong key?)".into()))?;
    if db_version >= 24 {
        if plain.len() < 32 {
            return Err(Error::CookieStore(
                "decrypted value shorter than its host hash".into(),
            ));
        }
        let expected = Sha256::digest(host_key.as_bytes());
        if plain[..32] != expected[..] {
            return Err(Error::CookieStore(
                "host hash mismatch (wrong key or tampered value)".into(),
            ));
        }
        plain.drain(..32);
    }
    String::from_utf8(plain).map_err(|_| Error::CookieStore("decrypted value is not UTF-8".into()))
}

/// Encrypt a value the way Chromium does (tests and round-trips only).
#[cfg(test)]
#[must_use]
pub fn encrypt_value(
    plain: &str,
    host_key: &str,
    db_version: i64,
    key: [u8; 16],
    prefix: &[u8; 3],
) -> Vec<u8> {
    use aes::cipher::BlockModeEncrypt;
    let mut data = Vec::new();
    if db_version >= 24 {
        data.extend_from_slice(&Sha256::digest(host_key.as_bytes()));
    }
    data.extend_from_slice(plain.as_bytes());
    let enc = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &IV.into());
    let mut out = prefix.to_vec();
    out.extend(enc.encrypt_padded_vec::<Pkcs7>(&data));
    out
}

fn chrome_time_to_unix(us: i64) -> Option<i64> {
    if us <= 0 {
        None
    } else {
        Some(us / 1_000_000 - WINDOWS_EPOCH_OFFSET_S)
    }
}

/// A read-only snapshot of a cookie database (a private copy, deleted on drop).
pub struct Snapshot {
    _dir: tempfile::TempDir,
    conn: Connection,
}

impl Snapshot {
    /// Copy `db` to a private temp dir and open the copy read-only and immutable.
    pub fn open(db: &Path) -> Result<Self> {
        if !db.is_file() {
            return Err(Error::CookieStore(format!(
                "no cookie database at {}",
                db.display()
            )));
        }
        let dir = tempfile::Builder::new()
            .prefix("flowtap-cookies-")
            .tempdir()
            .map_err(|e| Error::CookieStore(format!("temp dir: {e}")))?;
        let copy = dir.path().join("Cookies");
        std::fs::copy(db, &copy)
            .map_err(|e| Error::CookieStore(format!("copy {}: {e}", db.display())))?;
        let uri = format!("file:{}?immutable=1", copy.display());
        let conn = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|e| Error::CookieStore(format!("open copy: {e}")))?;
        Ok(Snapshot { _dir: dir, conn })
    }

    /// The `meta.version` of the schema.
    pub fn version(&self) -> Result<i64> {
        let v: String = self
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| {
                r.get(0)
            })
            .map_err(|e| Error::CookieStore(format!("meta version: {e}")))?;
        v.parse()
            .map_err(|_| Error::CookieStore("meta version is not a number".into()))
    }

    /// Every cookie whose host passes `filter`, decrypted with `keys`.
    ///
    /// A cookie that cannot be decrypted is skipped and counted in the second value.
    pub fn read(&self, keys: &Keys, filter: impl Fn(&str) -> bool) -> Result<(Vec<Cookie>, usize)> {
        let version = self.version()?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT host_key, name, value, encrypted_value, path, expires_utc, is_secure, is_httponly, samesite \
                 FROM cookies",
            )
            .map_err(|e| Error::CookieStore(format!("query: {e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    match r.get_ref(3)? {
                        rusqlite::types::ValueRef::Blob(b) => b.to_vec(),
                        rusqlite::types::ValueRef::Text(t) => t.to_vec(),
                        _ => Vec::new(),
                    },
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                ))
            })
            .map_err(|e| Error::CookieStore(format!("query: {e}")))?;
        let mut out = Vec::new();
        let mut failed = 0;
        for row in rows {
            let (host_key, name, plain, enc, path, expires, secure, http_only, same_site) =
                row.map_err(|e| Error::CookieStore(format!("row: {e}")))?;
            if !filter(&host_key) {
                continue;
            }
            let value = if enc.is_empty() {
                plain
            } else if let Ok(v) = decrypt_value(&enc, &host_key, version, keys) {
                v
            } else {
                failed += 1;
                continue;
            };
            out.push(Cookie {
                name,
                value: Secret::new(value),
                host_key,
                path,
                expires: chrome_time_to_unix(expires),
                secure: secure != 0,
                http_only: http_only != 0,
                same_site: SameSite::from_db(same_site),
            });
        }
        Ok((out, failed))
    }
}

/// Read the Flow-session cookies of one Chromium cookie DB.
pub fn read_flow_cookies(db: &Path, keys: &Keys) -> Result<(Vec<Cookie>, usize)> {
    Snapshot::open(db)?.read(keys, is_flow_session_domain)
}

/// T3 Code keeps one Electron partition per preview; return every `Cookies` DB it has.
#[must_use]
pub fn t3code_cookie_dbs(t3_dir: &Path) -> Vec<PathBuf> {
    let mut dbs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(t3_dir.join("Partitions")) {
        for e in entries.flatten() {
            let db = e.path().join("Cookies");
            if db.is_file() {
                dbs.push(db);
            }
        }
    }
    let top = t3_dir.join("Cookies");
    if top.is_file() {
        dbs.push(top);
    }
    dbs.sort();
    dbs
}

/// Unix time now.
#[must_use]
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_key_derivation() {
        // PBKDF2-HMAC-SHA1("peanuts", "saltysalt", 1, 16): Chromium's fixed v10 key on Linux.
        let k = derive_key(b"peanuts");
        let hex: String = k.iter().fold(String::new(), |mut s, b| {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
            s
        });
        assert_eq!(hex, "fd621fe5a2b402539dfa147ca9272778");
    }

    #[test]
    fn v11_roundtrip_with_host_hash() {
        let pw = Secret::new("not-a-real-password");
        let keys = Keys::new(Some(&pw));
        let enc = encrypt_value(
            "cookie-value-123",
            ".google.com",
            24,
            derive_key(b"not-a-real-password"),
            b"v11",
        );
        assert_eq!(
            decrypt_value(&enc, ".google.com", 24, &keys).unwrap(),
            "cookie-value-123"
        );
        // A different host fails the hash check.
        assert!(decrypt_value(&enc, ".example.com", 24, &keys).is_err());
    }

    #[test]
    fn v10_roundtrip_old_schema() {
        let keys = Keys::new(None);
        let enc = encrypt_value("abc", "flow.google.com", 18, derive_key(b"peanuts"), b"v10");
        assert_eq!(
            decrypt_value(&enc, "flow.google.com", 18, &keys).unwrap(),
            "abc"
        );
    }

    #[test]
    fn v11_without_password_is_an_error() {
        let keys = Keys::new(None);
        let enc = encrypt_value("abc", ".google.com", 24, derive_key(b"x"), b"v11");
        assert!(decrypt_value(&enc, ".google.com", 24, &keys).is_err());
    }

    #[test]
    fn wrong_key_fails_cleanly() {
        let keys = Keys::new(Some(&Secret::new("right")));
        let enc = encrypt_value("abc", ".google.com", 24, derive_key(b"wrong"), b"v11");
        assert!(decrypt_value(&enc, ".google.com", 24, &keys).is_err());
    }

    #[test]
    fn domains() {
        assert!(domain_matches(".google.com", "flow.google.com"));
        assert!(domain_matches(".google.com", "google.com"));
        assert!(!domain_matches(".google.com", "evilgoogle.com"));
        assert!(domain_matches("flow.google.com", "flow.google.com"));
        assert!(!domain_matches("flow.google.com", "x.flow.google.com"));
        assert!(is_flow_session_domain(".google.com"));
        assert!(!is_flow_session_domain("mail.google.com"));
        assert!(!is_flow_session_domain(".youtube.com"));
    }

    #[test]
    fn time_conversion() {
        assert_eq!(chrome_time_to_unix(0), None);
        assert_eq!(
            chrome_time_to_unix(13_000_000_000_000_000),
            Some(13_000_000_000 - WINDOWS_EPOCH_OFFSET_S)
        );
    }

    #[test]
    fn snapshot_reads_plain_and_encrypted() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("Cookies");
        let c = Connection::open(&db).unwrap();
        c.execute_batch(
            "CREATE TABLE meta(key TEXT, value TEXT); INSERT INTO meta VALUES('version','24');
             CREATE TABLE cookies(host_key TEXT, name TEXT, value TEXT, encrypted_value BLOB, path TEXT,
               expires_utc INTEGER, is_secure INTEGER, is_httponly INTEGER, samesite INTEGER);",
        )
        .unwrap();
        let enc = encrypt_value("sid-secret", ".google.com", 24, derive_key(b"pw"), b"v11");
        c.execute(
            "INSERT INTO cookies VALUES('.google.com','SID','',?1,'/',13500000000000000,1,0,-1)",
            [enc],
        )
        .unwrap();
        c.execute(
            "INSERT INTO cookies VALUES('flow.google.com','plain','p','', '/',0,1,1,1)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO cookies VALUES('mail.google.com','GMAIL_AT','x','', '/',0,1,1,1)",
            [],
        )
        .unwrap();
        drop(c);
        let before = std::fs::read(&db).unwrap();
        let (cookies, failed) =
            read_flow_cookies(&db, &Keys::new(Some(&Secret::new("pw")))).unwrap();
        assert_eq!(failed, 0);
        assert_eq!(cookies.len(), 2);
        let sid = cookies.iter().find(|c| c.name == "SID").unwrap();
        assert_eq!(sid.value.expose(), "sid-secret");
        assert!(sid.secure);
        assert!(has_google_signin(&cookies, 0));
        // The source file is untouched.
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }
}
