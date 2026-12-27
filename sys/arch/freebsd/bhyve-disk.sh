#!/usr/local/bin/bash
# Make a bootable UFS disk as an ordinary user. No mdconfig, host mounts,
# account databases, user directories or /boot/loader.conf from the host.
set -euo pipefail
umask 022
export PATH=/bin:/sbin:/usr/bin:/usr/sbin:/usr/local/bin
[[ $(uname -sm) == "FreeBSD amd64" && $(id -u) != 0 && $# == 2 && -d $1 ]]
dir=$1
r=$dir/root
k=${GULAG_KERNBUILDDIR:-/usr/obj/usr/src/amd64.amd64/sys/GENERIC}
modules=$k/modules/usr/src/sys/modules
die() { echo "$*" >&2; exit 1; }
[[ -r $k/vers.c && -r $k/kernel ]] ||
    die "Set GULAG_KERNBUILDDIR to a FreeBSD 16 GENERIC build (including modules)."
# Use the build's revision, not /usr/src HEAD or the running host's kernel.
rev=$(sed -nE 's/^#define VERSTR "FreeBSD 16\.[^ ]+ #[0-9]+ [^ :]*-([0-9a-f]{12,40}):.*/\1/p' "$k/vers.c")
[[ -n $rev ]] && git -C /usr/src rev-parse --verify "$rev^{commit}" >/dev/null ||
    die "Need a clean Git-stamped FreeBSD 16 kernel build and that revision in /usr/src."
echo "Building disposable FreeBSD guest at $rev"
mkdir "$r"
mkdir -p "$r"/{bin,boot/{kernel,defaults,loader.conf.d},dev,etc,home/tester,lib,libexec,mnt,opt,root,sbin,tmp,var/{db,empty,log,run,tmp}}
mkdir -p "$r"/usr/{bin,lib,local/{bin,lib},sbin,share/{locale,misc},obj/GENERIC,src}
chmod 1777 "$r/tmp" "$r/var/tmp"
chmod 700 "$r/root"
git -C /usr/src archive "$rev" sys share/mk etc/group etc/master.passwd etc/shells usr.bin/login/login.conf |
    tar -xf - -C "$r/usr/src"
install -m 0444 "$k/kernel" "$modules"/{nullfs/nullfs,fdescfs/fdescfs,virtio/random/virtio_random}.ko "$r/boot/kernel/"
if [[ $2 == workspace ]]; then
    install -m 0444 "$modules/zfs/zfs.ko" "$r/boot/kernel/"
    install -m 0555 /sbin/{zfs,zpool} "$r/sbin/"
    touch "$r/etc/gulag-workspace"
    # No rustup settings, Cargo home, registry, project or user configuration.
    rust=$r/opt/rust
    target=lib/rustlib/x86_64-unknown-freebsd/lib
    mkdir -p "$rust/bin" "$rust/$target"
    install -m 0555 "$GULAG_RUST_SYSROOT/bin/rustc" "$rust/bin/"
    install -m 0444 "$GULAG_RUST_SYSROOT"/lib/librustc_driver-*.so "$rust/lib/"
    install -m 0444 "$GULAG_RUST_SYSROOT/$target"/*.{rlib,rmeta} "$rust/$target/"
    mkdir -p "$r/usr/local/etc/rc.d" "$r/usr/local/libexec" "$r/boot/modules"
    install -m 0444 /etc/rc.subr "$r/etc/"
    install -m 0555 /usr/sbin/{daemon,chroot} "$r/usr/sbin/"
    install -m 0555 /usr/bin/{protect,lockf} "$r/usr/bin/"
    install -m 0555 "$(dirname "$0")"/{gulag.rc,gulag-install.sh} "$r/root/"
    printf 'gulag_enable=YES\ngulag_experimental_workspace=YES\n' >"$r/etc/rc.conf"
fi
install -m 0444 "$k"/*.h "$k/vers.c" "$r/usr/obj/GENERIC/"
cp -R /boot/lua "$r/boot/"
install -m 0444 /boot/{loader,loader.rc,device.hints} "$r/boot/"
install -m 0444 /boot/defaults/loader.conf "$r/boot/defaults/"
cat >"$r/boot/loader.conf" <<'EOF'
autoboot_delay="-1"
beastie_disable="YES"
vfs.root.mountfrom="ufs:/dev/vtbd0"
virtio_random_load="YES"
nullfs_load="YES"
fdescfs_load="YES"
kern.cam.boot_delay="100"
debug.debugger_on_panic="0"
kern.panic_reboot_wait_time="2"
EOF
if [[ ${GULAG_LOAD:-late} == boot ]]; then
    backend=$(dirname "$0")
    mkdir "$1/boot-build"
    cp -R "$backend/src" "$backend/fingerprint.sh" "$1/boot-build/"
    mkdir "$1/boot-build/kmod"
    cp "$backend"/kmod/{Makefile,mac_gulag.c,label_slot.h,policy_text.h,socket_policy.h} "$1/boot-build/kmod/"
    make -s -C "$1/boot-build/kmod" SYSDIR=/usr/src/sys KERNBUILDDIR="$k"
    install -m 0444 "$1/boot-build/kmod/mac_gulag.ko" "$r/boot/kernel/"
    echo 'mac_gulag_load="YES"' >>"$r/boot/loader.conf"
    touch "$r/etc/gulag-boot"
fi

# Base utilities for init, kmod builds and the command/console fixtures.
install -m 0555 /libexec/ld-elf.so.1 "$r/libexec/"
install -m 0555 /bin/{sh,ls,cat,chflags,chmod,cp,date,dd,df,echo,expr,hostname,kenv,kill,link,ln,mkdir,mv,ps,pwd,realpath,rm,rmdir,sleep,stty,sync,test,timeout} "$r/bin/"
install -m 0555 /sbin/{devfs,dmesg,ifconfig,init,kldstat,kldload,halt,ldconfig,md5,mount,mount_cd9660,mount_nullfs,reboot,sha256,sha256sum,sysctl,umount} "$r/sbin/"
install -m 0555 /sbin/kldunload "$r/sbin/"
install -m 0555 /usr/bin/{ar,awk,basename,bmake,cc,clang,cmp,ctfconvert,ctfmerge,cut,dirname,diff,env,false,file,find,getent,grep,head,id,install,join,ld,ld.lld,ldd,limits,llvm-nm,llvm-objcopy,llvm-strip,llvm-readelf,lorder,m4,make,mktemp,nm,objcopy,paste,patch,printf,readelf,sed,sort,stat,strings,strip,tail,tar,tee,time,touch,tr,true,uname,uniq,wc,what,which,whoami,xargs,yacc,zstd} "$r/usr/bin/"
install -m 0555 /usr/sbin/{chown,config,jls,kldxref,jail,mtree,pwd_mkdb} "$r/usr/sbin/"
cp -P /lib/*.so* "$r/lib/"
cp -P /usr/lib/{*.so*,*crt*.o,libcompiler_rt.a,libgcc.a,libgcc_eh.a,libc_nonshared.a,libssp_nonshared.a} "$r/usr/lib/"
install -m 0555 /usr/local/bin/bash "$r/usr/local/bin/"
install -m 0444 /usr/local/lib/{libdbus-1.so.3,libintl.so.8} "$r/usr/local/lib/"
cp -R /usr/include "$r/usr/"
cp -R /usr/lib/clang "$r/usr/lib/"
cp -R /usr/share/locale/C.UTF-8 "$r/usr/share/locale/"
cp -R /usr/share/misc/termcap* "$r/usr/share/misc/"
ln -s ../src/share/mk "$r/usr/share/mk"
install -m 0644 "$r/usr/src/etc/"{group,shells} "$r/usr/src/usr.bin/login/login.conf" "$r/etc/"
printf 'tester:*:1501:\n' >>"$r/etc/group"
printf 'gulag:*:1502:tester,second\nsecond:*:1503:\n' >>"$r/etc/group"
sed 's/^root::/root:*:/' "$r/usr/src/etc/master.passwd" >"$r/etc/account.in"
printf 'tester:*:1501:1501::0:0:Tester:/home/tester:/bin/sh\n' >>"$r/etc/account.in"
printf 'second:*:1503:1503::0:0:Second:/home/second:/bin/sh\n' >>"$r/etc/account.in"
printf '::1 localhost\n127.0.0.1 localhost\n' >"$r/etc/hosts"
printf 'hosts: files\npasswd: files\ngroup: files\n' >"$r/etc/nsswitch.conf"
echo '/dev/vtbd0 / ufs rw 1 1' >"$r/etc/fstab"
echo "$rev" >"$r/etc/gulag-revision"
install -m 0555 "$(dirname "$0")/bhyve-rc.sh" "$r/etc/rc"

# Set guest ownership in the filesystem spec, never via chown on the host.
mtree -c -k type,uid,gid,mode -p "$r" | sed -E 's/(uid|gid)=[0-9]+/\1=0/g' >"$dir/mtree.spec"
makefs -t ffs -o version=2 -Z -s 3328m -F "$dir/mtree.spec" "$dir/guest.ufs" "$r"
