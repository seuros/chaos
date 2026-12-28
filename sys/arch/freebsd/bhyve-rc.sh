#!/bin/sh
# /etc/rc of the disposable test disk only. Never run on the host.
set -eu
export PATH=/bin:/sbin:/usr/bin:/usr/sbin HOME=/root TERM=vt100
[ "$(sysctl -n kern.vm_guest)" = bhyve ] &&
    [ "$(sysctl -n security.jail.jailed)" = 0 ] &&
    [ "$(kenv gulag_smoke)" = disposable ] &&
    [ -s /etc/gulag-revision ] || exit 1

finish() {
    result=$?
    trap - EXIT
    set +e
    echo "GULAG: guest exit $result"
    sync
    /sbin/halt -qp
}
trap finish EXIT
uname -a
uname -v | grep -Fq "$(cat /etc/gulag-revision)"
[ "$(sysctl -n debug.witness.watch)" -gt 0 ]
[ "$(sysctl -n kern.features.invariants)" = 1 ]
mount -uw /
hostname gulag-guest
pwd_mkdb -p /etc/account.in
chown 1501:1501 /home/tester
ldconfig -elf /lib /usr/lib /usr/local/lib
ifconfig lo0 inet 127.0.0.1/8 up
ifconfig lo0 inet6 ::1 prefixlen 128
devfs rule -s 1 add hide
for n in 1 2 3 4 5 6 7 8 9 10; do
    [ ! -c /dev/cd0 ] || break
    sleep 1
done
mount -t cd9660 -o ro /dev/cd0 /mnt
cd /mnt
sha256sum -c SHA256SUMS
tar -xf gulag.tar.zst -C /opt
cd /opt/gulag
umount /mnt
make -s -C kmod SYSDIR=/usr/src/sys KERNBUILDDIR=/usr/obj/GENERIC
sha256 kmod/mac_gulag.ko
if [ ! -f /etc/gulag-boot ]; then
if kldstat -q -m mac_gulag; then exit 10; fi
if ./bin/chaos gulag status --check 2>/tmp/unloaded; then exit 11; else [ "$?" = 1 ]; fi
grep -q 'GULAG unavailable' /tmp/unloaded
echo "GULAG: unloaded status check passed"
CHAOS_FREEBSD_TEST_HELPER="$PWD/bin/alcatraz" ./bin/live-tests --ignored --exact helper_refuses_filesystem_requests_before_executing_target
fi

snapshot() {
    jls -an jid path
    mount -p
    for path in /chaos-jail-* /tmp/chaos-jail-* /workspace/chaos-jail-* /.gulag-state/chaos-jail-*; do
        if [ -d "$path" ]; then echo "$path"; fi
    done
}
snapshot >/tmp/before
./bin/native-tests native_ --ignored --list > /tmp/native-list
grep -q 'native_same_source_carveout_is_refused_without_forcing_or_losing_cleanup: test' /tmp/native-list
env -i PATH="$PATH" HOME=/root LANG=C.UTF-8 \
    CHAOS_FREEBSD_TEST_HELPER="$PWD/bin/alcatraz" \
    CHAOS_FREEBSD_TEST_HARNESS_PROBE="$PWD/bin/gulag_harness_probe" \
    ./bin/native-tests native_ --ignored --nocapture --test-threads=1
snapshot >/tmp/after
diff -u /tmp/before /tmp/after
echo "GULAG: native tests passed"
wire=gulag_transport::tests::wire_rejects_identity_fields_unknown_versions_and_mismatched_rights
./bin/native-tests --list --exact "$wire" | grep -Fxq "$wire: test"
./bin/native-tests --exact "$wire"

# One explicit activation, inside this throwaway VM, for all live checks.
if [ -f /etc/gulag-boot ]; then
    kldstat -n mac_gulag
    sha256 /boot/kernel/mac_gulag.ko
    echo "GULAG: boot load passed"
else
    kldload /opt/gulag/kmod/mac_gulag.ko
    echo "GULAG: late load passed"
