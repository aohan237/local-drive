pub mod vfs;

#[cfg(target_os = "linux")]
pub mod fuse_linux;

#[cfg(target_os = "macos")]
pub mod nfs_macos;

#[cfg(target_os = "windows")]
pub mod webdav_windows;

pub use vfs::DufsVfs;

#[cfg(target_os = "linux")]
pub use fuse_linux::MountHandle;

#[cfg(target_os = "macos")]
pub use nfs_macos::MountHandle;

#[cfg(target_os = "windows")]
pub use webdav_windows::MountHandle;
