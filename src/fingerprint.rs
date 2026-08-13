//! Defensive, read-only observation of Cargo's `.fingerprint/` directories.
//!
//! The fingerprint format is Cargo-internal with no stability guarantee, and
//! its hash fields are opaque `u64`s an external tool cannot recompute. We
//! therefore only *observe*: `invoked.timestamp` mtimes as the liveness
//! signal, and the JSON files' `rustc`/`features` fields for cohort grouping.
//! Any parse failure degrades to `None` — never to a wrong answer.

use serde::Serialize;
use std::path::Path;
use std::time::SystemTime;

#[derive(Debug, Serialize)]
pub struct UnitInfo {
    /// Fingerprint directory name, e.g. `serde-8f3a1b2c3d4e5f60`.
    pub name: String,
    /// Trailing 16-hex-digit unit hash, if present.
    pub hash: Option<String>,
    /// mtime of `invoked.timestamp` (unix seconds) — refreshed on every build
    /// this unit participates in.
    pub invoked_unix: Option<u64>,
    /// Opaque hash of the rustc version that produced this unit.
    pub rustc_hash: Option<u64>,
    /// Human-readable feature list recorded in the fingerprint.
    pub features: Option<String>,
    /// Bytes used by the fingerprint directory itself.
    pub dir_bytes: u64,
}

pub fn scan_unit(dir: &Path) -> UnitInfo {
    let name = dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let hash = trailing_hash(&name);
    let mut invoked_unix = None;
    let mut rustc_hash = None;
    let mut features = None;
    let mut dir_bytes = 0u64;

    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if let Ok(md) = e.metadata() {
                if md.is_file() {
                    dir_bytes += md.len();
                }
                if p.file_name().map(|n| n == "invoked.timestamp").unwrap_or(false) {
                    invoked_unix = md.modified().ok().and_then(unix_secs);
                }
            }
            if rustc_hash.is_none()
                && p.extension().map(|x| x == "json").unwrap_or(false)
            {
                if let Ok(text) = std::fs::read_to_string(&p) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                        rustc_hash = v.get("rustc").and_then(|x| x.as_u64());
                        features = v
                            .get("features")
                            .and_then(|x| x.as_str())
                            .map(str::to_owned);
                    }
                }
            }
        }
    }

    UnitInfo {
        name,
        hash,
        invoked_unix,
        rustc_hash,
        features,
        dir_bytes,
    }
}

/// Extract a trailing `-<16 hex>` unit hash from a file stem or dir name.
pub fn trailing_hash(stem: &str) -> Option<String> {
    let (_, h) = stem.rsplit_once('-')?;
    (h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit())).then(|| h.to_string())
}

pub fn unix_secs(t: SystemTime) -> Option<u64> {
    t.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}
