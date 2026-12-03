#!/bin/sh
# Re-sync app/ (the recorded front-end snapshot) from a Zephyr commit.
#   sh refresh_app.sh [REPO] [COMMIT]     defaults: /workspace/work/Zephyr origin/main
# 1. git archive COMMIT into a temp tree (never touches REPO's working tree)
# 2. pnpm install --frozen-lockfile + `pnpm run build:css` (copy-shared → build:tokens → copy-tokens → build:uno)
#    so _shared/index.js, tokens-*.css and uno-generated.css match the commit
# 3. replace app/ with apps/desktop/src and apply app-overlay/ (logo, fonts, demo mock + bootstrap)
# Edit the mock in app-overlay/demo/ (app/demo/ is overwritten on every refresh).
set -e
cd "$(dirname "$0")"
REPO=${1:-/workspace/work/Zephyr}
COMMIT=${2:-origin/main}
SHA=$(git -C "$REPO" rev-parse --short "$COMMIT")
TMP=${TMPDIR:-/tmp}/zephyr-src-$SHA
rm -rf "$TMP"; mkdir -p "$TMP"
git -C "$REPO" archive "$COMMIT" | tar -x -C "$TMP"
(cd "$TMP" && pnpm install --frozen-lockfile --ignore-scripts >/dev/null && pnpm run build:css)
rm -rf app
cp -a "$TMP/apps/desktop/src" app
python3 app-overlay/apply_overlay.py app
echo "$SHA $(git -C "$REPO" log -1 --format=%cI "$COMMIT")" > app/.source-commit
echo "app/ refreshed from $REPO @ $SHA"
