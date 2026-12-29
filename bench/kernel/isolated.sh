#!/usr/bin/env bash
# Linux runner for real-kernel tests. No route to the host or WAN.
set -euo pipefail
mode=supervised
case ${1:-} in
    --install) mode=install; shift ;;
    --xvfb) mode=desktop; shift ;;
    --traffic) mode=traffic; shift ;;
esac
if [[ $EUID == 0 || $# -lt 1 || ! -x $1 ]]; then
    echo 'Run as an ordinary user with a test executable.' >&2
    exit 2
fi
: "${ZEPHYR_RELEASE_DIR:?missing pinned releases}"
if [[ $mode == traffic ]]; then
    : "${ZEPHYR_SINGBOX_DIR:?missing pinned extension}" "${ZEPHYR_RENDER_FIXTURE:?missing renderer}"
    set -- /usr/bin/env ZEPHYR_SINGBOX_DIR="$ZEPHYR_SINGBOX_DIR" ZEPHYR_RENDER_FIXTURE="$ZEPHYR_RENDER_FIXTURE" "$@"
elif [[ $mode == desktop ]]; then
    : "${XDG_DATA_HOME:?missing data home}" "${XDG_CONFIG_HOME:?missing config home}" "${XDG_CACHE_HOME:?missing cache home}"
    set -- /usr/bin/env XDG_DATA_HOME="$XDG_DATA_HOME" XDG_CONFIG_HOME="$XDG_CONFIG_HOME" \
        XDG_CACHE_HOME="$XDG_CACHE_HOME" /usr/bin/xvfb-run -a "$@"
fi
exec sudo -n unshare --mount --propagation private --net -- /bin/sh -ec '
    export PATH=/usr/sbin:/usr/bin:/sbin:/bin
    ip link set lo up
    if [ "$1" = desktop ] || [ "$1" = supervised ]; then
        ip address add 10.231.255.1/32 dev lo
    fi
    if [ "$1" = desktop ]; then
        # The paired probe looks up its local receiver address via TEST-NET-1.
        ip route add 192.0.2.1/32 dev lo src 10.231.255.1
        # Only the candidate test uses this home, including its pinned executable.
        mount -t tmpfs -o "size=96M,nosuid,nodev,mode=700,uid=$SUDO_UID,gid=$SUDO_GID" zephyr-candidate /mnt
    elif [ "$1" = supervised ]; then
        # Only the supervised Naive fixture needs a private trust store.
        mount -t tmpfs -o "size=4M,nosuid,nodev,noexec,mode=700,uid=$SUDO_UID,gid=$SUDO_GID" tmpfs /etc/ssl/certs
    fi
    shift
    exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --init-groups "$@"
' sh "$mode" /usr/bin/env -i PATH=/usr/bin:/bin HOME="$HOME" TMPDIR="${TMPDIR:-/tmp}" \
    ${LLVM_PROFILE_FILE+"LLVM_PROFILE_FILE=$LLVM_PROFILE_FILE"} \
    ${LD_LIBRARY_PATH+"LD_LIBRARY_PATH=$LD_LIBRARY_PATH"} \
    ZEPHYR_RELEASE_DIR="$ZEPHYR_RELEASE_DIR" /bin/sh -ec '
        mode=$1
        shift
        if [ "$mode" != supervised ]; then
            exec "$@"
        fi
        export ZEPHYR_BRIDGE_LOCAL_IP=10.231.255.1 ZEPHYR_BRIDGE_SLOTS=1
        certs=/etc/ssl/certs
        test "$(stat -f -c %T "$certs")" = tmpfs
        export ZEPHYR_NAIVE_CERTS="$certs/fixture"
        (
            umask 077
            mkdir "$ZEPHYR_NAIVE_CERTS"
            cd "$ZEPHYR_NAIVE_CERTS"
            openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 1 \
                -subj /CN=ZephyrTestCA -addext basicConstraints=critical,CA:TRUE \
                -keyout root.key -out ../ca-certificates.crt
            openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
                -subj /CN=edge.invalid -addext subjectAltName=DNS:edge.invalid \
                -keyout edge.key -out edge.csr
            openssl x509 -req -in edge.csr -CA ../ca-certificates.crt -CAkey root.key \
                -copy_extensions copy -days 1 -out edge.crt
            rm root.key edge.csr
        )
        exec "$@"
    ' sh "$mode" "$@"
