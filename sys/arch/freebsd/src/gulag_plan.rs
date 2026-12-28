//! GULAG policy compilation for the FreeBSD sandbox.
//!
//! This produces requirements, NOT a proof of enforcement. GULAG revalidates
//! sources and destinations while constructing the private jail view.
//! This module does not mount `/` beneath itself, create reserved
//! entries on host writable roots, attach a jail, or execute any command.
//!
//! Sources are resolved for planning only; the worker must pin and
//! validate objects and jail destinations again when applying the plan.

use alcatraz_base::error::{AlcatrazError, Result};
use chaos_ipc::protocol::{SocketPolicy, VfsPolicy};
use chaos_parole::sandbox::{
    has_full_disk_read_access, has_full_disk_write_access, writable_roots,
};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayAccess {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NullfsOverlay {
    /// Canonical host source, not an untrusted mount command argument.
    pub source: PathBuf,
    /// Absolute path *within* the future jail, never a host mount destination.
    pub jail_path: PathBuf,
    pub access: OverlayAccess,
}

impl NullfsOverlay {
    pub(crate) fn reopens_readonly_ancestor(&self, overlays: &[Self]) -> bool {
        self.access == OverlayAccess::ReadWrite
            && overlays.iter().any(|other| {
                other.access == OverlayAccess::ReadOnly
                    && self.jail_path.starts_with(&other.jail_path)
            })
    }
}

pub(crate) const MAX_OVERLAYS: usize = 256;
pub(crate) const TOO_MANY_OVERLAYS: &str = "jail plan exceeds 256 overlays";
pub(crate) const REOPENS_READONLY: &str = "a writable overlay would reopen a read-only ancestor";

pub(crate) fn parent_first(left: &Path, right: &Path) -> Ordering {
    left.components()
        .count()
        .cmp(&right.components().count())
        .then_with(|| left.cmp(right))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilesystemPlan {
    /// No filesystem restriction was requested.
    Unrestricted,
    /// Requires an isolated read-only host view, plus these ordered overlays.
    /// This is not shorthand for a single recursive nullfs mount of `/`.
    ReadOnlyHostView { overlays: Vec<NullfsOverlay> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GulagPlan {
    pub filesystem: FilesystemPlan,
    /// ABI-1 process/network policy. Never represents filesystem enforcement.
    pub credential_label: String,
}

impl GulagPlan {
    pub fn requires_jail(&self) -> bool {
        !matches!(self.filesystem, FilesystemPlan::Unrestricted)
    }
}

pub(crate) fn unsupported(message: impl Into<String>) -> AlcatrazError {
    AlcatrazError::UnsupportedOperation(message.into())
}

/// Compile the initial full-read subset. Unsupported layouts are rejected,
/// rather than dropping a carveout or changing its meaning to make it mountable.
pub fn compile(vfs: &VfsPolicy, network: SocketPolicy, cwd: &Path) -> Result<GulagPlan> {
    if !has_full_disk_read_access(vfs) {
        return Err(unsupported(
            "the initial jail planner supports full-read policies only",
        ));
    }
    let credential_label = crate::gulag_mac::process_label(network);
    if has_full_disk_write_access(vfs) {
        return Ok(GulagPlan {
            filesystem: FilesystemPlan::Unrestricted,
            credential_label,
        });
    }
    validate_path(cwd)?;
    let mut entries = BTreeMap::<PathBuf, OverlayAccess>::new();
    for root in writable_roots(vfs, cwd) {
        let source = existing_source(root.root.as_path())?;
        if source == Path::new("/") {
            return Err(unsupported(
                "a writable alias of / cannot be represented as a restricted overlay",
            ));
        }
        entries.entry(source).or_insert(OverlayAccess::ReadWrite);
        for carveout in root.read_only_subpaths {
            let source = existing_carveout(carveout.as_path()).map_err(|error| {
                unsupported(format!(
                    "cannot plan read-only carveout {}: {error}; \
                     missing mountpoints must not be silently omitted or created on the host",
                    carveout.display()
                ))
            })?;
            entries.insert(source, OverlayAccess::ReadOnly);
        }
    }
    if entries.len() > MAX_OVERLAYS {
        return Err(unsupported(TOO_MANY_OVERLAYS));
    }
    let mut overlays: Vec<_> = entries
        .into_iter()
        .map(|(source, access)| NullfsOverlay {
            jail_path: source.clone(),
            source,
            access,
        })
        .collect();
    // A child RW mount would reopen a protected ancestor. Refuse the layout
    // rather than silently granting access or depending on mount order.
    if overlays
        .iter()
        .any(|overlay| overlay.reopens_readonly_ancestor(&overlays))
    {
        return Err(unsupported(REOPENS_READONLY));
    }
    // Parents before children; read-only carveouts cover the writable mount,
    // not the other way round. PathBuf comparisons are component-aware.
    overlays.sort_by(|a, b| parent_first(&a.jail_path, &b.jail_path));
    // A workspace and harness scratch directories can already be under
    // writable /tmp. Keep every protection, but don't stack another nullfs
    // mount for an identical grant. Check for read-only reopens first.
    let mut writable = Vec::<PathBuf>::new();
    overlays.retain(|overlay| {
        if overlay.access == OverlayAccess::ReadOnly {
            return true;
        }
        if writable.iter().any(|root| overlay.source.starts_with(root)) {
            return false;
        }
        writable.push(overlay.source.clone());
        true
    });
    Ok(GulagPlan {
        filesystem: FilesystemPlan::ReadOnlyHostView { overlays },
        credential_label,
    })
}

fn validate_path(path: &Path) -> Result<()> {
    if !path.is_absolute()
        || path.as_os_str().as_bytes().contains(&0)
        || path.components().any(|c| c == Component::ParentDir)
    {
        return Err(unsupported(
            "jail policy paths must be absolute and contain no .. or NUL",
        ));
    }
    Ok(())
}

fn existing_source(path: &Path) -> Result<PathBuf> {
    validate_path(path)?;
    let source = std::fs::canonicalize(path)?;
    let metadata = std::fs::metadata(&source)?;
    if !metadata.is_dir() {
        return Err(unsupported(
            "the initial GULAG view supports existing directory overlays only",
        ));
    }
    Ok(source)
}

fn existing_carveout(path: &Path) -> Result<PathBuf> {
    validate_path(path)?;
    let mut prefix = PathBuf::from("/");
    for component in path.components() {
        if let Component::Normal(name) = component {
            prefix.push(name);
            if std::fs::symlink_metadata(&prefix)?.file_type().is_symlink() {
                return Err(unsupported(
                    "the initial jail planner cannot mask a literal read-only symlink path",
                ));
            }
        }
    }
    existing_source(path)
}

#[cfg(test)]
mod tests;
