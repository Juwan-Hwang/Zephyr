#!/usr/bin/env bash
# Linux runner for the supervised desktop tests. No route to the host or WAN.
set -euo pipefail
if [[ $EUID == 0 || $# -lt 1 || ! -x $1 ]]; then
    echo 'Run as an ordinary user with the desktop lib test executable.' >&2
    exit 2
fi
: "${ZEPHYR_RELEASE_DIR:?missing pinned releases}"
exec sudo -n unshare --mount --propagation private --net -- /bin/sh -ec '
    export PATH=/usr/sbin:/usr/bin:/sbin:/bin
    ip link set lo up
    ip address add 10.231.255.1/32 dev lo
    # The checked helper starts with an empty environment. Give it a private
    # trust store, never an insecure TLS option or a host CA installation.
    mount -t tmpfs -o "size=4M,nosuid,nodev,noexec,mode=700,uid=$SUDO_UID,gid=$SUDO_GID" tmpfs /etc/ssl/certs
    exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --init-groups "$@"
' sh /usr/bin/env -i PATH=/usr/bin:/bin HOME="$HOME" TMPDIR="${TMPDIR:-/tmp}" \
    ${LLVM_PROFILE_FILE+"LLVM_PROFILE_FILE=$LLVM_PROFILE_FILE"} \
    ${LD_LIBRARY_PATH+"LD_LIBRARY_PATH=$LD_LIBRARY_PATH"} \
    ZEPHYR_RELEASE_DIR="$ZEPHYR_RELEASE_DIR" ZEPHYR_BRIDGE_LOCAL_IP=10.231.255.1 \
    ZEPHYR_BRIDGE_SLOTS=1 /bin/sh -ec '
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
    ' sh "$@"
