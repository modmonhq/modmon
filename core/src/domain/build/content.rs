use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::is_sha256_digest;

const CONTENT_TAG_PREFIX: &str = "mm-content-";

const REFERENCE_TYPE: &str = "vnd.docker.reference.type";

/// The images an OCI index lists, as `(os/arch[/variant], digest)`, without
/// the attestations that point at them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedImages(BTreeSet<(String, String)>);

#[derive(Deserialize)]
struct Index {
    manifests: Option<Vec<IndexEntry>>,
}

#[derive(Deserialize)]
struct IndexEntry {
    digest: String,
    platform: Option<Platform>,
    #[serde(default)]
    annotations: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct Platform {
    os: String,
    architecture: String,
    variant: Option<String>,
}

impl IndexedImages {
    /// `None` when `document` is a single image manifest or lists no image.
    pub fn parse(document: &str) -> Result<Option<Self>, String> {
        let index: Index = serde_json::from_str(document).map_err(|error| {
            format!(
                "the image index is not valid JSON: {}",
                crate::domain::error::printed(&error.to_string())
            )
        })?;
        let Some(manifests) = index.manifests else {
            return Ok(None);
        };
        let mut images = BTreeSet::new();
        for entry in manifests {
            if entry.annotations.contains_key(REFERENCE_TYPE) {
                continue;
            }
            if !is_sha256_digest(&entry.digest) {
                return Err("the image index lists an invalid digest".to_owned());
            }
            let platform = entry.platform.map_or_else(String::new, |platform| {
                let mut name = format!("{}/{}", platform.os, platform.architecture);
                if let Some(variant) = platform.variant.filter(|variant| !variant.is_empty()) {
                    name.push('/');
                    name.push_str(&variant);
                }
                name
            });
            images.insert((platform, entry.digest));
        }
        Ok((!images.is_empty()).then_some(Self(images)))
    }

    /// The tag that names every index with these images in one repository.
    #[must_use]
    pub fn content_tag(&self) -> String {
        let mut hasher = Sha256::new();
        for (platform, digest) in &self.0 {
            hasher.update(format!("{platform} {digest}\n").as_bytes());
        }
        let key = hex(&hasher.finalize());
        format!("{CONTENT_TAG_PREFIX}{}", &key[..32])
    }
}

/// The digest of a manifest from its exact bytes, as a registry computes it.
#[must_use]
pub fn manifest_digest(document: &str) -> String {
    format!("sha256:{}", hex(&Sha256::digest(document.as_bytes())))
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}
