#!/usr/bin/env bash
# Only fixed namespace setup runs as root. The probe can acknowledge each
# stage, but cannot supply names, routes or commands.
set -euo pipefail
if [[ $EUID == 0 || $# -gt 1 || ( $# == 1 && ! -x $1 ) ]]; then
    echo 'Run as an ordinary user with an optional desktop lib test executable.' >&2
    exit 2
fi
exec sudo -n unshare --mount --propagation private --net -- /bin/bash -euc '
    export PATH=/usr/sbin:/usr/bin:/sbin:/bin
    # Use glibc DNS, never a host stub, cache socket or search suffix.
    mount -t tmpfs -o size=64K,nosuid,nodev,noexec,mode=755 tmpfs /mnt
    printf "hosts: dns\n" > /mnt/nsswitch.conf
    printf "nameserver 192.0.2.53\nnameserver 2001:db8::53\noptions timeout:1 attempts:1\n" > /mnt/resolv.conf
    mount --bind /mnt/nsswitch.conf /etc/nsswitch.conf
    mount --bind /mnt/resolv.conf /etc/resolv.conf
    if [[ -d /run/nscd ]]; then
        mount -t tmpfs -o size=64K,nosuid,nodev,noexec,mode=755 tmpfs /run/nscd
    fi
    device() {
        ip tuntap add name "$1" mode tun user "$SUDO_UID"
    }
    routes() {
        ip -4 route add table 709 default dev z-tun src 10.47.0.1
        ip -6 route add table 709 default dev z-tun src fd00:47::1
    }
    ip link set lo up
    ip addr add 10.47.0.1/32 dev lo
    ip addr add fd00:47::1/128 dev lo nodad
    device z-wan
    device z-tun
    coproc PROBE {
        exec 3<>/dev/net/tun 4<>/dev/net/tun 5<>/dev/net/tun
        exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --clear-groups --no-new-privs \
            env -i PATH=/usr/bin:/bin "${@:3}" python3 -IB "$1" "$2"
    }
    pid=$PROBE_PID
    stage() {
        printf "%s\n" "$1" >&"${PROBE[1]}"
        read -r -t 30 reply <&"${PROBE[0]}"
        [[ $reply == ok ]] || exit 1
    }
    # Attach both queues before publishing either route, including on first use.
    stage attach
    ip link set dev z-wan up
    ip link set dev z-tun up
    ip route add 192.0.2.0/24 dev z-wan src 10.47.0.1
    ip -6 route add 2001:db8::/64 dev z-wan src fd00:47::1
    routes
    for family in -4 -6; do
        ip "$family" rule add priority 9001 prohibit
        ip "$family" rule add priority 9000 lookup 709
    done
    stage active
    ip link del z-tun
    stage lost
    device z-tun
    stage attach
    ip link set dev z-tun up
    routes
    stage recovered
    ip route add table 709 192.0.2.53/32 dev z-wan src 10.47.0.1
    stage dns4
    ip route del table 709 192.0.2.53/32
    ip -6 route add table 709 2001:db8::53/128 dev z-wan src fd00:47::1
    stage dns6
    ip -6 route del table 709 2001:db8::53/128
    if [[ -n $2 ]]; then
        ip -6 route add table 709 2001:db8::99/128 dev z-wan src fd00:47::1
        stage ipv6
        ip -6 route del table 709 2001:db8::99/128
    fi
    # Intentional wrong route while both rules still exist.
    ip route add table 709 192.0.2.99/32 dev z-wan src 10.47.0.1
    ip -6 route add table 709 2001:db8::99/128 dev z-wan src fd00:47::1
    stage misrouted
    ip route del table 709 192.0.2.99/32
    ip -6 route del table 709 2001:db8::99/128
    stage repaired
    for family in -4 -6; do
        ip "$family" rule del priority 9000 lookup 709
        ip "$family" rule del priority 9001 prohibit
    done
    stage released
    wait "$pid"
' bash "$(dirname "$0")/tun_loss.py" "${1:-}" \
    ${LLVM_PROFILE_FILE+"LLVM_PROFILE_FILE=$LLVM_PROFILE_FILE"} \
    ${LD_LIBRARY_PATH+"LD_LIBRARY_PATH=$LD_LIBRARY_PATH"}
