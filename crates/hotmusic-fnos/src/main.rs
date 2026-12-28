//! `hotmusic-fnos` — 基于 HotDownloader 核心的纯 Rust 飞牛音乐 (fnOS) 原生高音质扩展服务。
//!
//! 单进程同时承担两项职责：
//! 1. 接管 `/var/run/trim_music.socket`（上游转发 `/var/run/trim_music_upstream.socket`），
//!    让官方飞牛音乐 Web / App 直接搜索播放酷我/QQ/网易/酷狗在线音乐，并在点击下载/收藏时按设定默认最高音质解密 `.mflac` 落盘。
//! 2. 监听飞牛桌面网关 Socket (`<app_dir>/hotmusic-fnos.sock`)，提供可视化设置页。

use std::path::PathBuf;
#[cfg(unix)]
use std::collections::HashSet;
#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;

use hotmusic_fnos::admin_api::handle_admin_request;
use hotmusic_fnos::fnmusic_proxy::handle_proxy_request;
use hotmusic_fnos::runtime::AppRuntime;
use hotmusic_fnos::takeover::SocketTakeover;
use hotmusic_fnos::upstream::{UpstreamClient, UpstreamEndpoint};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

struct SimpleLogger;

impl log::Log for SimpleLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!(
                "[hotmusic-fnos][{}][{}] {}",
                record.level(),
                record.target(),
                record.args()
            );
        }
    }

    fn flush(&self) {}
}

static LOGGER: SimpleLogger = SimpleLogger;

fn init_logger() {
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Info);
}

#[derive(Debug)]
#[allow(dead_code)]
struct CliOptions {
    command: String,
    data_dir: PathBuf,
    target_sock: PathBuf,
    upstream_sock: String,
    gateway_socks: Vec<PathBuf>,
    http_admin: Option<String>,
    http_proxy: Option<String>,
    skip_takeover: bool,
}

impl CliOptions {
    fn parse() -> Self {
        let mut args = std::env::args().skip(1);
        let mut command = "serve".to_string();
        let mut data_dir = std::env::var("HOTMUSIC_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("./data"));
        let mut target_sock = std::env::var("HOTMUSIC_TARGET_SOCK")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/var/run/trim_music.socket"));
        let mut upstream_sock = std::env::var("HOTMUSIC_UPSTREAM_SOCK")
            .unwrap_or_else(|_| "/var/run/trim_music_upstream.socket".to_string());
        let mut gateway_socks = Vec::new();
        let mut http_admin = std::env::var("HOTMUSIC_HTTP_ADMIN").ok();
        let mut http_proxy = std::env::var("HOTMUSIC_HTTP_PROXY").ok();
        let mut skip_takeover = false;

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "serve" | "restore" | "version" => command = arg,
                "--data-dir" => {
                    if let Some(v) = args.next() {
                        data_dir = PathBuf::from(v);
                    }
                }
                "--target-sock" => {
                    if let Some(v) = args.next() {
                        target_sock = PathBuf::from(v);
                    }
                }
                "--upstream-sock" => {
                    if let Some(v) = args.next() {
                        upstream_sock = v;
                    }
                }
                "--gateway-sock" => {
                    if let Some(v) = args.next() {
                        if !v.trim().is_empty() {
                            gateway_socks.push(PathBuf::from(v));
                        }
                    }
                }
                "--http-admin" => {
                    if let Some(v) = args.next() {
                        http_admin = Some(v);
                    }
                }
                "--http-proxy" => {
                    if let Some(v) = args.next() {
                        http_proxy = Some(v);
                    }
                }
                "--skip-takeover" => {
                    skip_takeover = true;
                }
                _ => {}
            }
        }

        if gateway_socks.is_empty() {
            if let Ok(env_gw) = std::env::var("HOTMUSIC_GATEWAY_SOCK") {
                if !env_gw.trim().is_empty() {
                    gateway_socks.push(PathBuf::from(env_gw));
                }
            }
        }

