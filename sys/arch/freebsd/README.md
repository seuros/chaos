# GULAG — the FreeBSD sandbox for Alcatraz

**GULAG** (Glorious Unified Labor And Governance) is the FreeBSD backend
for the cross-platform `alcatraz` helper and Cargo facade. It combines
`procctl` hardening, a userspace jail/nullfs supervisor (`src/gulag*.rs`)
and a kernel MAC policy.

The kernel module `mac_gulag.ko` is built from `kmod/mac_gulag.c`.
The userspace MAC interface (`src/gulag_mac.rs`) uses the `gulag` label
element and read-only `security.mac.gulag.{abi_version,enabled}` sysctls.

## Safety status

**Experimental, opt-in only.** Workspace-write passed on FreeBSD 16-CURRENT
amd64 `ea107f1dc21b` with the matching ABI 1 module. See the tested layouts
and host checks below. This is not a general production certification.
Earlier pathname-policy prototypes caused NULL-label and filesystem-locking panics.

The sole current contract is **ABI 1**. This unreleased interface was renumbered
from development revision 2; there is no compatibility or migration path.
Earlier live results below predate that renumbering. Rebuild the module and
helper together; a helper expecting ABI 1 rejects a still-loaded revision-2
module. Do not reload `mac_gulag` repeatedly to switch builds: follow the load-cycle
limit below and arrange a matching module after reboot.

The selected design combines **both** FreeBSD mechanisms:

- **mac_gulag ABI 1:** per-credential network/process restrictions. No vnode
  hooks, path rules, reverse-path resolution, or filesystem enforcement.
  It builds against stock kernel headers; no FreeBSD API patch is required.
- **GULAG supervisor:** userspace jail/nullfs management. Its planner, mount journal,
  descriptor-bound jail ownership/attachment, non-root child setup, minimal
  devices, read-only host view and command cancellation/cleanup are implemented.
  Native jail, private transport, helper and launcher tests passed without
  loading `mac_gulag`.
  The public jail path requires ABI 1; only tests omit MAC adoption.
  Ordinary sessions use the opt-in rc.d service. The explicit development
  launcher uses a private channel. Sandboxed PTY and managed proxy remain
  unsupported.
  A planner result alone is not enforcement.

Without a trusted supervisor connection the helper rejects restricted
filesystem requests, even if an ABI-1 module is available. Unsupported
requests fail without a local-exec fallback. An environment value alone
does not authorize a request.

For unrestricted filesystem access with network disabled, the helper requires
the ABI-1 module, adopts `gulag/restrict!v=1!net=deny`, and verifies readback.
Other versions and all `w=`/`r=` rules are rejected, not silently ignored.
If the module is absent, disabled, or incompatible, execution stops.
Unrestricted filesystem **and** network requests need only procctl hardening.
Hardening failures also stop execution. Managed/proxy-only networking and
restricted reads remain unsupported.

This is not Capsicum capability mode. Inherited stdio descriptors are
intentional capabilities; extra inherited descriptors are closed before exec.
The earlier cache-only API draft is retained for discussion, not required by
the chosen design, and has not been applied to `/usr/src`.

## Offline checks (no module loading)

From the workspace root:

```sh
cargo test --locked -p alcatraz-freebsd
make -C sys/arch/freebsd/kmod SYSDIR=/usr/src/sys KERNBUILDDIR="$GULAG_KERNBUILDDIR"
```

The default test suite includes the production NULL-safe label accessor,
ABI-1 parser, planner, component-by-component directory pinning and a structural
check that no filesystem hooks are registered. The retired pathname adapter and
its fake-API test are removed.
Kernel-dependent tests in `tests/live.rs` are ignored unless
explicitly requested. Building does not install, load, or enable the module at
boot. Match kernel source/build configuration to the target VM kernel.

