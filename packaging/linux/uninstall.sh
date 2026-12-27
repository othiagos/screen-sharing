#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALLED_BIN="${HOME}/.local/bin/screen-share"
LOCAL_BIN="${SCRIPT_DIR}/screen-share"

if [[ -x "${INSTALLED_BIN}" ]]; then
    exec "${INSTALLED_BIN}" --uninstall "$@"
elif [[ -x "${LOCAL_BIN}" ]]; then
    exec "${LOCAL_BIN}" --uninstall "$@"
fi

# Fallback cleanup when the binary was already removed manually.
DATA_HOME="${XDG_DATA_HOME:-${HOME}/.local/share}"
rm -f \
    "${INSTALLED_BIN}" \
    "${DATA_HOME}/applications/com.screenshare.client.desktop" \
    "${DATA_HOME}/icons/hicolor/32x32/apps/com.screenshare.client.png" \
    "${DATA_HOME}/icons/hicolor/128x128/apps/com.screenshare.client.png" \
    "${DATA_HOME}/icons/hicolor/256x256/apps/com.screenshare.client.png"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${DATA_HOME}/applications" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "${DATA_HOME}/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "Screen Share desktop integration removed."