        Self {
            command,
            data_dir,
            target_sock,
            upstream_sock,
            gateway_socks,
            http_admin,
            http_proxy,
            skip_takeover,
        }
    }
}

#[cfg(unix)]
fn try_bind_gateway_socket(
    gw_path: &PathBuf,
    is_primary: bool,
    runtime: &Arc<AppRuntime>,
    bound_keys: &Arc<Mutex<HashSet<(PathBuf, OsString)>>>,
    cleanup_paths: &Arc<Mutex<Vec<PathBuf>>>,
) -> Result<bool, String> {
    let Some(parent) = gw_path.parent() else {
        return Err(format!("无效网关 Socket 路径: {}", gw_path.display()));
    };
    let Some(file_name) = gw_path.file_name().map(|n| n.to_os_string()) else {
        return Err(format!("无效网关 Socket 文件名: {}", gw_path.display()));
    };

    if is_primary {
        let _ = std::fs::create_dir_all(parent);
    } else if !parent.is_dir() {
        // 辅助兼容路径父目录（如开机早期的 `/var/apps/hotmusic-fnos`）尚未由应用中心创建时不主动建空目录
        return Ok(false);
    }

    let canon_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let key = (canon_parent, file_name);
    {
        let guard = bound_keys.lock().unwrap();
        if guard.contains(&key) {
            return Ok(true);
        }
    }

    let _ = std::fs::remove_file(gw_path);
    let listener = tokio::net::UnixListener::bind(gw_path)
        .map_err(|e| format!("绑定桌面网关 Socket ({}) 失败: {e}", gw_path.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(gw_path, std::fs::Permissions::from_mode(0o666));
    }
    log::info!("飞牛桌面设置页网关已就绪: {}", gw_path.display());

    bound_keys.lock().unwrap().insert(key);
    cleanup_paths.lock().unwrap().push(gw_path.clone());

    let rt = runtime.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let rt_conn = rt.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req| handle_admin_request(req, rt_conn.clone()));
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, svc)
                            .await;
                    });
                }
                Err(e) => log::warn!("网关 Socket 接收连接异常: {e}"),
            }
        }
    });
    Ok(true)
}