**Reboot to upgrade:** the current module refuses unload. On earlier
development builds this kernel reported `security.mac.max_slots=4`.
The MAC framework deliberately never reuses allocated label slots, even after
successful policy unload. Four staged development-module loads exhausted the slots on the
test host; a fifth load returned `ENOMEM`. A machine reboot restores the slot
budget; restarting the harness does not. Run remaining live tests under one
module load, not one load per case. Do not patch out this framework safeguard.

GULAG's native tests are ignored by default. They create temporary jails
and mounts and require root plus an existing, exactly hide-only devfs ruleset 1.
Run a freshly built **library test binary** explicitly as root with
`native_ --ignored --nocapture --test-threads=1`; do not run Cargo as root.
These tests cover read-only mount boundaries, minimal devices, identity drop,
failed exec, background descendants, cancellation, busy cleanup and recovery.
They do **not** validate `mac_gulag` runtime behavior or a rebuilt full harness UI.
Transport tests also require the freshly built helper and
`gulag_harness_probe` example paths in `CHAOS_FREEBSD_TEST_HELPER` and
`CHAOS_FREEBSD_TEST_HARNESS_PROBE`, respectively.

The separate, explicitly ignored `tests/live.rs` gates cover real MAC label
adoption, malformed labels, socket restrictions and relabel refusal.
The initial production-launcher smoke exercised non-root bootstrap capture,
the real helper, read-only jail setup, MAC adoption, output/exit status and
cleanup. The expanded `live_gulag_readonly_with_production_launcher` test
additionally checks exact EROFS/EPERM denials, minimal devices and fork/exec;
it passed after reboot alongside the standalone driver gates and all 15 native
test entries under one module load. It requires root,
`CHAOS_FREEBSD_TEST_USER` (an existing non-root account), and both binary-path
variables above. This test does not qualify writable overlays.

The rebuilt main executable's `chaos sandbox` path is also live-tested through
the production launcher. Its explicit helper-only FD inheritance fixes a
previous EBADF bootstrap failure. The ignored
`live_main_sandbox_cli_with_production_launcher` regression checks confinement,
output, exit 37 and SIGTERM status, using `CHAOS_FREEBSD_TEST_MAIN` in addition
to `CHAOS_FREEBSD_TEST_HELPER` and `CHAOS_FREEBSD_TEST_USER`. Separate main-CLI
negative checks confirmed that a missing GULAG launcher and unsupported
workspace-write layouts prevented target execution. This test does not exercise the
interactive session's oneshot/unified-exec callers.

Those actual tool paths now have a separate live fixture:
[`freebsd_gulag`](../../kern/kern/tests/freebsd_gulag/main.rs).
It passed through the production launcher with the real driver: oneshot
confinement, separate output, exit/signal handling, readiness-driven cancellation
and recovery; managed `exec_command` dispatch, confinement, exit/signal handling
and PTY refusal. It uses a loopback mock provider and an owned in-process journal
under a temporary `CHAOS_HOME`, not the user's journal or a remote model.
Normal test invocation skips this explicitly privileged fixture. That fixture
does not cover UI rendering or writable workspace overlays.

The separate ignored
[interactive-console gate](../../../bin/chaos/tests/suite/pty_console/gulag.rs)
passed through the real production launcher: shell-group activation, jailed non-root
read-only tool execution, tool-result delivery, assistant rendering, resize
redraw and clean terminal restoration/exit. It uses a test-owned PTY, isolated
HOME/journal and loopback mock provider. No test jails/mounts remained and no
new kernel diagnostics appeared. This does not enable sandboxed-command PTYs,
writable overlays, or constitute broader/manual UI validation.

A subsequent writable-overlay experiment passed file operations but emitted a
kernel WITNESS lock-order reversal during teardown. It is not enabled or part
of the regular native test batch; see
[the quarantined review reproducer](src/gulag_mount/tests.rs).

## Automated bhyve tests

Run as a regular user on FreeBSD 16-CURRENT amd64:

```sh
just gulag-test
just gulag-test workspace   # also run UFS/ZFS supervisor and harness checks
```