fi
./bin/chaos gulag status --driver-only
if kldunload mac_gulag; then exit 22; fi
./bin/chaos gulag status --driver-only
CHAOS_FREEBSD_TEST_HELPER="$PWD/bin/alcatraz" ./bin/live-tests --ignored --exact live_network_process_driver_without_filesystem_restrictions
sha256 bin/chaos bin/alcatraz /boot/kernel/kernel
baseline=$(sysctl -n security.mac.gulag.labels)
for fixture in driver_credentials driver_sockets; do
    cc -Wall -Wextra -Werror -I kmod "fixtures/$fixture.c" -o "/tmp/$fixture"
    "/tmp/$fixture"
    echo "GULAG: $fixture passed"
done
stress() {
    n=0
    while [ "$n" -lt 16 ]; do
        /tmp/driver_credentials
        n=$((n+1))
    done
}
stress &
first=$!
stress
wait "$first"
for i in 1 2 3 4 5; do
    labels=$(sysctl -n security.mac.gulag.labels)
    echo "GULAG: labels $labels (baseline $baseline)"
    [ "$labels" != "$baseline" ] || break
    sleep 1
done
[ "$labels" = "$baseline" ]
echo "GULAG: driver stress passed"
if CHAOS_STORAGE_URL=sqlite:///root/status.sqlite ./bin/chaos gulag status --check >/tmp/status.out 2>/tmp/status.err; then
    echo "Unexpected readiness without a supervisor"
    exit 12
