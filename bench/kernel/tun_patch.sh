#!/usr/bin/env bash
# Give only the private user/network namespace a usable TUN device.
set -euo pipefail
if [[ $EUID == 0 || $# != 1 || ! -x $1 ]]; then
    echo 'Run as an ordinary user with the desktop lib test executable.' >&2
    exit 2
fi
: "${ZEPHYR_RELEASE_DIR:?missing pinned releases}"
exec sudo -n unshare --mount --propagation private -- /bin/bash -euc '
    export PATH=/usr/sbin:/usr/bin:/sbin:/bin
    mount -t tmpfs -o nosuid,noexec,mode=755 tmpfs /dev/net
    mknod -m 600 /dev/net/tun c 10 200
    chown "$SUDO_UID:$SUDO_GID" /dev/net/tun
    # The ordinary bundled launcher rejects uid 0, including namespace root.
    exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --clear-groups --no-new-privs \
        unshare --user --map-current-user --keep-caps --net -- \
        setpriv --bounding-set=-all,+net_admin --inh-caps=-all,+net_admin \
            --ambient-caps=-all,+net_admin -- "$@"
' bash /usr/bin/env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin TMPDIR="${TMPDIR:-/tmp}" \
    ZEPHYR_RELEASE_DIR="$ZEPHYR_RELEASE_DIR" ZEPHYR_PARENT_NET="$(readlink /proc/self/ns/net)" \
    ${LLVM_PROFILE_FILE+"LLVM_PROFILE_FILE=$LLVM_PROFILE_FILE"} \
    ${LD_LIBRARY_PATH+"LD_LIBRARY_PATH=$LD_LIBRARY_PATH"} \
    /bin/bash -euc '
        ip link set lo up
        test_name=core_manager::core::tun_manager::tests::official_tun_patch_without_webview
        "$1" --ignored --exact --list "$test_name" | grep -Fx "$test_name: test"
        exec "$1" --ignored --exact "$test_name"
    ' bash "$1"
