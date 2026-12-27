//! Exercise the supervisor's actual overlay layout in a disposable guest.
use crate::gulag_jail::OwnedJail;
use crate::gulag_mount::{ScopedMounts, table::stat_file};
use crate::gulag_plan::{self, FilesystemPlan};
use crate::gulag_process::{self, CommandIdentity};
use crate::gulag_view;
use chaos_ipc::protocol::{SandboxPolicy, SocketPolicy, VfsPolicy};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::chown;
use std::path::Path;
use std::process::{Command, Stdio};

#[test]
#[ignore = "only via just gulag-test workspace; requires a disposable bhyve guest"]
fn disposable_workspace_jail() -> io::Result<()> {
    for (program, args, expected) in [
        ("/sbin/sysctl", &["-n", "kern.vm_guest"][..], "bhyve"),
        ("/sbin/sysctl", &["-n", "security.jail.jailed"], "0"),
        ("/bin/kenv", &["gulag_smoke"], "disposable"),
    ] {
        let output = Command::new(program).args(args).output()?;
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
    assert!(Path::new("/etc/gulag-workspace").is_file());
    let expected = match std::env::temp_dir().to_str() {
        Some("/tmp") => "ufs",
        Some("/workspace") => "zfs",
        _ => panic!("not a guest workspace fixture"),
    };
    for recover in [false, true] {
        exercise_view(expected, recover)?;
    }
    Ok(())
}

fn exercise_view(expected: &str, recover: bool) -> io::Result<()> {
    let fixture = tempfile::tempdir()?;
    let workspace = fixture.path().join("repo");
    fs::create_dir(&workspace)?;
    let user = Some(1501);
    chown(fixture.path(), user, user)?;
    chown(&workspace, user, user)?;
    for name in [".git", ".agents", ".chaos"] {
        let dir = workspace.join(name);
        fs::create_dir(&dir)?;
        chown(&dir, user, user)?;
        fs::write(dir.join("data"), "original")?;
        chown(dir.join("data"), user, user)?;
    }
    let vfs = VfsPolicy::from_sandbox_policy(
        &SandboxPolicy::WorkspaceWrite {
            writable_roots: Vec::new(),
            read_only_access: Default::default(),
            network_access: false,
            exclude_tmpdir_env_var: true,
            exclude_slash_tmp: true,
        },
        &workspace,
    );
    let network = SocketPolicy::Restricted;
    let plan = gulag_plan::compile(&vfs, network, &workspace).map_err(io::Error::other)?;
    let FilesystemPlan::ReadOnlyHostView { overlays } = &plan.filesystem else {
        panic!("expected a restricted plan");
    };
    assert_eq!(overlays.len(), 4);
    let source = stat_file(&File::open(&workspace)?)?;
    assert_eq!(source.filesystem_type, expected);
    eprintln!("workspace: {expected}, recover={recover}");
    let (mut mounts, root) = gulag_view::provision(&plan.filesystem, Path::new("/tmp"))?;
    let state = mounts.state_path().to_owned();
    let view = mounts
        .view_path()
        .join(workspace.strip_prefix("/").unwrap());
    for name in [".git", ".agents", ".chaos"] {
        fs::write(workspace.join(name).join("data"), "host-update")?;
        let data = view.join(name).join("data");
        assert_eq!(fs::read_to_string(&data)?, "host-update");
        assert_eq!(
            fs::write(&data, "denied").unwrap_err().raw_os_error(),
            Some(libc::EROFS)
        );
    }
    let name = state.file_name().unwrap().to_str().unwrap();
    let jail = OwnedJail::create(root, name, network)?;
    let identity = CommandIdentity::new(1501, 1501, vec![1501])?;
    let mut command = Command::new("/bin/sh");
    command
        .env_clear()
        .args([
            "-ec",
            r#"
            test "$(/usr/bin/id -u)" = 1501
            test "$(/sbin/sysctl -n security.jail.jailed)" = 1
            for d in .git .agents .chaos; do
                test "$(/bin/cat "$d/data")" = host-update
                if (echo denied > "$d/data"); then exit 10; fi
                if (echo denied > "$d/new"); then exit 11; fi
                if /bin/mv "$d" moved; then exit 12; fi
            done
            if (echo denied > ../outside); then exit 13; fi
            echo content > file
            /bin/mv file renamed
            /bin/mkdir sub
            /bin/rmdir sub
        "#,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output =
        gulag_process::spawn(&jail, command, &identity, &workspace, network)?.wait_with_output()?;
    drop(jail.begin_remove());
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(workspace.join("renamed"))?, "content\n");
    assert!(!fixture.path().join("outside").exists());
    let pin = File::open(view.join(".git/data"))?;
    assert_eq!(
        mounts.cleanup().unwrap_err().raw_os_error(),
        Some(libc::EBUSY)
    );
    drop(pin);
    if recover {
        ScopedMounts::recover(&mounts.leave_for_recovery())?;
    } else {
        mounts.cleanup()?;
    }
    assert!(!state.exists());
    Ok(())
}
