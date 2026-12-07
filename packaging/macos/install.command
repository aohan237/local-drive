#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SRC_APP="$SCRIPT_DIR/Local Drive.app"
DEST_APP="/Applications/Local Drive.app"

echo "正在安装 Local Drive 到 /Applications ..."
rm -rf "$DEST_APP"
cp -R "$SRC_APP" "$DEST_APP"

# 清除浏览器下载标记（quarantine），避免 macOS Gatekeeper 误报“已损坏”
xattr -cr "$DEST_APP" || true
codesign --force --deep --sign - "$DEST_APP" 2>/dev/null || true

echo "✅ 安装完成！正在启动 Local Drive..."
open "$DEST_APP"
