#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

pattern='zephyr-mihomo|sing-box|/configs\?force|"-t",[[:space:]]*"-f"|check -c|MetaCubeX'
exceptions_file="scripts/kernel-isolation-exceptions.txt"
violations=0

while IFS= read -r file; do
    [[ -z "$file" || "$file" == \#* ]] && continue
    if ! rg -n -I -e "$pattern" "$file"; then
        echo "Invalid kernel isolation exception (no matching text): $file" >&2
        exit 1
    fi
done < "$exceptions_file"

while IFS= read -r file; do
    if rg -n -I -e "$pattern" "$file"; then
        if ! rg -Fxq "$file" "$exceptions_file"; then
            echo "Kernel-specific implementation outside an adapter: $file" >&2
            violations=1
        fi
    fi
done < <(rg -l -I -e "$pattern" apps/desktop/src-tauri/src apps/desktop/src \
    --glob '!**/*.test.*' --glob '!**/snapshots/**' --glob '!**/testdata/**' || true)

exit "$violations"