The host needs `vmm` already loaded, authorization for noninteractive `sudo`
to run bhyve, cached Cargo dependencies, `jq`, Git, Bash and `dbus`. Allow
1.5 GiB guest RAM and several GiB free under `/var/tmp`. Use a trusted local
GENERIC kernel build with WITNESS, INVARIANTS, generated headers and modules
(`nullfs`, `fdescfs`, `virtio_random`, plus `zfs` for `workspace`). Set
`GULAG_KERNBUILDDIR` if it isn't in `/usr/obj/usr/src/amd64.amd64/sys/GENERIC`.
The build's Git revision in `vers.c` must be available in `/usr/src`. The
builder exports that revision, not the working tree, and uses compatible
installed FreeBSD userland. No downloaded VM image or previous run is needed.

The runner builds a new UFS disk and read-only test CD as the calling user.
Only VM management uses `sudo`. No NIC, shared directory, host account database,
SSH agent or provider login is needed. The guest builds `mac_gulag`, checks
that it is unloaded, runs the ignored `native_` tests serially, loads the
module once, then runs the real command and console tests. A missing
test marker, leftover jail/mount/state, kernel lock-order warning, panic or
timeout fails the run. The runner removes its VM and disks on exit and keeps
the serial log under `target/gulag-bhyve/console.*`.

The optional [workspace probe](src/gulag_mount/tests/workspace.rs) exercises
a non-root jailed command with MAC enforcement on disposable UFS and ZFS
workspaces. It uses a read-only nullfs mount of an independent empty directory
on the workspace filesystem before mounting the live workspace or protected child.
This avoids both a direct same-source mount and the quarantined tmpfs stack.
The ZFS pool uses a separate throwaway disk without optional pool features.
The probe checks live updates, protected `.git`, `.agents` and `.chaos` directories,
outside write refusal, busy unmount, cleanup and journal recovery. A separate
test runs the kernel one-shot execution path through `chaos --gulag-launch`
on each filesystem and checks a subsequent read-only command in the same repo.

The workspace suite also installs the rc.d script and standalone supervisor
inside the guest. Two ordinary users run the console concurrently and restore
their previous replies with `resume --last`. A process without group membership
must be refused. On each filesystem the suite interrupts an active command,
its client and the service, including two hard service crashes. It checks for
surviving descendants, duplicate starts and leaked resources. A fresh request
then edits, compiles and runs a Rust test under the restricted network policy.
The disk builder copies `rustc`, its driver and the FreeBSD target libraries
from the selected toolchain, not Cargo home, registry data or credentials.

The third workspace case mounts separate ZFS datasets at `/home` and `/tmp`
(`nosuid`, mode 1777), with a project below `/home/tester`. It repeats the
console, recovery and build checks. The guest root is still UFS; this is
not a test of a ZFS boot environment. Never install the guest module on
a host with a different kernel build.

Passing this suite does not authorize host installation. The final check is
an opted-in non-root session on a matching host: run `chaos gulag status
--check` in a disposable project configured for workspace-write, launch
`chaos` normally, edit/build/test, cancel a long-running command, quit and
run `chaos resume --last`. Verify the restored conversation, a new confined
command and unchanged jail/mount inventories before enabling general use.

On `ea107f1dc21b` the non-root host checks passed on ZFS root with separate
ZFS `/home` and `nosuid` `/tmp`. The ordinary console fixture used isolated
state and a loopback provider. The tool fixtures verified edits, protected
paths, offline Rust compilation and test execution, cancellation and managed
execution. Jail and mount inventories and the kernel log were unchanged.
To include compilation in the non-root `freebsd_gulag --run-live ABS_HELPER
WORKSPACE_PARENT` fixture, set `CHAOS_FREEBSD_TEST_RUSTC` to the absolute
compiler path (`rustup which rustc`), not the rustup shim.

## Manual credential-free VM smoke test

