//! Linux Unix Socket 原子接管与安全还原 (`/var/run/trim_music.socket` <-> `/var/run/trim_music_upstream.socket`)。
//!
//! 设计原则：
//! - 零侵入：绝不修改飞牛官方 Nginx 配置、二进制程序或官方数据库。
//! - 幂等与防覆盖：通过 `SO_PEERCRED` 识别当前监听进程身份（官方 `trim-music` 还是本代理），
//!   使用 `renameat2(RENAME_NOREPLACE)` 原子迁移官方 Socket，避免误覆盖真实官方入口。
//! - 停止即还原：收到 `SIGTERM` / `SIGINT` 或执行 `hotmusic-fnos restore` 时自动还原官方 Socket。

use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct SocketTakeover {
    pub target_sock: PathBuf,
    pub upstream_sock: PathBuf,
}

impl SocketTakeover {
    pub fn new(target_sock: PathBuf, upstream_sock: PathBuf) -> Self {
        Self {
            target_sock,
            upstream_sock,
        }
    }
}

#[cfg(unix)]
mod unix_impl {
    use super::SocketTakeover;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::Duration;

    #[derive(Debug, PartialEq, Eq)]
    enum SocketOwner {
        Absent,
        Stale,
        OfficialTrimMusic,
        OurProxy,
        OtherProcess(String),
    }

