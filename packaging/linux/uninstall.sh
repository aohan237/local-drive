#!/usr/bin/env bash
set -euo pipefail

BIN="$HOME/.local/bin/local-drive"
if [ -x "$BIN" ]; then
  "$BIN" uninstall --purge || true
else
  systemctl --user disable --now local-drive.service 2>/dev/null || true
  rm -f "$HOME/.config/systemd/user/local-drive.service"
  rm -f "$HOME/.local/share/applications/local-drive.desktop"
  rm -f "$HOME/.local/share/kio/servicemenus/local-drive.desktop"
fi
echo "✅ Local Drive 已彻底卸载完成。"
