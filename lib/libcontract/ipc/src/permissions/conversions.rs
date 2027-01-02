use super::SocketPolicy;
use super::VfsAccessMode;
use super::VfsEntry;
use super::VfsPath;
use super::VfsPolicy;
use super::VfsSpecialPath;
use crate::protocol::ReadOnlyAccess;
use crate::protocol::SandboxPolicy;
use chaos_realpath::AbsolutePathBuf;

impl From<&SandboxPolicy> for SocketPolicy {
    fn from(value: &SandboxPolicy) -> Self {
        if value.has_full_network_access() {
            SocketPolicy::Enabled
        } else {
            SocketPolicy::Restricted
        }
    }
}

impl From<&SandboxPolicy> for VfsPolicy {
    fn from(value: &SandboxPolicy) -> Self {
        match value {
            SandboxPolicy::RootAccess => VfsPolicy::unrestricted(),
            SandboxPolicy::ExternalSandbox { .. } => VfsPolicy::external_sandbox(),
            SandboxPolicy::ReadOnly { access, .. } => {
                let mut entries = read_only_entries(access);
                if matches!(access, ReadOnlyAccess::Restricted { .. }) {
                    entries.insert(
                        0,
                        special(VfsSpecialPath::CurrentWorkingDirectory, VfsAccessMode::Read),
                    );
                }
                VfsPolicy::restricted(entries)
            }
            SandboxPolicy::WorkspaceWrite {
                writable_roots,
                read_only_access,
                exclude_tmpdir_env_var,
                exclude_slash_tmp,
                ..
            } => {
                let mut entries = read_only_entries(read_only_access);

                entries.push(special(
                    VfsSpecialPath::CurrentWorkingDirectory,
                    VfsAccessMode::Write,
                ));
                if !exclude_slash_tmp {
                    entries.push(special(VfsSpecialPath::SlashTmp, VfsAccessMode::Write));
                }
                if !exclude_tmpdir_env_var {
                    entries.push(special(VfsSpecialPath::Tmpdir, VfsAccessMode::Write));
                }
                entries.extend(
                    writable_roots
                        .iter()
                        .cloned()
                        .map(|path| path_entry(path, VfsAccessMode::Write)),
                );
                VfsPolicy::restricted(entries)
            }
        }
    }
}

pub(crate) fn special(value: VfsSpecialPath, access: VfsAccessMode) -> VfsEntry {
    VfsEntry {
        path: VfsPath::Special { value },
        access,
    }
}

pub(crate) fn path_entry(path: AbsolutePathBuf, access: VfsAccessMode) -> VfsEntry {
    VfsEntry {
        path: VfsPath::Path { path },
        access,
    }
}

fn read_only_entries(access: &ReadOnlyAccess) -> Vec<VfsEntry> {
    let mut entries = Vec::new();
    match access {
        ReadOnlyAccess::FullAccess => {
            entries.push(special(VfsSpecialPath::Root, VfsAccessMode::Read))
        }
        ReadOnlyAccess::Restricted {
            include_platform_defaults,
            readable_roots,
        } => {
            if *include_platform_defaults {
                entries.push(special(VfsSpecialPath::Minimal, VfsAccessMode::Read));
            }
            entries.extend(
                readable_roots
                    .iter()
                    .cloned()
                    .map(|path| path_entry(path, VfsAccessMode::Read)),
            );
        }
    }
    entries
}
