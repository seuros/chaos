//! GULAG's read-only host view and explicit nullfs overlays. This does NOT
//! execute a child or replace the privilege/authentication boundary.
//!
//! Host mount boundaries are mirrored explicitly: nullfs is not recursive.
//! Synthetic process/control filesystems are masked; devfs exposes only
//! null/zero/random. No host filesystem or global devfs rule is modified.

use crate::gulag_jail::ReadOnlyRootMount;
use crate::gulag_mount::{MountRecord, ScopedMounts, snapshot};
use crate::gulag_plan::{
    FilesystemPlan, MAX_OVERLAYS, NullfsOverlay, OverlayAccess, REOPENS_READONLY,
    TOO_MANY_OVERLAYS, parent_first,
};
use std::collections::BTreeSet;
use std::io;
use std::path::{Component, Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    ReadOnly,
    Devices,
    Mask,
}

/// Provision a read-only host view with explicitly planned overlays. The caller
/// must create a jail using the returned pin, apply process/network policy, and
/// retain ownership until all child processes are removed before cleanup.
pub fn provision(
    plan: &FilesystemPlan,
    parent: &Path,
) -> io::Result<(ScopedMounts, ReadOnlyRootMount)> {
    let before = snapshot()?;
    let layout = inspect(plan, parent, &before)?;
    let Layout {
        overlays,
        sources,
        recipe,
        state_mount,
        mut spacers,
        parent,
    } = layout;
    let mut mounts = ScopedMounts::create(&parent)?;
    spacers.insert(state_mount.id, mounts.state_path().join("spacer"));
    for (mount, action) in recipe {
        let relative = mount
            .target
            .strip_prefix("/")
            .map_err(|_| unsupported("invalid host mount path"))?;
        match action {
            Action::ReadOnly => {
                let writable_tmp = mount.target == Path::new("/tmp")
                    && overlays
                        .iter()
                        .any(|o| o.source == mount.target && o.access == OverlayAccess::ReadWrite);
                mounts.nullfs_checked(&mount.target, relative, !writable_tmp, Some(mount.id))?
            }
            Action::Devices => mounts.minimal_devices(relative)?,
            Action::Mask => mounts.empty_mask(relative)?,
        }
    }
    for (overlay, source) in overlays.iter().zip(sources) {
        if overlay.source == source.target {
            continue;
        }
        let relative = overlay
            .jail_path
            .strip_prefix("/")
            .map_err(|_| unsupported("invalid overlay destination"))?;
        mounts.overlay(
            &spacers[&source.id],
            &overlay.source,
            relative,
            overlay.access == OverlayAccess::ReadOnly,
            source.id,
        )?;
    }
    verify_view(before, mounts)
}

struct Layout<'a> {
    overlays: &'a [NullfsOverlay],
    sources: Vec<&'a MountRecord>,
    recipe: Vec<(&'a MountRecord, Action)>,
    state_mount: &'a MountRecord,
    spacers: std::collections::BTreeMap<crate::gulag_mount::MountId, std::path::PathBuf>,
    parent: std::path::PathBuf,
}

pub(crate) fn preflight(plan: &FilesystemPlan, parent: &Path) -> io::Result<()> {
    inspect(plan, parent, &snapshot()?)?;
    crate::gulag_mount::verify_devices()
}

