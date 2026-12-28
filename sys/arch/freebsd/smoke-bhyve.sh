#!/bin/sh
# The host never mounts a disk, creates a jail, or loads a kernel module.
set -eu
umask 077
cd "$(dirname "$0")/../../.."
die() { echo "$*" >&2; exit 1; }
suite=${1-smoke}
if [ "$suite" = release ]; then
    GULAG_LOAD=late sh "$0" workspace
    GULAG_LOAD=boot sh "$0" workspace
    exit 0
fi
[ "$#" -le 1 ] || die "usage: just gulag-test [smoke|workspace|release]"
case "$suite" in
    smoke|workspace) ;;
    *) die "usage: just gulag-test [smoke|workspace|release]" ;;
esac
[ "$(uname -sm)" = "FreeBSD amd64" ] && [ "$(id -u)" != 0 ] ||
    die "Run just gulag-test as a regular user on FreeBSD amd64."
[ -c /dev/vmmctl ] || die "bhyve requires vmm. Load it on the host first."
for tool in bhyve bhyveload bhyvectl sudo jq cargo git bash; do
    command -v "$tool" >/dev/null || die "Missing required tool: $tool"
done

src=sys/arch/freebsd
mkdir -p target/gulag-bhyve
log=$(mktemp "$PWD/target/gulag-bhyve/console.XXXXXXXX")
dir=$(mktemp -d /var/tmp/gulag-smoke.XXXXXXXX)
vm=gulag-${dir##*.}
created=no
cleanup() {
    if [ "$created" = yes ] && [ -e "/dev/vmm/$vm" ]; then
        sudo -n /usr/sbin/bhyvectl --vm="$vm" --destroy ||
            die "Could not destroy $vm; retaining its disk in $dir."
    fi
    rm -rf "$dir"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
echo "VM $vm; serial log: $log"
# Keep the host responsive when the CLI and kernel test binaries relink.
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-2}
if [ "$suite" = workspace ]; then
    GULAG_RUST_SYSROOT=$(rustc --print sysroot)
    export GULAG_RUST_SYSROOT
fi
sh "$src/smoke-image.sh" --bhyve "$dir"
/usr/local/bin/bash "$src/bhyve-disk.sh" "$dir" "$suite"

export PATH=/bin:/sbin:/usr/bin:/usr/sbin:/usr/local/bin
set --
if [ "$suite" = workspace ]; then
    # Never give the guest a host device or a pre-existing disk.
    truncate -s 256m "$dir/scratch.img"
    set -- -s "5,virtio-blk,$dir/scratch.img"
fi
[ ! -e "/dev/vmm/$vm" ] || die "VM $vm already exists."
sudo -n /usr/sbin/bhyvectl --vm="$vm" --create ||
    die "Cannot create bhyve VM. Check vmm and sudo authorization."
created=yes
if ! sudo -n /bin/timeout -f -k 4 30 /usr/sbin/bhyveload -m 1536M \
    -d "$dir/guest.ufs" -e autoboot_delay=-1 -e gulag_smoke=disposable \
    "$vm" </dev/null >"$log" 2>&1; then
    tail -20 "$log" >&2
    die "bhyveload failed."
fi
status=0
sudo -n /bin/timeout -f -k 6 300 /usr/sbin/bhyve -c 2 -m 1536M -H -P -w -u -D \
    -s 0,hostbridge -s "2,virtio-blk,$dir/guest.ufs" -s "3,ahci-cd,$dir/smoke.iso,ro" \
    -s 4,virtio-rnd "$@" -s 31,lpc -l com1,stdio "$vm" </dev/null >>"$log" 2>&1 || status=$?

# Power-off returns 1, which is not sufficient evidence that the tests ran.
# Check the entire console including the shutdown *after* the guest verdict.
if [ "$status" != 1 ] || ! awk -v suite="$suite" -v mode="${GULAG_LOAD:-late}" '
    { sub(/\r$/, "") }
    tolower($0) ~ /lock order reversal|panic:|kdb: stack backtrace|fatal trap|witness.*warning/ {
        print; bad = 1
    }
    /^GULAG: native tests passed$/ { native++ }
    /^GULAG: driver stress passed$/ { stress++ }
    /^GULAG: installer passed$/ { installer++ }
    /^GULAG: (boot|late) load passed$/ { if ($2 == mode) loaded++; else bad = 1 }
    /^GULAG: workspace probe passed on UFS and ZFS$/ { workspace++ }
    /^GULAG: supervisor restart passed$/ { service++ }
    /^GULAG: recovered / { recovery[$3,$5]++ }
    /^GULAG: offline Rust test passed under / { builds[$7]++ }
    /^GULAG: concurrent consoles resumed under \/tmp$/ { ui_ufs++ }
    /^GULAG: concurrent consoles resumed under \/workspace\/tester$/ { ui_zfs++ }
    /^GULAG: concurrent consoles resumed under \/home\/tester$/ { ui_split++ }
    /^GULAG: workspace harness passed under \/home\/tester$/ { split_home++ }
    /^GULAG: workspace harness passed under \/tmp$/ { ufs++ }
    /^GULAG: workspace harness passed under \/workspace\/tester$/ { zfs++ }
    /^Read-only GULAG tool and console smoke passed; jail and mount lists unchanged\.$/ { smoke++ }
    /^GULAG: guest exit / { exits++; ok = ($0 == "GULAG: guest exit 0") }
    END {
        if (suite == "workspace") {
            if (installer != 1) bad = 1
            split("/tmp /workspace/tester /home/tester", paths, " ")
            for (i in paths) {
                p = paths[i]
                if (recovery["worker",p] != 1 || recovery["client",p] != 1 ||
                    recovery["stop",p] != 1 || recovery["crash",p] != 1 ||
                    recovery["busy",p] != 1 ||
                    builds[p] != 1) bad = 1
            }
        }
        exit (bad || stress != 1 || loaded != 1 || native != 1 || smoke != 1 || exits != 1 || !ok ||
                workspace + 0 != (suite == "workspace") ||
                 service + 0 != workspace + 0 ||
                  ui_ufs + 0 != workspace + 0 || ui_zfs + 0 != workspace + 0 ||
                  ui_split + 0 != workspace + 0 || split_home + 0 != workspace + 0 ||
                ufs + 0 != 2 * workspace || zfs + 0 != 2 * workspace) }
' "$log"; then
    tail -45 "$log" >&2
    die "GULAG guest failed (bhyve exit $status). See $log"
fi
grep -E '^FreeBSD 16|^SHA256 |^GULAG:|^GULAG kernel module ready|^oneshot:|^managed exec:|^test result:|^Read-only GULAG' "$log"
