KMOD=	mac_gulag
SRCS=	mac_gulag.c vnode_if.h gulag_build.h
WARNS=	6
CLEANFILES+=	gulag_build.h gulag_build.h.tmp

gulag_build.h: .PHONY
	@set -e; id=$$(cd ${.CURDIR}/.. && sh fingerprint.sh); \
	    test $${#id} -eq 64; \
	    test -r "${KERNBUILDDIR}/vers.c" || { echo "Set KERNBUILDDIR to the target kernel build"; exit 1; }; \
	    printf '#define GULAG_BUILD_ID "%s"\n' "$$id" > $@.tmp; \
	    sed -n 's/^#define VERSTR /#define GULAG_KERNEL /p' "${KERNBUILDDIR}/vers.c" >> $@.tmp; \
	    grep -q '^#define GULAG_KERNEL ' $@.tmp; \
	    mv $@.tmp $@

mac_gulag.o: gulag_build.h
.MAIN: all

.include <bsd.kmod.mk>
