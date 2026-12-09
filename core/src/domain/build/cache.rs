use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use super::ImageBuildUnitPlan;

const MAX_CACHE_SPEC_BYTES: usize = 512;

/// Whether a BuildKit cache spec imports (`--cache-from`) or exports (`--cache-to`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildCacheDirection {
    From,
    To,
}

/// BuildKit cache backend named by a spec's `type=` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildCacheType {
    Registry,
    Gha,
    Local,
    Inline,
    S3,
    Azblob,
}

impl BuildCacheType {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "registry" => Ok(Self::Registry),
            "gha" => Ok(Self::Gha),
            "local" => Ok(Self::Local),
            "inline" => Ok(Self::Inline),
            "s3" => Ok(Self::S3),
            "azblob" => Ok(Self::Azblob),
            other => Err(format!(
                "unsupported build cache type '{other}'; supported types are registry, gha, local, inline, s3, and azblob"
            )),
        }
    }
}

/// Parses the `type=` backend of a validated BuildKit cache spec.
#[must_use]
pub fn build_cache_type(spec: &str) -> Option<BuildCacheType> {
    spec.split(',').find_map(|entry| {
        let (key, value) = entry.split_once('=')?;
        if key == "type" {
            BuildCacheType::parse(value).ok()
        } else {
            None
        }
    })
}

/// Validates a BuildKit `--cache-from` or `--cache-to` specification.
pub fn validate_build_cache_spec(
    spec: &str,
    direction: BuildCacheDirection,
) -> Result<BuildCacheType, String> {
    if spec.is_empty() || spec.len() > MAX_CACHE_SPEC_BYTES {
        return Err(format!(
            "build cache spec must be non-empty and at most {MAX_CACHE_SPEC_BYTES} bytes"
        ));
    }
    if spec.starts_with('-') {
        return Err("build cache spec must not start with '-'".to_owned());
    }
    if spec.chars().any(|character| {
        character.is_whitespace()
            || character.is_control()
            || matches!(character, '\'' | '"' | '`' | ';' | '|')
    }) {
        return Err(
            "build cache spec must not contain whitespace, control characters, quotes, or shell separators"
                .to_owned(),
        );
    }

    let mut entries = BTreeMap::new();
    for pair in spec.split(',') {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(format!(
                "build cache entry '{pair}' must use key=value form"
            ));
        };
        if !is_cache_key(key) || value.is_empty() {
            return Err(format!(
                "build cache entry '{pair}' has an invalid key or empty value"
            ));
        }
        if is_credential_key(key) {
            return Err(format!(
                "build cache option '{key}' must not embed credentials in configuration; supply cache credentials through the build environment"
            ));
        }
        if entries.insert(key, value).is_some() {
            return Err(format!("build cache spec repeats option '{key}'"));
        }
    }

    let kind = entries
        .get("type")
        .ok_or_else(|| "build cache spec must declare type=<backend>".to_owned())?;
    let cache_type = BuildCacheType::parse(kind)?;
    validate_cache_mode(entries.get("mode").copied(), direction)?;
    validate_cache_backend(cache_type, &entries, direction)?;
    Ok(cache_type)
}

pub(super) fn validate_unit_cache(
    unit: &ImageBuildUnitPlan,
    publish: bool,
    has_local_engine: bool,
) -> Result<(), String> {
    if has_local_engine && (!unit.cache_from.is_empty() || !unit.cache_to.is_empty()) {
        return Err(format!(
            "module '{}' cannot configure Buildx cache for a local engine build",
            unit.module
        ));
    }
    if !publish && !unit.cache_to.is_empty() {
        return Err(format!(
            "module '{}' cannot export BuildKit cache when publish is disabled",
            unit.module
        ));
    }
    validate_cache_list(
        &unit.module,
        "cache-from",
        &unit.cache_from,
        BuildCacheDirection::From,
    )?;
    validate_cache_list(
        &unit.module,
        "cache-to",
        &unit.cache_to,
        BuildCacheDirection::To,
    )?;
    Ok(())
}

fn validate_cache_list(
    module: &str,
    field: &str,
    specs: &[String],
    direction: BuildCacheDirection,
) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for spec in specs {
        validate_build_cache_spec(spec, direction)
            .map_err(|reason| format!("module '{module}' {field} '{spec}' is invalid: {reason}"))?;
        if !seen.insert(spec) {
            return Err(format!(
                "module '{module}' lists {field} '{spec}' more than once"
            ));
        }
    }
    Ok(())
}

fn validate_cache_mode(mode: Option<&str>, direction: BuildCacheDirection) -> Result<(), String> {
    let Some(mode) = mode else {
        return Ok(());
    };
    if direction == BuildCacheDirection::From {
        return Err("mode= is only valid on cache-to".to_owned());
    }
    if !matches!(mode, "min" | "max") {
        return Err(format!("build cache mode '{mode}' must be min or max"));
    }
    Ok(())
}

fn validate_cache_backend(
    cache_type: BuildCacheType,
    entries: &BTreeMap<&str, &str>,
    direction: BuildCacheDirection,
) -> Result<(), String> {
    match cache_type {
        BuildCacheType::Registry => {
            let reference = entries
                .get("ref")
                .ok_or_else(|| "type=registry requires ref=<image-reference>".to_owned())?;
            if reference.starts_with('-') {
                return Err("registry cache ref must not start with '-'".to_owned());
            }
        }
        BuildCacheType::Gha => {}
        BuildCacheType::Local => {
            let (required, forbidden) = match direction {
                BuildCacheDirection::From => ("src", "dest"),
                BuildCacheDirection::To => ("dest", "src"),
            };
            if entries.contains_key(forbidden) {
                return Err(format!(
                    "type=local must not set {forbidden}= on {}",
                    direction_name(direction)
                ));
            }
            let path = entries
                .get(required)
                .ok_or_else(|| format!("type=local requires {required}=<directory>"))?;
            if Path::new(path)
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            {
                return Err(format!(
                    "type=local {required} path must not contain '..' traversal"
                ));
            }
        }
        BuildCacheType::Inline => {
            if direction == BuildCacheDirection::From {
                return Err(
                    "type=inline is only valid for cache-to; use type=registry,ref=... for cache-from"
                        .to_owned(),
                );
            }
        }
        BuildCacheType::S3 => {
            if !entries.contains_key("bucket") || !entries.contains_key("region") {
                return Err("type=s3 requires bucket=<name> and region=<aws-region>".to_owned());
            }
        }
        BuildCacheType::Azblob => {
            if !entries.contains_key("name") || !entries.contains_key("account_url") {
                return Err(
                    "type=azblob requires account_url=<url> and name=<blob-name>".to_owned(),
                );
            }
        }
    }
    Ok(())
}

const fn direction_name(direction: BuildCacheDirection) -> &'static str {
    match direction {
        BuildCacheDirection::From => "cache-from",
        BuildCacheDirection::To => "cache-to",
    }
}

fn is_cache_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase())
        && key.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

fn is_credential_key(key: &str) -> bool {
    matches!(
        key,
        "token"
            | "password"
            | "secret"
            | "access_key_id"
            | "secret_access_key"
            | "session_token"
            | "shared_access_signature"
    ) || key.contains("secret")
        || key.contains("token")
        || key.contains("password")
        || key.contains("credential")
}
