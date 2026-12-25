use super::*;
use chaos_ipc::models::MacOsAutomationPermission;
use chaos_ipc::models::MacOsPreferencesPermission;
use chaos_ipc::models::MacOsSeatbeltProfileExtensions;
use chaos_ipc::permissions::VfsSpecialPath;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

fn absolute(path: &str) -> AbsolutePathBuf {
    path.try_into().expect("absolute path")
}

fn path_entry(path: &str, access: VfsAccessMode) -> VfsEntry {
    VfsEntry {
        path: VfsPath::Path {
            path: absolute(path),
        },
        access,
    }
}

#[test]
fn platform_sandbox_requirement_accounts_for_vfs_sockets_and_managed_network() {
    let root_write = VfsPolicy::restricted(vec![VfsEntry {
        path: VfsPath::Special {
            value: VfsSpecialPath::Root,
        },
        access: VfsAccessMode::Write,
    }]);
    let mut carveout = root_write.clone();
    carveout
        .entries
        .push(path_entry("/blocked", VfsAccessMode::None));

    let unrestricted = VfsPolicy::unrestricted();
    let external = VfsPolicy::external_sandbox();
    for (policy, sockets, managed, required) in [
        (&unrestricted, SocketPolicy::Enabled, false, false),
        (&unrestricted, SocketPolicy::Enabled, true, true),
        (&unrestricted, SocketPolicy::Restricted, false, true),
        (&external, SocketPolicy::Restricted, false, false),
        (&external, SocketPolicy::Restricted, true, true),
        (&VfsPolicy::default(), SocketPolicy::Enabled, false, true),
        (&root_write, SocketPolicy::Enabled, false, false),
        (&root_write, SocketPolicy::Restricted, false, true),
        (&carveout, SocketPolicy::Enabled, false, true),
    ] {
        assert_eq!(
            should_require_platform_sandbox(policy, sockets, managed),
            required,
            "policy: {policy:?}, sockets: {sockets:?}, managed: {managed}"
        );
    }
}

#[test]
fn effective_policies_allow_network_without_widening_read_only_access() {
    let mut base = VfsPolicy::default();
    base.entries
        .push(path_entry("/denied", VfsAccessMode::None));
    let extra = PermissionProfile {
        network: Some(NetworkPermissions {
            enabled: Some(true),
        }),
        ..Default::default()
    };

    assert_eq!(effective_vfs_policy(&base, None), base);
    assert_eq!(effective_vfs_policy(&base, Some(&extra)), base);
    assert_eq!(
        effective_socket_policy(SocketPolicy::Restricted, Some(&extra)),
        SocketPolicy::Enabled
    );
}

#[test]
fn additional_permissions_cannot_revoke_socket_access() {
    let extra = PermissionProfile {
        network: Some(NetworkPermissions {
            enabled: Some(false),
        }),
        ..Default::default()
    };
    for sockets in [SocketPolicy::Restricted, SocketPolicy::Enabled] {
        assert_eq!(effective_socket_policy(sockets, Some(&extra)), sockets);
    }
}

#[test]
fn normalize_additional_permissions_deduplicates_paths_and_preserves_network() {
    let temp_dir = TempDir::new().expect("create temp dir");
    let original = AbsolutePathBuf::from_absolute_path(temp_dir.path()).expect("absolute temp dir");
    let path = AbsolutePathBuf::from_absolute_path(
        canonicalize(temp_dir.path()).expect("canonicalize temp dir"),
    )
    .expect("absolute temp dir");
    let network = NetworkPermissions {
        enabled: Some(true),
    };
    let permissions = normalize_additional_permissions(PermissionProfile {
        network: Some(network.clone()),
        file_system: Some(FileSystemPermissions {
            read: Some(vec![original.clone(), path.clone()]),
            write: Some(vec![original]),
        }),
        ..Default::default()
    });

    assert_eq!(permissions.network, Some(network));
    assert_eq!(
        permissions.file_system,
        Some(FileSystemPermissions {
            read: Some(vec![path.clone()]),
            write: Some(vec![path]),
        })
    );
}

#[test]
fn normalize_additional_permissions_drops_empty_nested_profiles() {
    let permissions = normalize_additional_permissions(PermissionProfile {
        network: Some(NetworkPermissions::default()),
        file_system: Some(FileSystemPermissions::default()),
        macos: None,
    });

    assert_eq!(permissions, PermissionProfile::default());
}

#[test]
fn normalization_and_intersection_distinguish_missing_and_explicit_macos_profiles() {
    let requested = PermissionProfile {
        network: Some(NetworkPermissions {
            enabled: Some(true),
        }),
        macos: Some(MacOsSeatbeltProfileExtensions {
            macos_preferences: MacOsPreferencesPermission::ReadWrite,
            macos_automation: MacOsAutomationPermission::All,
            ..Default::default()
        }),
        ..Default::default()
    };
    let disabled = MacOsSeatbeltProfileExtensions {
        macos_preferences: MacOsPreferencesPermission::None,
        ..Default::default()
    };
    assert_eq!(
        normalize_additional_permissions(requested.clone()),
        requested
    );
    for macos in [
        None,
        Some(MacOsSeatbeltProfileExtensions::default()),
        Some(disabled),
    ] {
        let granted = PermissionProfile {
            macos,
            ..Default::default()
        };
        assert_eq!(normalize_additional_permissions(granted.clone()), granted);
        assert_eq!(
            intersect_permission_profiles(requested.clone(), granted.clone()),
            granted
        );
    }
}