A jail shares the host kernel. Use a disposable **FreeBSD 16-CURRENT amd64
VM** for the module, and let GULAG create its own jails inside it. Snapshot
the clean guest once, before loading the module. It needs compatible userland,
matching kernel sources/configuration, `cc`, `libdbus-1.so.3` (package `dbus`),
**Bash** (package `bash`), loopback, hide-only devfs ruleset 1 and a fresh
non-root account (`tester`). Install Bash and its runtime libraries before
snapshotting the guest. The one-shot checks use `/bin/sh`, but managed commands
and the console require Bash on the guest's `PATH` (normally `/usr/local/bin`).
Include **`fdescfs` and `nullfs`** in the guest kernel or provide matching
modules. Without `fdescfs`, the ABI check can pass but the first supervised
command fails with `nmount(fdescfs)` and `ENODEV` when setting up its private
descriptor mount. Check for `fdescfs` support in the running guest kernel or
a matching `fdescfs.ko` in the guest.
No external NIC, shared home, SSH agent, provider key or account login is
needed. The provider replies are scripted; the launcher, shell tools, journal
and console are real.

On the build host, from the workspace root, as a regular user with `jq` and
cached Cargo dependencies:

```sh
sh sys/arch/freebsd/smoke-image.sh
```

Attach `target/gulag-smoke.iso` as a **read-only data CD**, not a boot disk.
The image contains only selected executables, the guest runner and module
sources. In the fresh guest as root (adjust the CD device if needed):

```sh
mount -t cd9660 -o ro /dev/cd0 /mnt
cd /mnt && sha256sum -c SHA256SUMS && mkdir -p /opt && tar -xf gulag.tar.zst -C /opt
cd /opt/gulag
make -C kmod SYSDIR=/usr/src/sys KERNBUILDDIR="$GULAG_KERNBUILDDIR"
```

Verify the guest kernel/source match and that `mac_gulag` is not loaded.
Only in this disposable guest, explicitly load the freshly built module once:

```sh
kldload /opt/gulag/kmod/mac_gulag.ko
sh /opt/gulag/smoke-guest.sh --live tester
```

Check guest kernel diagnostics, then revert the snapshot between builds.
Neither script activates a kernel module or changes boot settings. This is a
read-only smoke test, not production qualification.

## Launching GULAG

`chaos gulag status` checks `mac_gulag` ABI 1, `enabled=1` and the configured
policy in the current directory. For confined filesystems it contacts the
launcher or service and checks the proposed mount layout without starting
a command. `--check` is silent on success and exits nonzero on refusal.
Use `--driver-only` to check the module independently of a running service.
If both sysctls are missing, check `kldstat -m mac_gulag` on the same system
that runs Chaos. A module loaded in bhyve is visible only in that guest.
Restarting Chaos or changing its sandbox permissions does not load the module.
Permission errors and partial sysctl reads are not evidence of an unloaded module.

### Opt-in service (experimental)

For matched installations, use a verified root-owned bundle with `bin/chaos`,
`bin/chaos_journald`, `bin/alcatraz`, `gulag.rc`, `gulag-install.sh` and
`kmod/mac_gulag.ko` from the same build. On the matching build host, record:

```sh
sysctl -n kern.version >kernel.version
sha256 bin/chaos bin/chaos_journald bin/alcatraz gulag.rc kmod/mac_gulag.ko kernel.version >SHA256SUMS
```

Authenticate the bundle separately. Stop the service and clients before
running `sh gulag-install.sh check` and then `sh gulag-install.sh install`.
Installation does not start the service. For an interrupted install or
rollback, run `sh gulag-install.sh rollback` before restarting. Never
hot-swap a loaded module; restore boot settings separately.

`chaos gulag status --check` verifies the running module against the backend
source fingerprint and target kernel, not just ABI 1. The rc.d monitor
restarts a failed worker at most three times, two seconds apart. Stop the
monitor with the service command, not by signaling its child. A busy
handshake fails after three seconds without submitting a command. While
a dying jail holds a mount busy, the worker retries journal cleanup only,
with just under two minutes of total delay per recovery pass. It accepts
no new work during recovery. Other errors stop the pass immediately. If
recovery is blocked, inspect the service log and jail/mount inventories;
do not delete the state directory.

