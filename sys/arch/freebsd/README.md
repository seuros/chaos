# GULAG

GULAG (Glorious Unified Labor And Governance) is the experimental FreeBSD
sandbox for [Alcatraz](../alcatraz/README.md). Tested on FreeBSD 16-CURRENT amd64.

- `mac_gulag` (ABI 1) restricts network access and process operations.
- The supervisor uses jails and `nullfs` to limit where commands can write.

Chaos runs without GULAG. If `mac_gulag` is missing, the `capsicum` label
means `procctl` hardening, not Capsicum capability mode. When a shell command
needs the sandbox, Chaos asks to run it with your full filesystem and network
access. Approval covers one command. An incompatible module or a failed
supervisor blocks the command instead.

## Run Chaos

The module alone can block network access. To restrict writes, use one of
these commands as your regular user:

```sh
chaos                              # Use the running service
chaos gulag launch                 # Start a private supervisor with sudo
```

From the project directory:

```sh
chaos gulag status                 # Check the module and project policy
chaos gulag status --driver-only   # Check just the module
chaos gulag status --check         # Silent on success, nonzero on failure
```

## Install the service

Test in a disposable VM first. Jails share the host kernel. Reboot to
change versions: `mac_gulag` refuses to unload.

The supervisor needs `nullfs`, `fdescfs` and devfs ruleset 1 with only a
`hide` rule. For each separate `/home`, `/tmp` or writable workspace mount,
create an empty, root-owned `.gulag-spacer` directory (mode `0700`) at the
mount root, outside the project.

Build the binaries and module from the same revision. From the repository
root, with `GULAG_KERNBUILDDIR` set to the running kernel's build directory:

```sh
make -C sys/arch/freebsd/kmod SYSDIR=/usr/src/sys KERNBUILDDIR="$GULAG_KERNBUILDDIR"
```

Package [gulag-install.sh](gulag-install.sh) and [gulag.rc](gulag.rc) with
the binaries. From the package directory on the build host:

```sh
sysctl -n kern.version >kernel.version
sha256 bin/chaos bin/chaos_journald bin/alcatraz gulag.rc \
    kmod/mac_gulag.ko kernel.version >SHA256SUMS
```

Stop the service and clients before upgrading. As root, from a verified,
root-owned copy of the bundle:

```sh
pw groupadd gulag                  # First install only
pw groupmod gulag -m YOUR_USER
sh gulag-install.sh check && sh gulag-install.sh install
```

On first install, load the module and start the service:

```sh
kldload /boot/modules/mac_gulag.ko
sysrc gulag_enable=YES
service gulag start
```

Log in again, then run `chaos gulag status --check` in your project.

To roll back, stop the service and run `sh gulag-install.sh rollback`.
This restores files only. If cleanup stalls, check the service log, `jls -an`
and `mount -p`. Don't force unmounts or delete `/.gulag-state`.

## Workspace writes

The service defaults to read-only. To allow writes, run as root:

```sh
sysrc gulag_experimental_workspace=YES
service gulag restart
```

GULAG allows one writable UFS or ZFS project and optional `/tmp`. Existing
subdirectories can stay read-only. The project can't contain nested mounts
or supervisor state. With `chaos gulag launch`, `/tmp` must be on the root
filesystem for writes. GULAG doesn't support read restrictions, managed
proxies or sandboxed PTYs.

## Tests

Run from the repository root as a regular user:

```sh
cargo test --locked -p alcatraz-freebsd   # No kernel module needed
just gulag-test                           # Disposable bhyve guest
just gulag-test workspace                 # Also test UFS and ZFS writes
```

The [bhyve tests](smoke-bhyve.sh) use a FreeBSD 16 GENERIC build with
modules and the matching Git revision in `/usr/src`. The host needs `vmm`
loaded, noninteractive `sudo` for bhyve, cached Cargo dependencies, Git,
`jq`, Bash and `dbus`. See `target/gulag-bhyve/console.*` for logs.