#[test]
fn merge_permission_profiles_combines_macos_automation_without_enabling_preferences() {
    let profile = |bundle: &str| PermissionProfile {
        macos: Some(MacOsSeatbeltProfileExtensions {
            macos_preferences: MacOsPreferencesPermission::None,
            macos_automation: MacOsAutomationPermission::BundleIds(vec![bundle.to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let merged = merge_permission_profiles(
        Some(&profile("com.apple.Calendar")),
        Some(&profile("com.apple.Notes")),
    )
    .expect("merged profile");

    assert_eq!(
        merged.macos,
        Some(MacOsSeatbeltProfileExtensions {
            macos_preferences: MacOsPreferencesPermission::None,
            macos_automation: MacOsAutomationPermission::BundleIds(vec![
                "com.apple.Calendar".to_string(),
                "com.apple.Notes".to_string(),
            ]),
            ..Default::default()
        })
    );
}

fn transform_request(
    file_system_policy: &VfsPolicy,
    additional_permissions: Option<PermissionProfile>,
) -> SandboxTransformRequest<'_> {
    SandboxTransformRequest {
        spec: CommandSpec {
            program: "true".to_string(),
            args: Vec::new(),
            cwd: PathBuf::from("/"),
            env: HashMap::new(),
            expiration: ExecExpiration::DefaultTimeout,
            sandbox_permissions: if additional_permissions.is_some() {
                SandboxPermissions::WithAdditionalPermissions
            } else {
                SandboxPermissions::UseDefault
            },
            additional_permissions,
            justification: None,
        },
        file_system_policy,
        network_policy: SocketPolicy::Restricted,
        sandbox: SandboxType::None,
        enforce_managed_network: false,
        network: None,
        sandbox_policy_cwd: Path::new("/"),
        #[cfg(target_os = "macos")]
        macos_seatbelt_profile_extensions: None,
        alcatraz_exe: Path::new("/alcatraz"),
    }
}

#[cfg(target_os = "macos")]
#[test]
fn transform_merges_explicit_seatbelt_profiles_before_defaulting_preferences() {
    let vfs = VfsPolicy::default();
    let disabled = MacOsSeatbeltProfileExtensions {
        macos_preferences: MacOsPreferencesPermission::None,
        ..Default::default()
    };
    let writable = MacOsSeatbeltProfileExtensions {
        macos_preferences: MacOsPreferencesPermission::ReadWrite,
        ..Default::default()
    };
    for (base, extra, read, write) in [
        (None, None, true, false),
        (Some(&disabled), None, false, false),
        (None, Some(&disabled), false, false),
        (Some(&writable), Some(&disabled), true, true),
        (Some(&disabled), Some(&writable), true, true),
    ] {
        let additional = extra.map(|profile| PermissionProfile {
            macos: Some(profile.clone()),
            ..Default::default()
        });
        let mut request = transform_request(&vfs, additional);
        request.sandbox = SandboxType::MacosSeatbelt;
        request.macos_seatbelt_profile_extensions = base;
        let exec = SandboxManager::new().transform(request).expect("seatbelt");
        let policy = &exec
            .command
            .windows(2)
            .find(|args| args[0] == "-p")
            .expect("seatbelt policy")[1];
        assert_eq!(policy.contains("(allow user-preference-read)"), read);
        assert_eq!(policy.contains("(allow user-preference-write)"), write);
    }
}

#[test]
fn transform_keeps_unrestricted_and_external_vfs_independent_of_socket_grants() {
    let manager = SandboxManager::new();
    for policy in [VfsPolicy::unrestricted(), VfsPolicy::external_sandbox()] {
        let restricted = manager
            .transform(transform_request(&policy, None))
            .expect("transform without grants");
        assert_eq!(restricted.vfs_policy, policy);
        assert_eq!(restricted.socket_policy, SocketPolicy::Restricted);
        assert_eq!(restricted.env[CHAOS_SANDBOX_NETWORK_DISABLED_ENV_VAR], "1");

        let extra = PermissionProfile {
            network: Some(NetworkPermissions {
                enabled: Some(true),
            }),
            file_system: Some(FileSystemPermissions {
                read: None,
                write: Some(vec![absolute("/allowed")]),
            }),
            macos: None,
        };
        let enabled = manager
            .transform(transform_request(&policy, Some(extra)))
            .expect("transform with grants");
        assert_eq!(enabled.vfs_policy, policy);
        assert_eq!(enabled.socket_policy, SocketPolicy::Enabled);
        assert!(
            !enabled
                .env
                .contains_key(CHAOS_SANDBOX_NETWORK_DISABLED_ENV_VAR)
        );
    }
}

#[test]
fn transform_adds_unique_read_and_write_roots_without_losing_denials() {
    let denied = path_entry("/denied", VfsAccessMode::None);
    let existing = path_entry("/existing", VfsAccessMode::Read);
    let base = VfsPolicy::restricted(vec![denied.clone(), existing.clone()]);
    let extra = PermissionProfile {
        file_system: Some(FileSystemPermissions {
            read: Some(vec![absolute("/existing"), absolute("/input")]),
            write: Some(vec![absolute("/output"), absolute("/output")]),
        }),
        ..Default::default()
    };
    let exec = SandboxManager::new()
        .transform(transform_request(&base, Some(extra)))
        .expect("transform with file grants");

    assert_eq!(
        exec.vfs_policy,
        VfsPolicy::restricted(vec![
            denied,
            existing,
            path_entry("/input", VfsAccessMode::Read),
            path_entry("/output", VfsAccessMode::Write),
        ])
    );
    assert_eq!(exec.socket_policy, SocketPolicy::Restricted);
}
