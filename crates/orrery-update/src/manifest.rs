//! Release manifest schema, version comparison, and URL validation.

use std::collections::BTreeMap;

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::{InstallTarget, UpdateError};

/// Current supported manifest schema version.
pub const MANIFEST_SCHEMA: u32 = 1;

/// Default release manifest URL hosted on GitHub Releases (avoids GitHub REST API rate limits).
pub const DEFAULT_MANIFEST_URL: &str =
    "https://github.com/stopinet/orrery/releases/latest/download/latest.json";

/// Release manifest uploaded alongside release artifacts (`latest.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub schema: u32,
    pub version: String,
    pub release_url: String,
    pub targets: BTreeMap<String, TargetAsset>,
}

/// Downloadable release artifact for one platform target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetAsset {
    pub url: String,
    pub sha256: String,
}

impl ReleaseManifest {
    /// Parses and validates a JSON manifest.
    pub fn parse(bytes: &[u8], allow_http: bool) -> Result<Self, UpdateError> {
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|e| UpdateError::InvalidManifest(format!("invalid JSON: {e}")))?;
        if manifest.schema != MANIFEST_SCHEMA {
            return Err(UpdateError::InvalidManifest(format!(
                "unsupported schema version {} (expected {MANIFEST_SCHEMA})",
                manifest.schema
            )));
        }
        parse_version(&manifest.version)?;
        validate_url(&manifest.release_url, allow_http)?;
        for (target, asset) in &manifest.targets {
            validate_url(&asset.url, allow_http).map_err(|e| {
                UpdateError::InvalidManifest(format!("invalid URL for target {target}: {e}"))
            })?;
            validate_sha256_hex(&asset.sha256).map_err(|e| {
                UpdateError::InvalidManifest(format!("invalid sha256 for target {target}: {e}"))
            })?;
        }
        Ok(manifest)
    }

    /// Returns the asset entry matching `target`, if published in this manifest.
    pub fn asset_for(&self, target: &InstallTarget) -> Option<&TargetAsset> {
        self.targets.get(target.manifest_key())
    }
}

/// Parses a semver version, tolerating a leading `v`.
pub fn parse_version(raw: &str) -> Result<Version, UpdateError> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    Version::parse(trimmed)
        .map_err(|e| UpdateError::InvalidManifest(format!("invalid version {raw:?}: {e}")))
}

/// Returns `true` strictly when `candidate` is newer than `current`.
pub fn is_newer(current: &str, candidate: &str) -> Result<bool, UpdateError> {
    let cur = parse_version(current)?;
    let cand = parse_version(candidate)?;
    Ok(cand > cur)
}

/// Returns the `.sig` companion URL for a manifest URL (preserving query strings if any).
pub fn signature_url(manifest_url: &str) -> String {
    if let Some((base, query)) = manifest_url.split_once('?') {
        format!("{base}.sig?{query}")
    } else {
        format!("{manifest_url}.sig")
    }
}

/// Validates that a URL uses HTTPS (or HTTP only when `allow_http` is enabled for tests).
pub fn validate_url(url: &str, allow_http: bool) -> Result<(), UpdateError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(UpdateError::InvalidManifest("empty URL".into()));
    }
    if trimmed.starts_with("https://") {
        return Ok(());
    }
    if allow_http && trimmed.starts_with("http://") {
        return Ok(());
    }
    Err(UpdateError::InvalidManifest(format!(
        "URL must use https:// (got {trimmed:?})"
    )))
}

fn validate_sha256_hex(hex_str: &str) -> Result<(), UpdateError> {
    let bytes = hex::decode(hex_str.trim())
        .map_err(|e| UpdateError::InvalidManifest(format!("bad hex: {e}")))?;
    if bytes.len() != 32 {
        return Err(UpdateError::InvalidManifest(format!(
            "expected 32-byte sha256 digest, got {} bytes",
            bytes.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_manifest_json(version: &str, url: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "version": version,
            "release_url": "https://github.com/stopinet/orrery/releases/tag/v0.2.0",
            "targets": {
                "x86_64-unknown-linux-gnu": {
                    "url": url,
                    "sha256": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                }
            }
        }))
        .unwrap()
    }

    #[test]
    fn parses_valid_manifest_and_compares_versions() {
        let raw = sample_manifest_json(
            "0.2.0",
            "https://github.com/stopinet/orrery/releases/download/v0.2.0/orrery-0.2.0-linux-x86_64.tar.gz",
        );
        let manifest = ReleaseManifest::parse(&raw, false).unwrap();
        assert_eq!(manifest.version, "0.2.0");
        assert!(is_newer("0.1.0", &manifest.version).unwrap());
        assert!(!is_newer("0.2.0", &manifest.version).unwrap());
        assert!(!is_newer("0.3.0", &manifest.version).unwrap());
        assert!(is_newer("v0.1.9", "v0.2.0").unwrap());
    }

    #[test]
    fn rejects_non_https_urls_unless_allowed() {
        let raw = sample_manifest_json("0.2.0", "http://example.com/orrery.tar.gz");
        assert!(ReleaseManifest::parse(&raw, false).is_err());
        assert!(ReleaseManifest::parse(&raw, true).is_ok());
    }

    #[test]
    fn rejects_wrong_schema_and_short_sha256() {
        let bad_schema = serde_json::to_vec(&serde_json::json!({
            "schema": 2,
            "version": "0.2.0",
            "release_url": "https://example.com",
            "targets": {}
        }))
        .unwrap();
        assert!(ReleaseManifest::parse(&bad_schema, false).is_err());

        let bad_sha = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "version": "0.2.0",
            "release_url": "https://example.com",
            "targets": {
                "x86_64-unknown-linux-gnu": {
                    "url": "https://example.com/a.tar.gz",
                    "sha256": "deadbeef"
                }
            }
        }))
        .unwrap();
        assert!(ReleaseManifest::parse(&bad_sha, false).is_err());
    }

    #[test]
    fn signature_url_preserves_query_string() {
        assert_eq!(
            signature_url("https://example.com/latest.json"),
            "https://example.com/latest.json.sig"
        );
        assert_eq!(
            signature_url("https://example.com/latest.json?token=1"),
            "https://example.com/latest.json.sig?token=1"
        );
    }
}