#[tokio::main]
async fn main() {
    init_logger();
    let opts = CliOptions::parse();

    if opts.command == "version" {
        println!("hotmusic-fnos {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let takeover = SocketTakeover::new(
        opts.target_sock.clone(),
        PathBuf::from(&opts.upstream_sock),
    );

    if opts.command == "restore" {
        match takeover.restore() {
            Ok(()) => {
                log::info!("官方飞牛音乐 Socket 状态已还原");
                return;
            }
            Err(e) => {
                log::error!("还原官方 Socket 失败: {e}");
                std::process::exit(1);
            }
        }
    }

    let upstream = Arc::new(UpstreamClient::new(Some(UpstreamEndpoint::parse(
        &opts.upstream_sock,
    ))));
    let runtime = match AppRuntime::start(opts.data_dir.clone(), upstream) {
        Ok(rt) => rt,
        Err(e) => {
            log::error!("初始化 HotMusic 运行时失败: {e}");
            std::process::exit(1);
        }
    };

    // 1. 启动飞牛桌面管理网关真实 Unix Socket（主路径 `${TRIM_APPDEST}/hotmusic-fnos.sock` + 可选 `/var/apps/...` 双路径直绑，无需软链接）
    #[cfg(unix)]
    let gateway_cleanup_paths = {
        let bound_keys: Arc<Mutex<HashSet<(PathBuf, OsString)>>> =
            Arc::new(Mutex::new(HashSet::new()));
        let cleanup_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        for (idx, gw_path) in opts.gateway_socks.iter().cloned().enumerate() {
            let is_primary = idx == 0;
            match try_bind_gateway_socket(
                &gw_path,
                is_primary,
                &runtime,
                &bound_keys,
                &cleanup_paths,
            ) {
                Ok(true) => {}
                Ok(false) => {
                    let rt_bg = runtime.clone();
                    let keys_bg = bound_keys.clone();
                    let clean_bg = cleanup_paths.clone();
                    tokio::spawn(async move {
                        for _ in 0..30 {
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            match try_bind_gateway_socket(
                                &gw_path,
                                false,
                                &rt_bg,
                                &keys_bg,
                                &clean_bg,
                            ) {
                                Ok(true) => break,
                                Ok(false) => continue,
                                Err(e) => {
                                    log::warn!("辅助网关 Socket 延迟绑定跳过: {e}");
                                    break;
                                }
                            }
                        }
                    });
                }
                Err(e) if is_primary => {
                    log::error!("{e}");
                    std::process::exit(1);
                }
                Err(e) => {
                    log::warn!("辅助网关 Socket 绑定跳过: {e}");
                }
            }
        }
        cleanup_paths
    };

    // 2. 启动飞牛音乐 `/var/run/trim_music.socket` 接管监听（若官方飞牛音乐尚未启动则重试等待，绝不阻塞桌面设置页打开）
    #[cfg(unix)]
    let did_takeover = if !opts.skip_takeover {
        let rt_takeover = runtime.clone();
        let takeover_bg = takeover.clone();
        tokio::spawn(async move {
            loop {
                match takeover_bg.prepare_and_bind() {
                    Ok(listener) => {
                        rt_takeover.takeover_active.store(true, Ordering::Relaxed);
                        loop {
                            match listener.accept().await {
                                Ok((stream, _)) => {
                                    let rt_conn = rt_takeover.clone();
                                    tokio::spawn(async move {
                                        let io = TokioIo::new(stream);
                                        let svc = service_fn(move |req| {
                                            handle_proxy_request(req, rt_conn.clone())
                                        });
                                        let _ = hyper::server::conn::http1::Builder::new()
                                            .serve_connection(io, svc)
                                            .await;
                                    });
                                }
                                Err(e) => log::warn!("代理 Socket 接收连接异常: {e}"),
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!("暂未完成飞牛音乐 Socket 接管（将在 5 秒后自动重试）: {e}");
                        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    }
                }
            }
        });
        true
    } else {
        false
    };

    // 3. 可选本地 TCP 管理端口与 TCP 代理端口（供本地调试或自动化测试）
    if let Some(addr) = opts.http_admin {
        let listener = TcpListener::bind(&addr)
            .await
            .unwrap_or_else(|e| panic!("绑定管理端口 {addr} 失败: {e}"));
        log::info!("管理页面监听于 http://{addr}");
        let rt = runtime.clone();
        tokio::spawn(async move {
            loop {
                if let Ok((stream, _)) = listener.accept().await {
                    let rt_conn = rt.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc =
                            service_fn(move |req| handle_admin_request(req, rt_conn.clone()));
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        });
    }

    if let Some(addr) = opts.http_proxy {
        let listener = TcpListener::bind(&addr)
            .await
            .unwrap_or_else(|e| panic!("绑定代理端口 {addr} 失败: {e}"));
        log::info!("代理测试端口监听于 http://{addr}");
        let rt = runtime.clone();
        tokio::spawn(async move {
            loop {
                if let Ok((stream, _)) = listener.accept().await {
                    let rt_conn = rt.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc =
                            service_fn(move |req| handle_proxy_request(req, rt_conn.clone()));
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        });
    }

    // 等待退出信号并执行无损还原
    wait_for_shutdown_signal().await;
    log::info!("收到停止信号，正在还原官方飞牛音乐 Socket...");

    #[cfg(unix)]
    {
        if did_takeover {
            if let Err(e) = takeover.restore() {
                log::warn!("退出时还原 Socket 提示: {e}");
            }
        }
        for gw in gateway_cleanup_paths.lock().unwrap().iter() {
            let _ = std::fs::remove_file(gw);
        }
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("监听 SIGTERM 失败");
        let mut sigint = signal(SignalKind::interrupt()).expect("监听 SIGINT 失败");
        tokio::select! {
            _ = sigterm.recv() => {},
            _ = sigint.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
