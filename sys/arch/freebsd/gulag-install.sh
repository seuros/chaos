#!/bin/sh
# Run from a reviewed root-owned bundle, never from a user checkout.
set -eu
export PATH=/bin:/sbin:/usr/bin:/usr/sbin LC_ALL=C
umask 077
die() { echo "gulag-install: $*" >&2; exit 1; }
mode=${1:-check}
case "$mode" in check|install|rollback) ;; *) die "usage: sh gulag-install.sh [check|install|rollback]" ;; esac
[ "$(id -u)" = 0 ] || die "administrator required"
[ "$(uname -sm)" = "FreeBSD amd64" ] || die "requires FreeBSD amd64"
case "$(uname -r)" in 16.*) ;; *) die "requires FreeBSD 16" ;; esac
db=/var/db/gulag-install
files="/usr/local/bin/chaos /usr/local/bin/chaos_journald /usr/local/libexec/gulag /usr/local/etc/rc.d/gulag /boot/modules/mac_gulag.ko"
bundle=$(pwd -P)
trusted() {
    path=$1
    while :; do
        [ ! -L "$path" ] && [ "$(stat -f %u "$path")" = 0 ] ||
            die "not root-owned or symlink: $path"
        perm=$(stat -f %Lp "$path")
        [ $((0$perm & 022)) -eq 0 ] || die "writable by non-root: $path"
        [ "$path" != / ] || break
        path=$(dirname "$path")
    done
}
trusted /var/db
if [ "$mode" != check ] && [ "${2:-}" != locked ]; then
    exec lockf -t 0 /var/db/gulag-install.lock /bin/sh "$0" "$mode" locked
fi
if [ -e "$db" ] || [ -L "$db" ]; then trusted "$db"; fi
for dest in $files; do
    trusted "$(dirname "$dest")"
    if [ -e "$dest" ] || [ -L "$dest" ]; then
        trusted "$dest"
        [ -f "$dest" ] || die "not a regular file: $dest"
    fi
done
[ ! -e /var/run/gulag/monitor.pid ] && [ ! -e /var/run/gulag/service.pid ] &&
    [ ! -S /var/run/gulag/control ] || die "stop GULAG first"
restore() {
    for dest in $files; do
        if [ -f "$1$dest" ]; then
            install -S -o root -g wheel -m "$(stat -f %Lp "$1$dest")" "$1$dest" "$dest"
        elif [ -f "$1$dest.absent" ]; then
            rm -f "$dest"
        else
            die "incomplete backup for $dest"
        fi
    done
}
if [ "$mode" = rollback ]; then
    if [ -d "$db/pending" ]; then from=pending; else from=previous; fi
    [ -d "$db/$from" ] || die "no backup"
    restore "$db/$from"
    mv "$db/$from" "$(mktemp -d "$db/restored.XXXXXXXX")/"
    echo "Restored files only; verify the matching kernel before reboot."
    exit 0
fi
[ ! -d "$db/pending" ] || die "interrupted install: run rollback"
trusted "$bundle"
getent group gulag >/dev/null || die "create the gulag group first"
[ "$(devfs rule -s 1 show | awk '{$1="";print}')" = " hide" ] || die "devfs set 1 must only hide"
for mountpoint in / /home /tmp; do
    fs=$(mount -p | awk -v p="$mountpoint" '$2==p{print $3}')
    case "$fs" in ufs|zfs) ;; '') continue ;; *) die "unsupported $mountpoint: $fs" ;; esac
    [ "$mountpoint" != / ] || continue
    spacer=$mountpoint/.gulag-spacer
    [ -d "$spacer" ] && [ ! -L "$spacer" ] && [ "$(stat -f '%u:%Lp' "$spacer")" = 0:700 ] &&
        [ -z "$(ls -A "$spacer")" ] || die "provision empty root:0700 $spacer"
done
sources="bin/chaos bin/chaos_journald bin/alcatraz gulag.rc kmod/mac_gulag.ko"
for src in $sources SHA256SUMS kernel.version; do
    trusted "$bundle/$src"
    [ -f "$src" ] || die "missing $src"
done
[ "$(sha256 $sources kernel.version)" = "$(cat SHA256SUMS)" ] || die "artifact manifest mismatch"
[ "$(cat kernel.version)" = "$(sysctl -n kern.version)" ] || die "kernel build mismatch"
id=$(strings bin/alcatraz | sed -nE 's/.*gulag-v2:([a-f0-9]{64}).*/\1/p' | sort -u)
[ "${#id}" = 64 ] || die "missing or ambiguous helper build identity"
strings bin/chaos | grep -Fq "gulag-v2:$id" || die "client/helper build mismatch"
strings kmod/mac_gulag.ko | grep -Fxq "$id" || die "module/helper build mismatch"
set -- $sources
changed=no
for dest in $files; do
    cmp -s "$1" "$dest" || changed=yes
    shift
done
echo "Verified bundle for running kernel; changes needed: $changed"
[ "$mode" = install ] && [ "$changed" = yes ] || exit 0
mkdir -p "$db"
backup=$(mktemp -d "$db/backup.XXXXXXXX")
for dest in $files; do
    mkdir -p "$backup$(dirname "$dest")"
    if [ -f "$dest" ]; then cp -p "$dest" "$backup$dest"; else touch "$backup$dest.absent"; fi
done
mv "$backup" "$db/pending"
set -- $sources
for dest in $files; do
    perm=0555
    if [ "$dest" = /boot/modules/mac_gulag.ko ]; then perm=0444; fi
    install -S -o root -g wheel -m "$perm" "$1" "$dest"
    cmp "$1" "$dest"
    shift
done
if [ -d "$db/previous" ]; then mv "$db/previous" "$(mktemp -d "$db/older.XXXXXXXX")/"; fi
mv "$db/pending" "$db/previous"
echo "Installed files only. No module or service activated."
