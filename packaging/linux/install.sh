#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BINARY="${SCRIPT_DIR}/screen-share"

if [[ ! -f "${BINARY}" ]]; then
    echo "Error: 'screen-share' binary not found next to install.sh (${SCRIPT_DIR})." >&2
    exit 1
fi

chmod +x "${BINARY}"
exec "${BINARY}" --install "$@"