fn inspect<'a>(
    plan: &'a FilesystemPlan,
    parent: &Path,
    before: &'a [MountRecord],
) -> io::Result<Layout<'a>> {
    let overlays = match plan {
        FilesystemPlan::ReadOnlyHostView { overlays } => overlays,
        FilesystemPlan::Unrestricted => {
            return Err(unsupported(
                "unrestricted commands do not need a GULAG filesystem view",
            ));
        }
    };
    validate_overlays(overlays, before)?;
    let parent = std::fs::canonicalize(parent)?;
    // The launcher normally uses /tmp. Never place its journal or control
    // mount under a writable root, even when /tmp is a separate dataset.
    let parent = if !overlays.is_empty() && parent == Path::new("/tmp") {
        Path::new("/")
    } else {
        &parent
    };
    let sources = workspace_sources(overlays, before, parent)?;
    let recipe = classify(before)?;
    // Keep the jail root on the host root filesystem. Only the spacer
    // follows the workspace; crossing either lock order trips WITNESS.
    let state_mount = backing_mount(parent, before)?;
    if !sources.is_empty() && state_mount.id != backing_mount(Path::new("/"), before)?.id {
        return Err(unsupported(
            "GULAG workspace state requires the host root filesystem",
        ));
    }
    let mut spacers = std::collections::BTreeMap::new();
    for (overlay, source) in overlays.iter().zip(&sources) {
        if overlay.source == source.target {
            continue;
        }
        if state_mount.id != source.id && !spacers.contains_key(&source.id) {
            let spacer = source.target.join(".gulag-spacer");
            crate::gulag_jail::validate_root_ancestry(&spacer)?;
            if overlays.iter().any(|overlay| {
                overlay.source != source.target && spacer.starts_with(&overlay.source)
            }) || std::fs::read_dir(&spacer)?.next().is_some()
            {
                return Err(unsupported("GULAG needs a separate empty spacer directory"));
            }
            spacers.insert(source.id, spacer);
        }
    }
    Ok(Layout {
        overlays,
        sources,
        recipe,
        state_mount,
        spacers,
        parent: parent.to_owned(),
    })
}

fn verify_view(
    mut before: Vec<MountRecord>,
    mounts: ScopedMounts,
) -> io::Result<(ScopedMounts, ReadOnlyRootMount)> {
    // Detect mount-table changes during setup rather than silently presenting
    // a stale/partial host view. Scoped additions are the only expected change.
    let mut after: Vec<_> = snapshot()?
        .into_iter()
        .filter(|mount| !mount.target.starts_with(mounts.state_path()))
        .collect();
    before.sort_by_key(|mount| mount.id);
    after.sort_by_key(|mount| mount.id);
    if before != after {
        return Err(unsupported(
            "host mount table changed while constructing jail view",
        ));
    }
    let root = ReadOnlyRootMount::open(&mounts.view_path())?;
    Ok((mounts, root))
}

fn backing_mount<'a>(path: &Path, host: &'a [MountRecord]) -> io::Result<&'a MountRecord> {
    host.iter()
        .filter(|mount| path.starts_with(&mount.target))
        .max_by_key(|mount| mount.target.components().count())
        .ok_or_else(|| unsupported("missing GULAG backing mount"))
}

fn workspace_sources<'a>(
    overlays: &[NullfsOverlay],
    host: &'a [MountRecord],
    parent: &Path,
) -> io::Result<Vec<&'a MountRecord>> {
    let mut roots = Vec::new();
    let mut sources = Vec::with_capacity(overlays.len());
    for overlay in overlays {
        let path = overlay.source.as_path();
        if overlay.access == OverlayAccess::ReadWrite {
            if parent.starts_with(path)
                || (path != Path::new("/tmp")
                    && roots.iter().any(|&root| root != Path::new("/tmp")))
            {
                return Err(unsupported(
                    "GULAG supports one workspace plus /tmp, separate from state",
                ));
            }
            roots.push(path);
        } else if !roots.iter().any(|root| path.starts_with(root)) {
            return Err(unsupported("read-only overlay outside writable roots"));
        }
        let source = backing_mount(path, host)?;
        if !matches!(source.filesystem_type.as_str(), "ufs" | "zfs")
            || (source.target == path && path != Path::new("/tmp"))
        {
            return Err(unsupported(
                "GULAG requires a workspace below a UFS or ZFS mount",
            ));
        }
        sources.push(source);
    }
    Ok(sources)
}

fn validate_overlays(overlays: &[NullfsOverlay], host_mounts: &[MountRecord]) -> io::Result<()> {
    if overlays.len() > MAX_OVERLAYS {
        return Err(unsupported(TOO_MANY_OVERLAYS));
    }
    for (index, overlay) in overlays.iter().enumerate() {
        if !is_absolute_mount_path(&overlay.source)
            || !is_absolute_mount_path(&overlay.jail_path)
            || overlay.source == Path::new("/")
            || overlay.jail_path != overlay.source
            || std::fs::canonicalize(&overlay.source)? != overlay.source
            || !std::fs::metadata(&overlay.source)?.is_dir()
        {
            return Err(unsupported("invalid or unsupported directory overlay"));
        }
        if index > 0 && !parent_first(&overlays[index - 1].jail_path, &overlay.jail_path).is_lt() {
            return Err(unsupported(
                "overlays must be uniquely ordered parent before child",
            ));
        }
        if overlay.reopens_readonly_ancestor(overlays) {
            return Err(unsupported(REOPENS_READONLY));
        }
        if host_mounts.iter().any(|mount| {
            mount.target != overlay.source && mount.target.starts_with(&overlay.source)
        }) {
            return Err(unsupported(
                "overlays cannot contain nested host mount boundaries",
            ));
        }
        if host_mounts.iter().any(|mount| {
            overlay.source.starts_with(&mount.target)
                && synthetic_action(&mount.filesystem_type).is_some()
        }) {
            return Err(unsupported(
                "overlays cannot overlap synthetic host filesystems",
            ));
        }
    }
    Ok(())
}

