//! Secret Service (libsecret / gnome-keyring / `KWallet` bridge) access.
//!
//! Two uses:
//! * read a Chromium-family browser's safe-storage password (`chrome_libsecret_os_crypt_password_v2`
//!   items, keyed by the `application` attribute: `brave` for Brave, `t3code` for T3 Code's
//!   Electron, `chrome` for Chrome), to decrypt that browser's cookie store;
//! * keep flowtap's own small secrets under `application = flowtap`.
//!
//! Secrets are returned as [`Secret`] and never logged.

use std::collections::HashMap;

use secret_service::{EncryptionType, SecretService};

use crate::error::{Error, Result};
use crate::redact::Secret;

const CHROME_SCHEMAS: [&str; 2] = [
    "chrome_libsecret_os_crypt_password_v2",
    "chrome_libsecret_os_crypt_password_v1",
];
const FLOWTAP_APP: &str = "flowtap";

async fn connect() -> Result<SecretService<'static>> {
    SecretService::connect(EncryptionType::Dh)
        .await
        .map_err(|e| Error::Keyring(format!("cannot reach the Secret Service: {e}")))
}

async fn find_one(ss: &SecretService<'_>, attrs: HashMap<&str, &str>) -> Result<Option<Vec<u8>>> {
    let found = ss
        .search_items(attrs)
        .await
        .map_err(|e| Error::Keyring(format!("search failed: {e}")))?;
    if let Some(item) = found.unlocked.first() {
        let secret = item
            .get_secret()
            .await
            .map_err(|e| Error::Keyring(format!("read failed: {e}")))?;
        return Ok(Some(secret));
    }
    if let Some(item) = found.locked.first() {
        item.unlock()
            .await
            .map_err(|e| Error::Keyring(format!("unlock refused: {e}")))?;
        let secret = item
            .get_secret()
            .await
            .map_err(|e| Error::Keyring(format!("read failed: {e}")))?;
        return Ok(Some(secret));
    }
    Ok(None)
}

/// The safe-storage password a Chromium-family browser stored for `application`.
///
/// `Ok(None)` when no such item exists (the browser then used the hard-coded `peanuts`
/// password for `v10` values, or `--password-store=basic`).
pub async fn chromium_safe_storage_password(application: &str) -> Result<Option<Secret>> {
    let ss = connect().await?;
    for schema in CHROME_SCHEMAS {
        let attrs = HashMap::from([("xdg:schema", schema), ("application", application)]);
        if let Some(bytes) = find_one(&ss, attrs).await? {
            let text = String::from_utf8(bytes)
                .map_err(|_| Error::Keyring("safe-storage password is not UTF-8".into()))?;
            return Ok(Some(Secret::new(text)));
        }
    }
    Ok(None)
}

/// Store one of flowtap's own secrets.
pub async fn store(name: &str, value: &Secret) -> Result<()> {
    let ss = connect().await?;
    let coll = ss
        .get_default_collection()
        .await
        .map_err(|e| Error::Keyring(format!("no default collection: {e}")))?;
    coll.ensure_unlocked()
        .await
        .map_err(|e| Error::Keyring(format!("collection locked: {e}")))?;
    let attrs = HashMap::from([("application", FLOWTAP_APP), ("name", name)]);
    coll.create_item(
        &format!("flowtap {name}"),
        attrs,
        value.expose().as_bytes(),
        true,
        "text/plain",
    )
    .await
    .map_err(|e| Error::Keyring(format!("store failed: {e}")))?;
    Ok(())
}

/// Read one of flowtap's own secrets.
pub async fn lookup(name: &str) -> Result<Option<Secret>> {
    let ss = connect().await?;
    let attrs = HashMap::from([("application", FLOWTAP_APP), ("name", name)]);
    Ok(find_one(&ss, attrs)
        .await?
        .map(|b| Secret::new(String::from_utf8_lossy(&b).into_owned())))
}

/// Delete one of flowtap's own secrets; `Ok(false)` when absent.
pub async fn delete(name: &str) -> Result<bool> {
    let ss = connect().await?;
    let attrs = HashMap::from([("application", FLOWTAP_APP), ("name", name)]);
    let found = ss
        .search_items(attrs)
        .await
        .map_err(|e| Error::Keyring(format!("search failed: {e}")))?;
    let mut deleted = false;
    for item in found.unlocked.iter().chain(found.locked.iter()) {
        item.delete()
            .await
            .map_err(|e| Error::Keyring(format!("delete failed: {e}")))?;
        deleted = true;
    }
    Ok(deleted)
}
