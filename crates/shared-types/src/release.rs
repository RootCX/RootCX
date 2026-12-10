//! A release is everything one deploy uploads. It is built once and promoted
//! unchanged from environment to environment; its digest identifies it. The CLI
//! writes it and Core reads it, so both use this module.

use sha2::{Digest, Sha256};
use std::io::Read;

use crate::AppManifest;

#[derive(Debug)]
pub struct ReleaseError(String);

impl std::fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ReleaseError {}

type Result<T> = std::result::Result<T, ReleaseError>;

fn invalid(detail: impl std::fmt::Display) -> ReleaseError {
    ReleaseError(format!("not a release archive: {detail}"))
}

const MANIFEST: &str = "manifest.json";
const BACKEND: &str = "backend.tar.gz";
const FRONTEND: &str = "frontend.tar.gz";

/// A release Core keeps for an app; the active one runs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseInfo {
    pub digest: String,
    pub commit: Option<String>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub activated_at: String,
    pub activated_by: Option<String>,
    pub active: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Release {
    pub manifest: Vec<u8>,
    pub backend: Option<Vec<u8>>,
    pub frontend: Option<Vec<u8>>,
}

impl Release {
    pub fn manifest(&self) -> Result<AppManifest> {
        serde_json::from_slice(&self.manifest).map_err(|e| ReleaseError(format!("invalid manifest.json: {e}")))
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut tar = tar::Builder::new(Vec::new());
        let parts = [(MANIFEST, Some(&self.manifest)), (BACKEND, self.backend.as_ref()), (FRONTEND, self.frontend.as_ref())];
        for (name, data) in parts {
            let Some(data) = data else { continue };
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            tar.append_data(&mut header, name, data.as_slice()).map_err(|e| ReleaseError(e.to_string()))?;
        }
        tar.into_inner().map_err(|e| ReleaseError(e.to_string()))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut release = Release::default();
        let mut archive = tar::Archive::new(bytes);
        for entry in archive.entries().map_err(invalid)? {
            let mut entry = entry.map_err(invalid)?;
            let name = entry.path().map_err(invalid)?.to_string_lossy().into_owned();
            let mut data = Vec::new();
            entry.read_to_end(&mut data).map_err(invalid)?;
            match name.as_str() {
                MANIFEST => release.manifest = data,
                BACKEND => release.backend = Some(data),
                FRONTEND => release.frontend = Some(data),
                other => return Err(invalid(format!("unexpected entry {other}"))),
            }
        }
        if release.manifest.is_empty() {
            return Err(invalid(format!("no {MANIFEST}")));
        }
        Ok(release)
    }
}

pub fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_reads_back_what_was_built() {
        for release in [
            Release { manifest: b"{}".to_vec(), backend: Some(b"be".to_vec()), frontend: Some(b"fe".to_vec()) },
            Release { manifest: b"{}".to_vec(), backend: None, frontend: Some(b"fe".to_vec()) },
            Release { manifest: b"{}".to_vec(), backend: Some(b"be".to_vec()), frontend: None },
        ] {
            let bytes = release.to_bytes().unwrap();
            assert_eq!(Release::from_bytes(&bytes).unwrap(), release);
            assert_eq!(bytes, release.to_bytes().unwrap(), "the same release must keep the same digest");
        }
    }

    #[test]
    fn anything_else_is_rejected() {
        let foreign = |name: &str| {
            let mut tar = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_cksum();
            tar.append_data(&mut header, name, &b"{}"[..]).unwrap();
            tar.into_inner().unwrap()
        };
        for (label, bytes) in [
            ("not a tar", b"hello".to_vec()),
            ("empty", Vec::new()),
            ("unexpected entry", foreign("backend/index.ts")),
            ("no manifest", foreign(BACKEND)),
        ] {
            assert!(Release::from_bytes(&bytes).is_err(), "{label} must be rejected");
        }
    }
}