Use a disposable machine first. Build the standalone `alcatraz` and `chaos`
from the same trusted revision. As administrator, install **reviewed artifacts
from root-controlled storage**, not a symlink to a developer's debug build:

```sh
pw groupadd gulag
pw groupmod gulag -m YOUR_USER
install -o root -g wheel -m 0555 alcatraz /usr/local/libexec/gulag
install -o root -g wheel -m 0555 gulag.rc /usr/local/etc/rc.d/gulag
sysrc gulag_enable=YES
service gulag start
```

Load the matching `mac_gulag` build and configure the devfs ruleset before
use. Log in again for group membership, then run `chaos gulag status --check`
as the ordinary account in the project. Normal startup and resume do not
invoke sudo. The service serializes requests and defaults to read-only.
Only for qualification, set `sysrc gulag_experimental_workspace=YES` and
restart the service. State lives on the root filesystem in `/.gulag-state`.
For each separate writable UFS/ZFS filesystem, provision an empty root-owned
mode 0700 `.gulag-spacer` at its mount root, outside the project.

For a single boot, omit both `sysrc` settings and the normal start above.
After provisioning the group, module, devfs rules and spacers, run as root:

```sh
env gulag_experimental_workspace=YES /usr/local/etc/rc.d/gulag onestart
service gulag onestatus
```

Use `service gulag onestop` to stop this instance. Group membership and
installed files persist; the one-time workspace flag does not.

For upgrades, stop the service, replace both binaries together and boot the
matching kernel and module before restarting. To roll back, `service gulag stop`,
`sysrc gulag_enable=NO` and `sysrc gulag_experimental_workspace=NO`; restore
the previous matched artifacts. Do not delete state or force unmounts if
recovery reports uncertain ownership. Inspect `jls -an` and `mount -p` first.

### Explicit development launcher

```sh
chaos gulag status --driver-only && chaos gulag launch
```

`launch` must be run as the normal account that should own the Chaos session.
It uses `sudo` to re-execute `chaos` in its built-in `alcatraz` launcher mode,
then drops back to that account before starting the harness. The standalone
helper supports the same launch:

```sh
sudo /absolute/path/to/alcatraz --gulag-launch --user YOUR_USER -- /absolute/path/to/chaos
```

This is an explicit launch path, not automatic deployment: it does not build or
load the kernel module, install a service, or alter host policy. If using a
standalone `alcatraz`, build it together with `chaos` so they agree on the
launcher flag and private `CHAOS_GULAG_CONTROL_FD` bootstrap variable. Do not
set it manually.

The launcher refuses UID 0 targets and missing/incompatible `mac_gulag`. It resolves
the user/groups through NSS, drops the harness identity, and keeps a private
socketpair and owning process descriptor. No public socket or service is
installed. Root's environment is not forwarded; normal user HOME-based config
and dotenv startup still apply.

Only sandbox helpers deliberately inherit the channel. Commands receive their
stdio capabilities, not the control channel. Requests are bounded, carry no UID,
use separate reply/cancellation channels, and run serially in this initial
implementation. Exit status/signals are preserved after cleanup. PTY, proxy-only
and restricted-read requests fail closed. The supervisor accepts one UFS or ZFS
writable directory with existing read-only directory carveouts and optional
`/tmp`. Other extra writable roots, nested host mounts,
and workspaces containing supervisor state are rejected before mount setup.
For writable views, keep supervisor state (`/tmp` for the launcher) on the
host root filesystem. If the workspace is on a separate mount, its administrator
must provide an empty root-owned `.gulag-spacer` directory (mode 0700) at that
mount's root, outside the workspace. The supervisor never creates that directory
on the user's dataset. These constraints avoid mixed UFS/ZFS lock ordering
during nullfs teardown.
