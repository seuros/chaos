#!/bin/sh
# Build a data CD for a disposable guest. No checkout, home or host .ko on it.
set -eu
cd "$(dirname "$0")/../../.."
[ "$(uname -sm)" = "FreeBSD amd64" ] && [ "$(id -u)" != 0 ] || {
    echo "Build as a regular user on FreeBSD amd64." >&2
    exit 1
}
command -v jq >/dev/null || { echo "Install jq to read Cargo artifacts." >&2; exit 1; }
output=target/gulag-smoke.iso
if [ "$#" != 0 ]; then
    [ "$#" = 2 ] && [ "$1" = --bhyve ] && [ -d "$2" ] || {
        echo "usage: $0 [--bhyve RUN_DIRECTORY]" >&2
        exit 1
    }
    output=$2/smoke.iso
fi

mkdir -p target
tmp=$(mktemp -d "$PWD/target/.gulag.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
pkg=$tmp/gulag
install -d -m 0755 "$pkg" "$pkg/bin" "$pkg/kmod" "$tmp/disc"

export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
cargo test --locked --offline --no-run --message-format=json-render-diagnostics \
    -p chaos-cli -p chaos-kern -p alcatraz --test freebsd_gulag --test all >"$tmp/build.jsonl"
cargo build --locked --offline --message-format=json-render-diagnostics \
    -p chaos_journald --bin chaos_journald >>"$tmp/build.jsonl"

# Select this build's executables, never stale hashes from target/debug/deps.
stage() {
    path=$(jq -er --arg src "/$1" '
        select(.reason == "compiler-artifact" and .executable != null
            and (.target.src_path | endswith($src))) | .executable
    ' "$tmp/build.jsonl")
    install -s -m 0555 "$path" "$pkg/bin/$2"
}
stage bin/chaos/src/main.rs chaos
stage sys/arch/alcatraz/src/main.rs alcatraz
stage srv/journald/src/main.rs chaos_journald
stage sys/kern/kern/tests/freebsd_gulag/main.rs freebsd_gulag
stage bin/chaos/tests/all.rs ui-tests

src=sys/arch/freebsd
if [ "$#" != 0 ]; then
    # Only the disposable boot runner uses these, before activating mac_gulag.
    cargo test --locked --offline --no-run --message-format=json-render-diagnostics \
        -p alcatraz-freebsd --lib --test live >>"$tmp/build.jsonl"
    cargo build --locked --offline --message-format=json-render-diagnostics \
        -p alcatraz-freebsd --example gulag_harness_probe >>"$tmp/build.jsonl"
    stage "$src/src/lib.rs" native-tests
    stage "$src/tests/live.rs" live-tests
    mkdir "$pkg/fixtures"
    install -m 0444 "$src/tests/fixtures/"driver_*.c "$src/tests/fixtures/driver_test.h" "$pkg/fixtures/"
    stage "$src/examples/gulag_harness_probe.rs" gulag_harness_probe
fi
install -m 0555 "$src/smoke-guest.sh" "$pkg/"
install -m 0555 "$src/fingerprint.sh" "$pkg/"
(cd "$src" && find src -type f -name '*.rs' | tar -cf - -T -) | tar -xf - -C "$pkg"
for file in Makefile mac_gulag.c label_slot.h policy_text.h socket_policy.h; do
    install -m 0644 "$src/kmod/$file" "$pkg/kmod/"
done
tar -c --zstd -f "$tmp/disc/gulag.tar.zst" --format=ustar \
    --uid 0 --gid 0 --uname root --gname wheel -C "$tmp" gulag
(cd "$tmp/disc" && sha256sum gulag.tar.zst > SHA256SUMS)
makefs -t cd9660 -o rockridge,label=GULAG "$tmp/smoke.iso" "$tmp/disc"
mv "$tmp/smoke.iso" "$output"
sha256 "$output"
