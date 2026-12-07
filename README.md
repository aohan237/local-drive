# Local Drive (`local-drive`)

基于 **Rust** 构建的跨平台轻量文件浏览器挂载插件，将 `dufs` / WebDAV 等远端文件服务（后续可扩展 SFTP / S3 等）直接挂载到系统原生文件浏览器（**Linux Dolphin**、**macOS Finder**、**Windows 文件资源管理器**），支持拖拽上传下载、在线编辑、多账号安全存储与一键热切换。

## 三端安装包与特性（均免装第三方驱动）

| 平台 | 文件管理器 | 安装包 | 挂载后端 | 默认入口 | 密码存储 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Linux** | Dolphin | `.deb` / `.tar.gz` | FUSE3 (`fuse.davfs`) | `~/LocalDrive` + 侧边栏 & 右键菜单 | KWallet / Secret Service |
| **macOS** | Finder | `.dmg` (`Local Drive.app`) | 纯 Rust 本地 NFSv3（无需 macFUSE） | `~/LocalDrive` | macOS Keychain |
| **Windows** | 文件资源管理器 | `setup.exe` | 纯 Rust 本地 WebDAV 代理（无需 WinFsp） | `Z:` 盘 | Windows 凭据管理器 |

## 轻量化与防卡死保障
- **进程隔离**：独立用户态轻量进程，绝不拖垮文件管理器。
- **快速失败熔断**：连接超时 2 秒、元数据超时 5 秒，服务端不可达时自动触发 5 秒快速熔断，不卡界面。
- **自动拦截系统垃圾文件**：过滤 `.Trash*`、`.DS_Store`、`._*`、`desktop.ini`、`Thumbs.db`、`$RECYCLE.BIN`，保持远端目录整洁。
- **后台自动刷新**：挂载/切换账号后在后台预热缓存并自动通知文件管理器刷新。

## 使用与卸载
1. 运行安装包安装后启动 **Local Drive**。
2. 输入用户名与密码，点击 **「连接并使用」**（自动校验、保存、挂载、集成侧边栏并后台刷新）。
3. 勾选 **「开机自动连接」** 后关闭窗口即可无感常驻。
4. **停止服务 / 彻底卸载**：可在界面「高级设置」中一键停止后台服务或彻底卸载，也支持命令行：
   ```bash
   local-drive service status | start | stop
   local-drive uninstall --purge
   ```
