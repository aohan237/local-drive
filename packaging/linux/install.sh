#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="$HOME/.local/bin"
APP_DIR="$HOME/.local/share/applications"
ICON_DIR="$HOME/.local/share/icons/hicolor/512x512/apps"

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"
install -Dm755 "$SCRIPT_DIR/local-drive" "$BIN_DIR/local-drive"
if [ -f "$SCRIPT_DIR/icon.png" ]; then
  install -Dm644 "$SCRIPT_DIR/icon.png" "$ICON_DIR/local-drive.png"
fi

cat > "$APP_DIR/local-drive.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Local Drive
Comment=跨平台轻量文件浏览器挂载插件（支持 dufs / WebDAV）
Exec="$BIN_DIR/local-drive"
Icon=local-drive
Terminal=false
Categories=Network;FileTools;Utility;
EOF

echo "✅ 安装完成！可在应用菜单搜索「Local Drive」启动，或在终端运行 $BIN_DIR/local-drive"
echo "登录账号后将自动在 Dolphin 左侧栏创建网盘入口。如需卸载，请运行 ./uninstall.sh。"