fn is_absolute_mount_path(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

fn synthetic_action(filesystem_type: &str) -> Option<Action> {
    match filesystem_type {
        "devfs" => Some(Action::Devices),
        "procfs" | "linprocfs" | "linsysfs" | "fdescfs" => Some(Action::Mask),
        _ => None,
    }
}

fn classify(table: &[MountRecord]) -> io::Result<Vec<(&MountRecord, Action)>> {
    if table.len() > 256 {
        return Err(unsupported("host mount table exceeds initial view limit"));
    }
    let mut sorted: Vec<_> = table.iter().collect();
    sorted.sort_by(|left, right| parent_first(&left.target, &right.target));
    let mut seen = BTreeSet::new();
    let mut masked = Vec::new();
    let mut result = Vec::new();
    for mount in sorted {
        if !is_absolute_mount_path(&mount.target) || !seen.insert(&mount.target) {
            return Err(unsupported("ambiguous or invalid host mount path"));
        }
        if masked
            .iter()
            .any(|parent: &&Path| mount.target.starts_with(parent))
        {
            continue;
        }
        let action = match mount.filesystem_type.as_str() {
            "zfs" | "ufs" | "tmpfs" | "nfs" | "msdosfs" | "cd9660" | "ext2fs" => {
                Some(Action::ReadOnly)
            }
            kind if mount.target != Path::new("/") => synthetic_action(kind),
            _ => None,
        }
        .ok_or_else(|| unsupported("unsupported host filesystem in read-only view"))?;
        if action != Action::ReadOnly {
            masked.push(mount.target.as_path());
        }
        result.push((mount, action));
    }
    if result
        .first()
        .map(|(mount, action)| (mount.target.as_path(), *action))
        != Some((Path::new("/"), Action::ReadOnly))
    {
        return Err(unsupported("no supported host root mount"));
    }
    Ok(result)
}

fn unsupported(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gulag_mount::MountId;
    use std::path::PathBuf;

    fn mount(id: i32, path: &str, kind: &str) -> MountRecord {
        MountRecord {
            id: MountId([id, 0]),
            target: PathBuf::from(path),
            filesystem_type: kind.into(),
            mounted_from: PathBuf::from("fixture"),
            flags: 0,
        }
    }

    #[test]
    fn workspace_requires_supported_backing_and_separate_state() {
        use crate::gulag_plan;
        use chaos_ipc::protocol::{SandboxPolicy, SocketPolicy, VfsPolicy};

        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join(".git")).unwrap();
        std::fs::create_dir(temp.path().join(".chaos")).unwrap();
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: Vec::new(),
            read_only_access: Default::default(),
            network_access: false,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
        };
        let vfs = VfsPolicy::from_sandbox_policy(&policy, temp.path());
        let plan = gulag_plan::compile(&vfs, SocketPolicy::Restricted, temp.path()).unwrap();
        let FilesystemPlan::ReadOnlyHostView { overlays } = &plan.filesystem else {
            panic!("workspace-write must produce a restricted host view");
        };
        let workspace = std::fs::canonicalize(temp.path()).unwrap();

        validate_overlays(overlays, &[mount(1, "/", "zfs")]).unwrap();
        assert_eq!(overlays[0].access, OverlayAccess::ReadWrite);
        assert!(overlays.iter().any(|overlay| {
            overlay.jail_path == workspace.join(".git") && overlay.access == OverlayAccess::ReadOnly
        }));
        let host = [mount(1, "/", "zfs")];
        assert!(workspace_sources(overlays, &host, &workspace).is_err());
        let parent = workspace.parent().unwrap();
        assert!(workspace_sources(overlays, &[mount(1, "/", "tmpfs")], parent).is_err());
        assert_eq!(
            workspace_sources(overlays, &host, parent).unwrap(),
            vec![&host[0]; overlays.len()]
        );
        let separate = [
            mount(1, "/", "ufs"),
            mount(2, parent.to_str().unwrap(), "zfs"),
        ];
        assert_eq!(
            workspace_sources(overlays, &separate, Path::new("/")).unwrap(),
            vec![&separate[1]; overlays.len()]
        );
        let at_root = [mount(1, workspace.to_str().unwrap(), "zfs")];
        assert!(workspace_sources(overlays, &at_root, parent).is_err());
        let mut extra = overlays.clone();
        extra[1].access = OverlayAccess::ReadWrite;
        assert!(workspace_sources(&extra, &host, parent).is_err());
    }

    #[test]
    fn overlays_require_unique_parent_first_order() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let [parent, sibling, child] = ["a", "b", "a/child"].map(|name| {
            let path = root.join(name);
            std::fs::create_dir(&path).unwrap();
            NullfsOverlay {
                source: path.clone(),
                jail_path: path,
                access: OverlayAccess::ReadOnly,
            }
        });
        let host = [mount(1, "/", "zfs")];

        validate_overlays(&[parent.clone(), sibling.clone(), child.clone()], &host).unwrap();
        for overlays in [
            [sibling, parent.clone()],
            [child, parent.clone()],
            [parent.clone(), parent],
        ] {
            assert_eq!(
                validate_overlays(&overlays, &host).unwrap_err().to_string(),
                "overlays must be uniquely ordered parent before child"
            );
        }
    }

    #[test]
    fn overlays_reject_nested_host_mounts_and_readonly_ancestor_reopens() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = std::fs::canonicalize(temp.path()).unwrap();
        let nested = workspace.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let overlays = [NullfsOverlay {
            source: workspace.clone(),
            jail_path: workspace.clone(),
            access: OverlayAccess::ReadWrite,
        }];
        assert!(
            validate_overlays(
                &overlays,
                &[
                    mount(1, "/", "zfs"),
                    mount(2, nested.to_str().unwrap(), "zfs")
                ]
            )
            .is_err()
        );
        assert!(
            validate_overlays(
                &overlays,
                &[
                    mount(1, "/", "zfs"),
                    MountRecord {
                        id: MountId([3, 0]),
                        target: workspace.clone(),
                        filesystem_type: "devfs".into(),
                        mounted_from: "fixture".into(),
                        flags: 0,
                    }
                ]
            )
            .is_err()
        );

        let overlays = [
            NullfsOverlay {
                source: workspace.clone(),
                jail_path: workspace,
                access: OverlayAccess::ReadOnly,
            },
            NullfsOverlay {
                source: nested.clone(),
                jail_path: nested,
                access: OverlayAccess::ReadWrite,
            },
        ];
        assert!(validate_overlays(&overlays, &[mount(1, "/", "zfs")]).is_err());
    }

    #[test]
    fn boundaries_are_parent_first_and_synthetic_descendants_never_reopen_masks() {
        let table = [
            mount(4, "/dev/fd", "fdescfs"),
            mount(3, "/home", "zfs"),
            mount(2, "/dev", "devfs"),
            mount(1, "/", "zfs"),
            mount(5, "/dev/shm", "tmpfs"),
            mount(6, "/proc", "procfs"),
        ];
        let recipe = classify(&table).unwrap();
        assert_eq!(
            recipe
                .iter()
                .map(|(mount, action)| (mount.target.as_path(), *action))
                .collect::<Vec<_>>(),
            vec![
                (Path::new("/"), Action::ReadOnly),
                (Path::new("/dev"), Action::Devices),
                (Path::new("/home"), Action::ReadOnly),
                (Path::new("/proc"), Action::Mask)
            ]
        );
    }

    #[test]
    fn ambiguous_and_unsupported_host_views_are_refused() {
        for table in [
            vec![mount(1, "/", "zfs"), mount(2, "/", "zfs")],
            vec![mount(1, "/", "devfs")],
            vec![mount(1, "/", "zfs"), mount(2, "/strange", "unknown")],
            vec![mount(1, "/", "zfs"), mount(2, "/bad/../path", "zfs")],
            vec![mount(1, "relative", "zfs")],
        ] {
            assert!(classify(&table).is_err());
        }
    }
}
