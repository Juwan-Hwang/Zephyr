#!/usr/bin/env bash
# Usage: scripts/update-kernel-manifest.sh v1.19.35
# Requires gh and Python 3.11+. No download credentials enter the manifest.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ $# != 1 || ! $1 =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Usage: $0 vMAJOR.MINOR.PATCH" >&2
  exit 2
fi
gh api "repos/MetaCubeX/mihomo/releases/tags/$1" | python3 scripts/kernel_manifest.py update "$1"