    fn is_socket_file(path: &Path) -> Result<bool, String> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_socket() {
                    Ok(true)
                } else {
                    Err(format!(
                        "路径 {} 存在但不是 Unix Socket，拒绝覆盖",
                        path.display()
                    ))
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("检查路径 {} 失败: {e}", path.display())),
        }
    }

    fn inspect_socket_owner(path: &Path) -> Result<SocketOwner, String> {
        if !is_socket_file(path)? {
            return Ok(SocketOwner::Absent);
        }
        let stream = match UnixStream::connect(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                return Ok(SocketOwner::Stale);
            }
            Err(_) => return Ok(SocketOwner::OtherProcess("unconnectable".into())),
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));

        // 通过 Linux SO_PEERCRED 读取监听该 Socket 的内核真实 PID
        use std::os::fd::AsRawFd;
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if rc != 0 || cred.pid <= 0 {
            return Ok(SocketOwner::OtherProcess("unknown_pid".into()));
        }

        let exe_link = format!("/proc/{}/exe", cred.pid);
        let exe_name = std::fs::read_link(&exe_link)
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_default();
        // 处理覆盖更新后内核附加的 ` (deleted)` 后缀
        let clean_name = exe_name.trim_end_matches(" (deleted)");

        if clean_name == "trim-music" || clean_name.starts_with("trim_music") {
            Ok(SocketOwner::OfficialTrimMusic)
        } else if clean_name == "hotmusic-fnos" {
            Ok(SocketOwner::OurProxy)
        } else {
            Ok(SocketOwner::OtherProcess(clean_name.to_string()))
        }
    }

    fn atomic_rename_no_replace(src: &Path, dst: &Path) -> Result<(), String> {
        let c_src =
            CString::new(src.as_os_str().as_bytes()).map_err(|_| "无效源 Socket 路径")?;
        let c_dst =
            CString::new(dst.as_os_str().as_bytes()).map_err(|_| "无效目标 Socket 路径")?;
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                c_src.as_ptr(),
                libc::AT_FDCWD,
                c_dst.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            let err = std::io::Error::last_os_error();
            Err(format!(
                "原子移动 Socket 失败 ({} -> {}): {err}",
                src.display(),
                dst.display()
            ))
        }
    }

    impl SocketTakeover {
        /// 准备接管并绑定 `/var/run/trim_music.socket`，返回已就绪的 `tokio::net::UnixListener`。
        pub fn prepare_and_bind(&self) -> Result<tokio::net::UnixListener, String> {
            let target_owner = inspect_socket_owner(&self.target_sock)?;
            let upstream_owner = inspect_socket_owner(&self.upstream_sock)?;

            match (&target_owner, &upstream_owner) {
                // 正常首次接管：target 是官方 trim-music，把 target 原子挪到 upstream
                (SocketOwner::OfficialTrimMusic, SocketOwner::Absent | SocketOwner::Stale) => {
                    if upstream_owner == SocketOwner::Stale {
                        let _ = std::fs::remove_file(&self.upstream_sock);
                    }
                    atomic_rename_no_replace(&self.target_sock, &self.upstream_sock)?;
                    log::info!(
                        "已将官方飞牛音乐 Socket 安全迁移至 {}",
                        self.upstream_sock.display()
                    );
                }
                // 已经是接管状态（例如本服务重启，upstream 仍是官方 trim-music）
                (
                    SocketOwner::Absent | SocketOwner::Stale | SocketOwner::OurProxy,
                    SocketOwner::OfficialTrimMusic,
                ) => {
                    if target_owner != SocketOwner::Absent {
                        let _ = std::fs::remove_file(&self.target_sock);
                    }
                    log::info!(
                        "检测到官方上游 Socket 已就绪 ({})，复用现有接管状态",
                        self.upstream_sock.display()
                    );
                }
                // 官方 trim-music 重启后重新占据了 target，而 upstream 变为了 stale
                (SocketOwner::OfficialTrimMusic, SocketOwner::OfficialTrimMusic) => {
                    // 罕见双监听：保留最新 target，清理旧 upstream 后重新挪移
                    let _ = std::fs::remove_file(&self.upstream_sock);
                    atomic_rename_no_replace(&self.target_sock, &self.upstream_sock)?;
                }
                (_, SocketOwner::OtherProcess(other)) => {
                    return Err(format!(
                        "上游路径 {} 被其他未知进程 ({other}) 占用，为保护系统安全已中止接管",
                        self.upstream_sock.display()
                    ));
                }
                (SocketOwner::OtherProcess(other), _) => {
                    return Err(format!(
                        "官方入口 {} 已被其他扩展进程 ({other}) 接管，请先停止冲突的音乐扩展",
                        self.target_sock.display()
                    ));
                }
                (SocketOwner::Absent | SocketOwner::Stale, SocketOwner::Absent | SocketOwner::Stale) => {
                    return Err(format!(
                        "未检测到正在运行的官方飞牛音乐 ({})，请先在应用中心启动「飞牛音乐」",
                        self.target_sock.display()
                    ));
                }
                _ => {}
            }

            if let Some(parent) = self.target_sock.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let listener = tokio::net::UnixListener::bind(&self.target_sock).map_err(|e| {
                // 绑定失败时立即尝试回滚恢复官方 Socket
                let _ = self.restore();
                format!("绑定 {} 失败: {e}", self.target_sock.display())
            })?;

            // 赋予 0666 权限，确保飞牛官方 Nginx worker 进程可正常读写该 Socket
            let _ = std::fs::set_permissions(
                &self.target_sock,
                std::fs::Permissions::from_mode(0o666),
            );
            log::info!("已成功接管飞牛音乐入口: {}", self.target_sock.display());
            Ok(listener)
        }

        /// 停止代理时无损还原官方 `/var/run/trim_music.socket`。
        pub fn restore(&self) -> Result<(), String> {
            let target_owner = inspect_socket_owner(&self.target_sock)?;
            let upstream_owner = inspect_socket_owner(&self.upstream_sock)?;

            // 若 target 已是官方 trim-music，只需清理陈旧的 upstream
            if target_owner == SocketOwner::OfficialTrimMusic {
                if upstream_owner == SocketOwner::Stale {
                    let _ = std::fs::remove_file(&self.upstream_sock);
                }
                return Ok(());
            }

            if upstream_owner == SocketOwner::OfficialTrimMusic {
                if matches!(
                    target_owner,
                    SocketOwner::Stale | SocketOwner::OurProxy
                ) {
                    let _ = std::fs::remove_file(&self.target_sock);
                }
                if !self.target_sock.exists() {
                    atomic_rename_no_replace(&self.upstream_sock, &self.target_sock)?;
                    log::info!(
                        "已无损还原官方飞牛音乐入口: {}",
                        self.target_sock.display()
                    );
                }
            } else if matches!(target_owner, SocketOwner::Stale | SocketOwner::OurProxy) {
                let _ = std::fs::remove_file(&self.target_sock);
            }
            Ok(())
        }
    }
}

#[cfg(not(unix))]
impl SocketTakeover {
    pub fn restore(&self) -> Result<(), String> {
        Ok(())
    }
}
