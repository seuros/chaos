#!/bin/sh
# Only run in a disposable VM after explicit module activation by the operator.
set -eu
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
die() { echo "$*" >&2; exit 1; }
[ "$#" = 2 ] && [ "$1" = --live ] || die "usage: $0 --live NON_ROOT_USER"
case "$(sysctl -n kern.vm_guest)" in
    ''|none) die "Refusing live tests outside a VM." ;;
esac
[ "$(sysctl -n security.jail.jailed)" = 0 ] || die "Run on the guest, not in a jail."
[ "$(id -u)" = 0 ] || die "Run as root inside the disposable VM."
uid=$(id -u -- "$2")
[ "$uid" != 0 ] || die "Select a non-root test account."

cd "$(dirname "$0")/bin"
bin=$(pwd -P)
state=$(mktemp -d /tmp/gulag-smoke.XXXXXXXX)
trap 'rm -rf "$state"' EXIT
clean() { env -i PATH="$PATH" HOME="$state" LANG=C.UTF-8 "$@"; }
snapshot() {
    jls -an jid path
    mount -p
}

clean ./chaos gulag status --check --driver-only
clean PATH=/usr/bin:/bin:/usr/local/bin bash --version >/dev/null ||
    die "Managed commands require a working Bash in the guest (pkg install bash)."
ui=suite::pty_console::tests::freebsd_gulag_ui_readonly_exec_resize_and_shutdown
# libtest exits successfully even if an outdated filter selects zero tests.
clean ./ui-tests --ignored --exact "$ui" --list | grep -Fxq "$ui: test" ||
    die "Missing GULAG console fixture."
snapshot >"$state/before"
# Exercise the single-binary entry point used by `chaos gulag launch`.
# The console fixture below still exercises the standalone launcher.
clean ./chaos --gulag-launch --user "$2" -- \
    "$bin/freebsd_gulag" --run-live "$bin/alcatraz"
clean CHAOS_FREEBSD_TEST_USER="$2" CHAOS_FREEBSD_TEST_HELPER="$bin/alcatraz" \
    CHAOS_FREEBSD_TEST_JOURNAL="$bin/chaos_journald" \
    ./ui-tests --ignored --exact "$ui" --nocapture
if [ -f /etc/gulag-workspace ]; then
    ui=suite::pty_console::tests::freebsd_gulag_ui_workspace_exec_resize_and_shutdown
    clean ./ui-tests --ignored --exact "$ui" --list | grep -Fxq "$ui: test"
    clean CHAOS_FREEBSD_TEST_USER="$2" CHAOS_FREEBSD_TEST_HELPER="$bin/alcatraz" \
        CHAOS_FREEBSD_TEST_JOURNAL="$bin/chaos_journald" \
        ./ui-tests --ignored --exact "$ui" --nocapture
fi
snapshot >"$state/after"
diff -u "$state/before" "$state/after"
echo "Read-only GULAG tool and console smoke passed; jail and mount lists unchanged."