fi
grep -q 'GULAG supervisor disconnected' /tmp/status.err || {
    cat /tmp/status.err
    exit 13
}
echo "GULAG: disconnected preflight refused"
sh ./smoke-guest.sh --live tester
snapshot >/tmp/after
diff -u /tmp/before /tmp/after
if [ -f /etc/gulag-workspace ]; then
    [ -c /dev/vtbd1 ]
    kldload zfs
    # The installed zpool may know features newer than this guest kernel.
    zpool create -d -o cachefile=none -m /workspace gulagtest /dev/vtbd1
    mount -p | grep -Eq '^gulagtest[[:space:]]+/workspace[[:space:]]+zfs[[:space:]]'
    probe=gulag_mount::tests::workspace::disposable_workspace_jail
    ./bin/native-tests --ignored --exact "$probe" --list | grep -Fxq "$probe: test"
    snapshot >/tmp/with-pool
    mkdir -m 0700 /workspace/.gulag-spacer
    mkdir /workspace/tester
    chown tester /workspace/tester
    for tmp in /tmp /workspace; do
        env -i PATH="$PATH" HOME=/root TMPDIR="$tmp" \
            ./bin/native-tests --ignored --exact "$probe" --nocapture
        parent=$tmp
        if [ "$tmp" = /workspace ]; then parent=/workspace/tester; fi
        env -i PATH="$PATH" HOME=/root ./bin/chaos --gulag-launch --user tester -- \
            "$PWD/bin/freebsd_gulag" --run-live "$PWD/bin/alcatraz" "$parent"
        snapshot >/tmp/after
        diff -u /tmp/with-pool /tmp/after
    done
    cp /root/gulag.rc .
    sysctl -n kern.version >kernel.version
    manifest() {
        sha256 bin/chaos bin/chaos_journald bin/alcatraz gulag.rc kmod/mac_gulag.ko kernel.version >SHA256SUMS
    }
    manifest
    admin() { sh /root/gulag-install.sh "$1"; }
    admin check
    [ ! -e /usr/local/libexec/gulag ]
    admin install
    admin install
    [ ! -e /var/run/gulag/control ]
    mv /var/db/gulag-install/previous /var/db/gulag-install/pending
    if admin install; then exit 23; fi
    admin rollback
    [ ! -e /usr/local/libexec/gulag ]
    admin install
    echo '# upgrade' >>gulag.rc
    if admin install; then exit 21; fi
    manifest
    admin install
    cmp gulag.rc /usr/local/etc/rc.d/gulag
    admin rollback
    cmp /root/gulag.rc /usr/local/etc/rc.d/gulag
    cmp bin/chaos /usr/local/bin/chaos
    /usr/local/bin/chaos gulag status --driver-only
    # A different source set must not pass the running module check.
    # Compile a second module in this VM but never activate it.
    printf '\n// stale build fixture\n' >>src/gulag_service.rs
    make -s -C kmod SYSDIR=/usr/src/sys KERNBUILDDIR=/usr/obj/GENERIC
    [ "$(sh fingerprint.sh)" != "$(sysctl -n security.mac.gulag.build_id)" ]
    strings kmod/mac_gulag.ko | grep -Fxq "$(sh fingerprint.sh)"
    manifest
    if admin check 2>/tmp/mixed; then exit 27; fi
    grep -q 'module/helper build mismatch' /tmp/mixed || { cat /tmp/mixed; exit 28; }
    /usr/local/bin/chaos gulag status --driver-only
    echo "GULAG: stale bundle refused"
    ln -sf /usr/local/bin/chaos bin/chaos
    ln -sf /usr/local/bin/chaos_journald bin/chaos_journald
    echo "GULAG: installer passed"
    rc=/usr/local/etc/rc.d/gulag
    /opt/rust/bin/rustc --version
    mkdir /home/second
    chown second:second /home/second
    as_user() {
        account=$1
        groups=$2
        shift 2
        env -i PATH="$PATH" HOME="/home/$account" LANG=C.UTF-8 \
            chroot -u "$account" -g "$account" -G "$groups" / "$@"
    }
    ui=suite::pty_console::tests::freebsd_gulag_ui_workspace_exec_resize_and_shutdown
    service_ui() {
        as_user "$1" "$1,gulag" /usr/bin/env CHAOS_FREEBSD_SERVICE_PARENT="$2" \
            CHAOS_FREEBSD_TEST_USER="$1" CHAOS_FREEBSD_TEST_HELPER="$PWD/bin/alcatraz" \
            CHAOS_FREEBSD_TEST_JOURNAL="$PWD/bin/chaos_journald" \
            "$PWD/bin/ui-tests" --ignored --exact "$ui" --nocapture
    }
    start_service() {
        "$rc" start
        for i in 1 2 3 4 5; do
            [ ! -S /var/run/gulag/control ] || break
            sleep 1
        done
        [ -S /var/run/gulag/control ]
        "$rc" status
    }
    interrupt_service() {
        case_dir=$(mktemp -d "$parent/recovery.XXXXXXXX")
        if [ "$1" = worker ]; then touch "$case_dir/terminate-worker"; fi
        chown tester "$case_dir"
        env -i PATH="$PATH" HOME=/home/tester chroot -u tester -g tester -G tester,gulag / \
            "$PWD/bin/freebsd_gulag" --interrupt-service "$PWD/bin/alcatraz" "$case_dir" \
            </dev/null >/tmp/interrupt.out 2>/tmp/interrupt.err &
        client=$!
        for i in 1 2 3 4 5; do
            [ ! -s "$case_dir/started" ] || break
            sleep 1
        done
        [ -s "$case_dir/started" ] || { cat /tmp/interrupt.err; exit 16; }
        read worker descendant <"$case_dir/started"
        case "$descendant" in ''|*[!0-9]*) exit 19 ;; esac
        case "$1" in
            worker) : ;;
            client)
                if as_user second second,gulag /usr/bin/env CHAOS_STORAGE_URL=sqlite:///home/second/busy.sqlite \
                    /usr/local/bin/chaos gulag status --check 2>/tmp/busy; then exit 24; fi
                grep -q 'supervisor busy' /tmp/busy || { cat /tmp/busy; exit 25; }
                kill -KILL "$client" ;;
            stop) "$rc" stop ;;
            crash|busy)
                if [ "$1" = busy ]; then
                    # Pin the guest's nullfs root across worker restart.
                    saved_pwd=$PWD
                    cd /.gulag-state/chaos-jail-*/view
                fi
                old=$(cat /var/run/gulag/service.pid)
                kill -KILL "$old" ;;
        esac
        result=0
        wait "$client" || result=$?
        [ "$result" -ne 0 ]
        if [ "$1" = crash ] || [ "$1" = busy ]; then
            grep -q 'before command completion' /tmp/interrupt.err || { cat /tmp/interrupt.err; exit 17; }
            for i in 1 2 3 4 5 6; do
                sleep 1
                new=$(cat /var/run/gulag/service.pid 2>/dev/null || :)
                if [ -n "$new" ] && [ "$new" != "$old" ] && kill -0 "$new" 2>/dev/null; then break; fi
            done
            [ -n "$new" ] && [ "$new" != "$old" ] && kill -0 "$new" || exit 20
            if [ "$1" = busy ]; then
                sleep 3
                [ "$(cat /var/run/gulag/service.pid)" = "$new" ]
                [ ! -e /var/run/gulag/recovery-failed ]
                cd "$saved_pwd"
            fi
            "$rc" status
        elif [ "$1" = stop ]; then
            start_service
        fi
        for i in 1 2 3 4 5; do
            snapshot >/tmp/after
            if diff -q /tmp/with-pool /tmp/after >/dev/null && ! kill -0 "$descendant" 2>/dev/null; then break; fi
            sleep 1
        done
        diff -u /tmp/with-pool /tmp/after
        if [ "$1" = busy ]; then
            [ "$(cat /var/run/gulag/service.pid)" = "$new" ]
            as_user tester tester,gulag /usr/bin/env CHAOS_STORAGE_URL=sqlite:///home/tester/status.sqlite \
                /usr/local/bin/chaos gulag status --check
        fi
        if kill -0 "$descendant" 2>/dev/null; then exit 18; fi
        [ ! -e "$case_dir/completed" ]
        [ "$(wc -l <"$case_dir/started")" -eq 1 ]
        echo "GULAG: recovered $1 under $parent"
    }
    for parent in /tmp /workspace/tester /home/tester; do
        if [ "$parent" = /home/tester ]; then
            # Preserve the UFS fixtures and baseline until after pool export.
            mv /home /home.ufs
            mv /tmp /tmp.ufs
            mkdir /home /tmp
            zfs create -o mountpoint=/home -o atime=off gulagtest/home
            zfs create -o mountpoint=/tmp -o atime=off -o setuid=off gulagtest/tmp
            mount -p | grep -Eq '^gulagtest/home[[:space:]]+/home[[:space:]]+zfs[[:space:]]'
            mount -p | grep -Eq '^gulagtest/tmp[[:space:]]+/tmp[[:space:]]+zfs[[:space:]].*nosuid'
            chmod 1777 /tmp
            mkdir -m 0700 /home/.gulag-spacer /tmp/.gulag-spacer
            mkdir /home/tester /home/second
            chown tester:tester /home/tester
            chown second:second /home/second
            snapshot >/tmp/with-pool
        fi
        start_service
        if as_user tester tester /usr/bin/env CHAOS_STORAGE_URL=sqlite:///home/tester/status.sqlite \
            "$PWD/bin/chaos" gulag status --check 2>/tmp/denied; then exit 14; fi
        grep -qi 'permission denied' /tmp/denied || { cat /tmp/denied; exit 15; }
        service_ui tester "$parent" &
        first=$!
        service_ui second /tmp
        wait "$first"
        echo "GULAG: concurrent consoles resumed under $parent"
        for event in worker client stop crash busy; do
            interrupt_service "$event"
        done
        env -i PATH="$PATH" HOME=/home/tester ./bin/freebsd_gulag --run-service "$PWD/bin/alcatraz" "$parent"
        "$rc" stop
        [ ! -e /var/run/gulag/control ]
        snapshot >/tmp/after
        diff -u /tmp/with-pool /tmp/after
    done
    echo "GULAG: supervisor restart passed"
    zpool export gulagtest
    rmdir /home /tmp
    mv /home.ufs /home
    mv /tmp.ufs /tmp
    snapshot >/tmp/after
    diff -u /tmp/before /tmp/after
    echo "GULAG: workspace probe passed on UFS and ZFS"
fi
dmesg >/tmp/kernel.log
if grep -iE 'lock order reversal|panic:|KDB: stack backtrace|fatal trap|witness.*warning' /tmp/kernel.log; then
    exit 1
else
    [ "$?" = 1 ]
fi
