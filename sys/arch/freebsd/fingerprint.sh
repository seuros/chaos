#!/bin/sh
# Run from the FreeBSD backend root. Keep the input list independent of
# checkout paths, generated module headers and Cargo's target directory.
set -eu
export LC_ALL=C
files=$(find src -type f -name '*.rs' ! -path '*/tests/*' ! -name tests.rs)
list=$(printf '%s\n' $files | sort)
hashes=$(sha256 $list kmod/mac_gulag.c kmod/label_slot.h kmod/policy_text.h kmod/socket_policy.h)
printf '%s\n' "$hashes" | sha256 -q
