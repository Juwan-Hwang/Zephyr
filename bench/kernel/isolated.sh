#!/usr/bin/env bash
# Linux runner for the supervised desktop tests. No route to the host or WAN.
set -euo pipefail
if [[ $EUID == 0 || $# -lt 1 || ! -x $1 ]]; then
    echo 'Run as an ordinary user with the desktop lib test executable.' >&2
    exit 2
fi
: "${ZEPHYR_RELEASE_DIR:?missing pinned releases}"
exec sudo -n unshare --net -- /bin/sh -ec '
    ip link set lo up
    ip address add 10.231.255.1/32 dev lo
    exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --init-groups "$@"
' sh /usr/bin/env -i PATH=/usr/bin:/bin HOME="$HOME" TMPDIR="${TMPDIR:-/tmp}" \
    ${LLVM_PROFILE_FILE+"LLVM_PROFILE_FILE=$LLVM_PROFILE_FILE"} \
    ${LD_LIBRARY_PATH+"LD_LIBRARY_PATH=$LD_LIBRARY_PATH"} \
    ZEPHYR_RELEASE_DIR="$ZEPHYR_RELEASE_DIR" ZEPHYR_BRIDGE_LOCAL_IP=10.231.255.1 \
    ZEPHYR_BRIDGE_SLOTS=1 "$@"
