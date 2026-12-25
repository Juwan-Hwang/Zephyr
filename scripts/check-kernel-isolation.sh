#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

pattern='zephyr-mihomo|sing-box|/configs\?force|"-t",[[:space:]]*"-f"|check -c|MetaCubeX|singbox[[:space:]]*::|"check"[[:space:]]*,[[:space:]]*"-c"|\[[[:space:]]*"version"[[:space:]]*,?[[:space:]]*\]'
exceptions_file="scripts/kernel-isolation-exceptions.txt"
violations=0

# Keep the guard effective when rustfmt wraps commands or imports over lines.
for fixture in 'use zephyr_kernel::singbox::BuildFeatures;' '["version"]' '["check",
    "-c", "minimal.json"]'; do
    if ! rg -Uq -e "$pattern" <<<"$fixture"; then
        echo "Kernel isolation pattern missed a probe fixture" >&2
        exit 1
    fi
done

while IFS= read -r file; do
    [[ -z "$file" || "$file" == \#* ]] && continue
    if ! rg -U -n -I -e "$pattern" "$file"; then
        echo "Invalid kernel isolation exception (no matching text): $file" >&2
        exit 1
    fi
done < "$exceptions_file"

while IFS= read -r file; do
    if rg -U -n -I -e "$pattern" "$file"; then
        if ! rg -Fxq "$file" "$exceptions_file"; then
            echo "Kernel-specific implementation outside an adapter: $file" >&2
            violations=1
        fi
    fi
done < <(rg -U -l -I -e "$pattern" apps/desktop/src-tauri/src apps/desktop/src crates/kernel-install/src \
    --glob '!crates/kernel-install/src/tests.rs' --glob '!**/*.test.*' --glob '!**/snapshots/**' --glob '!**/testdata/**' || true)

exit "$violations"
