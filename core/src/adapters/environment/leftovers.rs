use std::collections::HashSet;
use std::fs;
use std::path::Path;

use super::artifacts::create_private_directory;
use crate::adapters::private_fs::{ensure_no_symlink_components, ensure_owned_by_current_user};
use crate::domain::environment::PreparedEnvironmentBundle;
use crate::domain::error::MmError;
use crate::domain::operation::OperationId;

pub(super) fn dispose_bundle(
    run_directory: &Path,
    bundle: &PreparedEnvironmentBundle,
) -> Result<(), MmError> {
    if bundle.root.parent() != Some(run_directory)
        || bundle.root.file_name().and_then(|name| name.to_str())
            != Some(bundle.operation_id.0.to_string().as_str())
    {
        return Err(MmError::Environment {
            message: "refusing to dispose an environment bundle outside the run directory"
                .to_owned(),
        });
    }
    remove_tree(&bundle.root, "disposing environment bundle")
}

pub(super) fn discard_bundle(
    run_directory: &Path,
    operation_id: OperationId,
) -> Result<(), MmError> {
    if !run_directory.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(run_directory).map_err(|source| MmError::Io {
        context: "enumerating private environment operation directories".to_owned(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| MmError::Io {
            context: "enumerating a private environment operation directory".to_owned(),
            source,
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if entry_operation(name) == Some(operation_id) {
            ensure_owned_by_current_user(&entry.path())?;
            remove_tree(
                &entry.path(),
                "removing the environment bundle an interrupted step left",
            )?;
        }
    }
    Ok(())
}

pub(super) fn reconcile_bundles(
    run_directory: &Path,
    active_operations: &HashSet<OperationId>,
) -> Result<(), MmError> {
    if !run_directory.exists() {
        return Ok(());
    }
    create_private_directory(run_directory)?;
    let entries = fs::read_dir(run_directory).map_err(|source| MmError::Io {
        context: "enumerating private environment operation directories".to_owned(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| MmError::Io {
            context: "enumerating a private environment operation directory".to_owned(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| MmError::Io {
            context: "inspecting a private environment operation entry".to_owned(),
            source,
        })?;
        if !file_type.is_dir() {
            return Err(MmError::Security {
                message: "environment operation storage contains a non-directory entry".to_owned(),
            });
        }
        ensure_owned_by_current_user(&path)?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| MmError::Security {
            message: "environment operation storage contains a non-Unicode entry".to_owned(),
        })?;
        let operation_id = entry_operation(name).ok_or_else(|| MmError::Security {
            message: format!("environment operation directory '{name}' has an invalid ID"),
        })?;
        if !active_operations.contains(&operation_id) {
            fs::remove_dir_all(&path).map_err(|source| MmError::Io {
                context: "removing an orphaned environment operation directory".to_owned(),
                source,
            })?;
        }
    }
    Ok(())
}

/// The operation of `<id>`, a bundle, or `.<id>.<nonce>.tmp`, its staging.
fn entry_operation(name: &str) -> Option<OperationId> {
    let id = match name.strip_prefix('.') {
        Some(staging) => {
            let (id, nonce) = staging.strip_suffix(".tmp")?.split_once('.')?;
            match uuid::Uuid::parse_str(nonce) {
                Ok(_) => id,
                Err(_) => return None,
            }
        }
        None => name,
    };
    match uuid::Uuid::parse_str(id) {
        Ok(id) => Some(OperationId(id)),
        Err(_) => None,
    }
}

fn remove_tree(path: &Path, context: &str) -> Result<(), MmError> {
    ensure_no_symlink_components(path)?;
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(MmError::Io {
            context: format!("{context} {}", path.display()),
            source,
        }),
    }
}
