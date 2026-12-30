#!/bin/bash
# The host is not a kernel. Full and Lite use the same target-specific pin.
set -euo pipefail
case "${1:-}" in
    aarch64-apple-darwin|x86_64-apple-darwin) ;;
    *) exit 2 ;;
esac
cargo build --locked -j 2 --release --target "$1" -p zephyr-service --bin zephyr-service
host="apps/desktop/src-tauri/bundled/zephyr-service.bin"
install -m 600 "${CARGO_TARGET_DIR:-target}/$1/release/zephyr-service" "$host"
/usr/bin/codesign --force --sign - --timestamp=none "$host"
/usr/bin/codesign --verify --strict "$host"
digest=$(/usr/bin/shasum -a 256 < "$host")
printf 'ZEPHYR_DARWIN_HOST_SHA256=%s\n' "${digest%% *}" >> "$GITHUB_ENV"
