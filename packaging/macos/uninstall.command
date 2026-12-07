#!/usr/bin/env bash
set -euo pipefail

echo "正在停止 Local Drive 后台服务并卸载..."
if [ -x "/Applications/Local Drive.app/Contents/MacOS/local-drive" ]; then
  "/Applications/Local Drive.app/Contents/MacOS/local-drive" uninstall --purge || true
elif [ -x "$HOME/Library/Application Support/local-drive/local-drive" ]; then
  "$HOME/Library/Application Support/local-drive/local-drive" uninstall --purge || true
fi

rm -rf "/Applications/Local Drive.app" "$HOME/Applications/Local Drive.app" 2>/dev/null || true
echo "✅ Local Drive 已彻底卸载完成。可以关闭此窗口。"
