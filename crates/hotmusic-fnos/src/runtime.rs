//! 核心运行时：组装 `hotdownloader-core` 四大音源查询、临时播放流/解密缓存、正式曲库落盘任务队列与自动扫库。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use futures_util::StreamExt;
use hotdownloader_core::adapters::local::download_file::LocalDownloadFileOpener;
use hotdownloader_core::adapters::local::file_deleter::LocalFileDeleter;
use hotdownloader_core::adapters::local::postprocess::{
    write_audio_metadata, write_local_cover, LocalDownloadPostprocessor,
};
use hotdownloader_core::adapters::local::task_repository::JsonTaskRepository;
use hotdownloader_core::download::config::DownloadConfigProvider;
use hotdownloader_core::download::context::TaskContext;
use umc_qmc::QMCv2Cipher;
use hotdownloader_core::download::engine::{DownloadEngine, DownloadTaskRunner, TaskController};
use hotdownloader_core::download::link::{DownloadLinkProvider, PlatformDownloadLinkProvider};
use hotdownloader_core::download::ports::{
    DownloadPostprocessor, DownloadProgressSink, DownloadWorkerPorts, NoopCompletionNotifier,
    PostprocessRequest,
};
use hotdownloader_core::download::postprocess::{
    lrc_file_name, trim_known_flac_footer, PostprocessAssets,
};
use hotdownloader_core::download::worker::download_task;
use hotdownloader_core::platforms;
use hotdownloader_core::platforms::qqmusic::login::{FileLoginStore, LoginCredentialStore};
use hotdownloader_core::platforms::Platform;
use hotdownloader_core::playback::{self, PlaybackRequest, PlaybackSource};
use hotdownloader_core::task::contract::{
    CreateTaskRequest, CreateTaskResult, DuplicateAction, TaskRecord, TaskStatus,
};
use hotdownloader_core::task::service::TaskService;
use hotdownloader_core::task::state::{TaskEventSink, TaskState};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use crate::config::{FnOsEnvironment, FnOsSettings, PRIMARY_OUTPUT_EXTENSIONS, SUPPORTED_PLATFORMS};
use crate::custom_sources::{sanitize_fallback_safe_error, CustomSourceStore};
use crate::recommend::{
    platform_cn_name, today_date_cn, DailyRecommendBundle, PlaylistAndRecommendStore,
    DOWNLOAD_PLAYLIST_GUID,
};
use crate::registry::{
    entry_from_core_song, make_disguised_guid, now_secs, OnlineTrackEntry, TrackRegistry,
};
use crate::updater::UpdateChecker;
use crate::upstream::UpstreamClient;

const STREAM_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024; // 512 MB 临时试听解密缓存上限
const LYRIC_CACHE_MAX: usize = 512;
const SEARCH_POOL_TTL: Duration = Duration::from_secs(600);
const SEARCH_POOL_MAX_ENTRIES: usize = 64;
const SEARCH_UPSTREAM_BATCH: u32 = 30;
const SEARCH_MAX_DEEP_ROUNDS: u32 = 20;
const SEARCH_MAX_ROUNDS_PER_REQUEST: u32 = 10;

/// 单平台单页原始搜索返回结构（支持注入测试桩以离线验证多页深分页）。
#[derive(Clone, Debug)]
pub struct RawPlatformSearchPage {
    pub songs: Vec<Value>,
    pub has_more: bool,
    pub total: Option<u64>,
}

pub trait OnlineSearchBackend: Send + Sync {
    fn search_page(
        &self,
        platform: String,
        separator: String,
        keyword: String,
        page: u32,
        limit: u32,
        netease_cookie: String,
    ) -> BoxFuture<'static, Result<RawPlatformSearchPage, String>>;
}

pub struct PlatformOnlineSearchBackend;

impl OnlineSearchBackend for PlatformOnlineSearchBackend {
    fn search_page(
        &self,
        platform: String,
        separator: String,
        keyword: String,
        page: u32,
        limit: u32,
        netease_cookie: String,
    ) -> BoxFuture<'static, Result<RawPlatformSearchPage, String>> {
        Box::pin(async move {
            let raw = match platform.as_str() {
                "kuwo" => platforms::kuwo::search::search_songs(&separator, keyword, page, limit).await?,
                "qqmusic" => {
                    platforms::qqmusic::search::search_songs(&separator, keyword, page, limit).await?
                }
                "netease" => {
                    platforms::netease::search::search_songs(
                        &separator,
                        keyword,
                        page,
                        limit,
                        &netease_cookie,
                    )
                    .await?
                }
                "kugou" => {
                    platforms::kugou::search::search_songs(&separator, keyword, page, limit).await?
                }
                "migu" => {
                    platforms::migu::search::search_songs(&separator, keyword, page, limit).await?
                }
                _ => return Err("不支持的平台".to_string()),
            };
            let parsed: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("解析搜索结果 JSON 失败: {e}"))?;
            let songs = parsed["songs"]
                .as_array()
                .or_else(|| parsed.as_array())
                .cloned()
                .unwrap_or_default();
            let has_more = parsed
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| !songs.is_empty() && (songs.len() as u32) >= limit);
            let total = parsed
                .get("total")
                .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                .filter(|&n| n > 0);
            Ok(RawPlatformSearchPage {
                songs,
                has_more,
                total,
            })
        })
    }
}

#[derive(Clone, Debug)]
pub enum OnlineSearchError {
    BadRequest(String),
    Upstream(String),
}

impl OnlineSearchError {
    pub fn message(&self) -> &str {
        match self {
            Self::BadRequest(s) | Self::Upstream(s) => s,
        }
    }
}

/// 在线搜索分页窗口结果（同时服务管理页「在线搜歌」分页与飞牛音乐 `/search/track` 深分页）。
#[derive(Clone, Debug)]
pub struct OnlineSearchWindow {
    pub tracks: Vec<OnlineTrackEntry>,
    pub loaded_total: usize,
    pub has_more: bool,
    pub upstream_total_hint: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SearchPoolKey {
    keyword: String,
    platforms: Vec<String>,
    excluded_extensions: Vec<String>,
    disabled_qualities: Vec<String>,
    min_size_bytes: u64,
    artist_separator: String,
}

struct SourceCursor {
    platform: String,
    next_page: u32,
    exhausted: bool,
    upstream_total: Option<u64>,
}

struct OnlineSearchPool {
    last_accessed: Instant,
    batch_limit: u32,
    items: Vec<OnlineTrackEntry>,
    seen_guids: HashSet<String>,
    raw_seen_guids: HashSet<String>,
    cursors: Vec<SourceCursor>,
    rounds_fetched: u32,
}

/// 监听下载任务状态：当歌曲落盘完成时自动标记 `TrackRegistry` 并延迟 3 秒合并触发飞牛曲库重扫。
pub struct FnOsEvents {
    registry: Arc<TrackRegistry>,
    upstream: Arc<UpstreamClient>,
    scan_scheduled: AtomicBool,
}

impl FnOsEvents {
    pub fn new(registry: Arc<TrackRegistry>, upstream: Arc<UpstreamClient>) -> Arc<Self> {
        Arc::new(Self {
            registry,
            upstream,
            scan_scheduled: AtomicBool::new(false),
        })
    }

    fn schedule_debounced_scan(self: &Arc<Self>) {
        if self
            .scan_scheduled
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let this = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                this.scan_scheduled.store(false, Ordering::SeqCst);
                if let Err(e) = this.upstream.trigger_library_scan().await {
                    log::debug!("自动触发飞牛音乐扫库未确认（可在飞牛音乐内手动刷新）: {e}");
                }
            });
        }
    }
}

impl TaskEventSink for FnOsEvents {
    fn updated(&self, task: TaskRecord) {
        match task.status {
            TaskStatus::Completed => {
                let path = task
                    .file_path
                    .as_deref()
                    .or(task.save_path.as_deref())
                    .unwrap_or("");
                if !path.is_empty() {
                    log::info!(
                        "[落盘完成] {} - {} [{}] -> {}",
                        task.song_title,
                        task.artist,
                        task.quality,
                        path
                    );
                    self.registry
                        .mark_saved_by_identity(&task.platform, &task.song_mid, path);
                }
            }
            TaskStatus::Error => {
                log::warn!(
                    "[落盘失败] {} - {}: {}",
                    task.song_title,
                    task.artist,
                    task.error_msg.as_deref().unwrap_or("未知错误")
                );
            }
            _ => {}
        }
    }

    fn removed(&self, task_id: &str) {
        log::info!("已移除下载任务: {task_id}");
    }
}

struct FnOsProgress {
    tasks: Arc<TaskState>,
    events: Arc<FnOsEvents>,
    env: Arc<FnOsEnvironment>,
    playlists: Arc<PlaylistAndRecommendStore>,
}

impl DownloadProgressSink for FnOsProgress {
    fn paused(&self, task_id: &str, reason: &str) {
        let _ = self.tasks.update(task_id, true, |task| {
            task.status = TaskStatus::Paused;
            task.error_msg = Some(reason.into());
            task.speed = None;
        });
    }

    fn progress(&self, task_id: &str, downloaded: u64, total: u64, speed: u64) {
        self.tasks.progress(task_id, downloaded, total, speed);
    }

    fn file_complete(&self, task_id: &str) {
        self.tasks.file_complete(task_id);
    }

    fn completed(&self, task_id: &str, final_path: &str, _saf_folder_uri: Option<String>) {
        self.tasks.completed(task_id, final_path);
        self.events.schedule_debounced_scan();
        if self.env.get().clear_after_download {
            if let Some(task) = self.tasks.get(task_id) {
                let guid = make_disguised_guid(&task.platform, &task.song_mid);
                self.playlists.remove_tracks_from_playlist(
                    DOWNLOAD_PLAYLIST_GUID,
                    std::slice::from_ref(&guid),
                );
            }
            let tasks_bg = self.tasks.clone();
            let env_bg = self.env.clone();
            let tid = task_id.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if env_bg.get().clear_after_download {
                    if let Some(t) = tasks_bg.get(&tid) {
                        if t.status == TaskStatus::Completed {
                            let _ = tasks_bg.remove(&tid);
                        }
                    }
                }
            });
        }
    }

    fn error(&self, task_id: &str, message: &str) {
        self.tasks.failed(task_id, message, None);
    }

    fn link_expired(&self, task_id: &str, current_offset: u64) {
        self.tasks.failed(task_id, "链接过期", Some(current_offset));
    }

    fn metadata_error(&self, task_id: &str, message: &str) {
        log::warn!("任务 {task_id} 写入音频标签警告: {message}");
    }
}

/// 融合「原生直连解密（含酷我免登录母带 + 已登录会员平台）」与「自定义音源（洛雪 JS / 第三方 HTTP API）」的复合取链器。
pub struct CompositeLinkProvider {
    native: Arc<PlatformDownloadLinkProvider>,
    native_qq_queue: Arc<hotdownloader_core::download::queue::QueueControl>,
    custom_sources: Arc<CustomSourceStore>,
    registry: Arc<TrackRegistry>,
    env: Arc<FnOsEnvironment>,
    qq_store: Arc<FileLoginStore>,
    netease_store: Arc<platforms::netease::login::Store>,
    kugou_store: Arc<platforms::kugou::login::Store>,
}

impl CompositeLinkProvider {
    fn is_native_ready(&self, platform: Platform) -> bool {
        match platform {
            Platform::Kuwo => true,
            Platform::QqMusic => self
                .qq_store
                .load()
                .map(|v| {
                    !v["loginUin"].as_str().unwrap_or("").trim().is_empty()
                        && !v["authst"].as_str().unwrap_or("").trim().is_empty()
                })
                .unwrap_or(false),
            Platform::Netease => self
                .netease_store
                .cookie()
                .map(|c| c.contains("MUSIC_U="))
                .unwrap_or(false),
            Platform::Kugou => self
                .kugou_store
                .request_params()
                .map(|v| {
                    let uid = v["userid"]
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| v["userid"].as_u64().map(|n| n.to_string()))
                        .unwrap_or_default();
                    let tok = v["token"].as_str().unwrap_or("");
                    !uid.is_empty() && uid != "0" && !tok.is_empty()
                })
                .unwrap_or(false),
            Platform::Migu => false,
        }
    }

    async fn fetch_native(
        &self,
        platform: Platform,
        song_mid: &str,
        filename: &str,
    ) -> Result<(String, String), String> {
        if platform == Platform::QqMusic {
            self.native_qq_queue
                .fetch(song_mid, || self.native.fetch(platform, song_mid, filename))
                .await
        } else {
            self.native.fetch(platform, song_mid, filename).await
        }
    }
}

impl DownloadLinkProvider for CompositeLinkProvider {
    fn fetch<'a>(
        &'a self,
        platform: Platform,
        song_mid: &'a str,
        filename: &'a str,
    ) -> BoxFuture<'a, Result<(String, String), String>> {
        Box::pin(async move {
            let plat_str = match platform {
                Platform::Kuwo => "kuwo",
                Platform::QqMusic => "qqmusic",
                Platform::Netease => "netease",
                Platform::Kugou => "kugou",
                Platform::Migu => "migu",
            };
            let has_custom = self.custom_sources.has_enabled_source_for_platform(plat_str);
            if !has_custom {
                return self.fetch_native(platform, song_mid, filename).await;
            }

            let guid = make_disguised_guid(plat_str, song_mid);
            let hint = self.registry.get(&guid);
            let native_ready = self.is_native_ready(platform);
            let custom_first = self.env.get().custom_source_priority == "custom_first";

            // 1. 该平台未登录官方账号（如通过洛雪/第三方音源免登录解锁的 QQ / 网易云 / 酷狗 / 咪咕）
            if !native_ready {
                return match self
                    .custom_sources
                    .resolve_music_url(platform, song_mid, filename, hint.as_ref())
                    .await
                {
                    Ok(link) => Ok(link),
                    Err(custom_err) => {
                        // 当自定义音源在有损 MP3 档位（320k / 128k）也失败时，尝试原生免登录直连兜底
                        // （如网易云 fee=0/fee=8 歌曲免登录即可官方获取完整 320k/128k MP3，酷狗/咪咕基础档同理）
                        let is_mp3_fallback = filename.contains("128")
                            || filename.contains("320")
                            || filename.ends_with("_standard.mp3")
                            || filename.ends_with("_exhigh.mp3");
                        if is_mp3_fallback {
                            if let Ok((url, key)) = self.fetch_native(platform, song_mid, filename).await {
                                if !url.contains("music.163.com/song/media/outer/url")
                                    && !url.contains("music.163.com/404")
                                {
                                    return Ok((url, key));
                                }
                            }
                        }
                        Err(sanitize_fallback_safe_error(&custom_err))
                    }
                };
            }

            // 2. 该平台同时具备原生直连能力与自定义音源：按用户配置的优先级调用并双向互补回退
            if custom_first {
                match self
                    .custom_sources
                    .resolve_music_url(platform, song_mid, filename, hint.as_ref())
                    .await
                {
                    Ok(link) => Ok(link),
                    Err(custom_err) => match self.fetch_native(platform, song_mid, filename).await {
                        Ok(link) => Ok(link),
                        Err(native_err) => Err(sanitize_fallback_safe_error(&format!(
                            "{custom_err}；原生回退: {native_err}"
                        ))),
                    },
                }
            } else {
                match self.fetch_native(platform, song_mid, filename).await {
                    Ok(link) => Ok(link),
                    Err(native_err) => match self
                        .custom_sources
                        .resolve_music_url(platform, song_mid, filename, hint.as_ref())
                        .await
                    {
                        Ok(link) => Ok(link),
                        Err(custom_err) => Err(sanitize_fallback_safe_error(&format!(
                            "{native_err}；自定义音源: {custom_err}"
                        ))),
                    },
                }
            }
        })
    }
}

struct FnOsPostprocessor {
    custom_sources: Arc<CustomSourceStore>,
    registry: Arc<TrackRegistry>,
    http_client: reqwest::Client,
}

impl DownloadPostprocessor for FnOsPostprocessor {
    fn process<'a>(
        &'a self,
        request: PostprocessRequest<'a>,
        progress_sink: &'a dyn DownloadProgressSink,
    ) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async move {
            let local = LocalDownloadPostprocessor;
            let primary_req = PostprocessRequest {
                context: request.context,
                audio_path: request.audio_path,
                is_saf: request.is_saf,
                saf_file_uri: request.saf_file_uri,
                saf_folder_uri: request.saf_folder_uri,
                config: request.config,
            };
            match local.process(primary_req, progress_sink).await {
                Ok(paths) => Ok(paths),
                Err(err) => {
                    let is_asset_fetch_err = err.starts_with("获取歌词失败")
                        || err.starts_with("获取封面")
                        || err == "歌曲未提供封面地址，无法保存封面";
                    if !is_asset_fetch_err {
                        return Err(err);
                    }

                    progress_sink.metadata_error(
                        &request.context.task_id,
                        &format!("官方歌词/封面拉取受限，已切换自定义音源与基础标签兜底: {err}"),
                    );

                    let plat_str = match request.context.platform {
                        Platform::Kuwo => "kuwo",
                        Platform::QqMusic => "qqmusic",
                        Platform::Netease => "netease",
                        Platform::Kugou => "kugou",
                        Platform::Migu => "migu",
                    };
                    let guid = make_disguised_guid(plat_str, &request.context.song_mid);
                    let hint = self.registry.get(&guid);

                    let mut assets = PostprocessAssets::default();

                    if request.config.write_metadata || request.config.download_lrc {
                        let mut lrc_text = String::new();
                        if let Some(entry) = hint.as_ref() {
                            if let Some(custom_lrc) =
                                self.custom_sources.resolve_lyric_fallback(entry).await
                            {
                                lrc_text = custom_lrc;
                            }
                        }
                        if !lrc_text.trim().is_empty() {
                            if request.config.write_metadata {
                                assets.embedded_lyrics = Some(lrc_text.clone());
                            }
                            if request.config.download_lrc {
                                assets.sidecar_lyrics = Some(lrc_text);
                            }
                        } else if request.config.download_lrc {
                            assets.sidecar_lyrics = Some("[00:00.00]暂无歌词\n".into());
                        }
                    }

                    let needs_cover =
                        request.config.write_metadata || request.config.download_cover;
                    if needs_cover {
                        let mut cover_url = request.context.song_info.cover_url.clone();
                        if cover_url.is_empty() {
                            if let Some(entry) = hint.as_ref() {
                                if let Some(u) =
                                    self.custom_sources.resolve_pic_fallback(entry).await
                                {
                                    cover_url = u;
                                }
                            }
                        }
                        if !cover_url.is_empty() {
                            if let Ok(Ok(resp)) = tokio::time::timeout(
                                Duration::from_secs(8),
                                self.http_client.get(&cover_url).send(),
                            )
                            .await
                            {
                                if resp.status().is_success() {
                                    if let Ok(bytes) = resp.bytes().await {
                                        if hotdownloader_core::download::postprocess::cover_file_name(
                                            request.audio_path,
                                            &bytes,
                                        )
                                        .is_some()
                                        {
                                            assets.cover_bytes = Some(bytes.to_vec());
                                        }
                                    }
                                }
                            }
                        }
                    }

                    let mut paths = Vec::new();
                    if request.config.write_metadata {
                        write_audio_metadata(
                            std::path::Path::new(request.audio_path),
                            request.context,
                            &assets,
                        )?;
                    }
                    if request.config.download_cover {
                        if let Some(bytes) = assets.cover_bytes.as_deref() {
                            if let Some(saved) = write_local_cover(request.audio_path, bytes) {
                                paths.push(saved);
                            }
                        }
                    }
                    if let Some(lyrics) = assets.sidecar_lyrics.as_deref() {
                        let parent = std::path::Path::new(request.audio_path)
                            .parent()
                            .unwrap_or_else(|| std::path::Path::new("."));
                        let lrc_path = parent.join(lrc_file_name(request.audio_path));
                        if std::fs::write(&lrc_path, lyrics.as_bytes()).is_ok() {
                            paths.push(lrc_path.to_string_lossy().to_string());
                        }
                    }
                    trim_known_flac_footer(request.audio_path, || {
                        std::fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(request.audio_path)
                    })?;
                    Ok(paths)
                }
            }
        })
    }
}

struct FnOsRunner {
    env: Arc<FnOsEnvironment>,
    links: Arc<CompositeLinkProvider>,
    progress: Arc<FnOsProgress>,
    http_client: reqwest::Client,
}

impl DownloadTaskRunner for FnOsRunner {
    fn run(&self, context: TaskContext, controller: TaskController) -> BoxFuture<'static, bool> {
        let config = self.env.current();
        let links = self.links.clone();
        let progress = self.progress.clone();
        let env = self.env.clone();
        let http_client = self.http_client.clone();
        Box::pin(async move {
            let fallback = hotdownloader_core::download::fallback::TaskQualityFallback::new(
                &progress.tasks,
                env.as_ref(),
            );
            let opener = LocalDownloadFileOpener;
            let deleter = LocalFileDeleter;
            let postprocessor = FnOsPostprocessor {
                custom_sources: links.custom_sources.clone(),
                registry: links.registry.clone(),
                http_client,
            };
            download_task(
                context,
                controller,
                config,
                DownloadWorkerPorts {
                    quality_fallback: Some(&fallback),
                    link_provider: links.as_ref(),
                    progress_sink: progress.as_ref(),
                    file_opener: &opener,
                    file_deleter: &deleter,
                    postprocessor: &postprocessor,
                },
            )
            .await
        })
    }

    fn report_error(&self, task_id: &str, message: &str) {
        self.progress.error(task_id, message);
    }
}

/// 飞牛客户端点击「下载」时的下载会话映射。
#[derive(Clone, Debug)]
pub struct ClientDownloadJob {
    pub download_id: String,
    pub guid: String,
    pub task_id: String,
    pub created_at: Instant,
}

pub struct AppRuntime {
    pub data_dir: PathBuf,
    pub stream_cache_dir: PathBuf,
    pub env: Arc<FnOsEnvironment>,
    pub registry: Arc<TrackRegistry>,
    pub playlists: Arc<PlaylistAndRecommendStore>,
    pub upstream: Arc<UpstreamClient>,
    pub tasks: Arc<TaskState>,
    pub engine: DownloadEngine,
    pub links: Arc<CompositeLinkProvider>,
    pub custom_sources: Arc<CustomSourceStore>,
    pub updater: Arc<UpdateChecker>,
    pub qq_store: Arc<FileLoginStore>,
    pub netease_store: Arc<platforms::netease::login::Store>,
    pub kugou_store: Arc<platforms::kugou::login::Store>,
    pub http_client: reqwest::Client,
    lyric_cache: RwLock<HashMap<String, (Instant, String)>>,
    cover_bytes_cache: RwLock<HashMap<String, (Instant, String, bytes::Bytes)>>,
    playback_url_cache: RwLock<HashMap<String, (Instant, PlaybackSource)>>,
    search_backend: RwLock<Arc<dyn OnlineSearchBackend>>,
    search_pools: Mutex<HashMap<SearchPoolKey, Arc<tokio::sync::Mutex<OnlineSearchPool>>>>,
    temp_decrypt_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    client_downloads: RwLock<HashMap<String, ClientDownloadJob>>,
    pub takeover_active: AtomicBool,
}

impl AppRuntime {
    pub fn start(data_dir: PathBuf, upstream: Arc<UpstreamClient>) -> Result<Arc<Self>, String> {
        std::fs::create_dir_all(&data_dir)
            .map_err(|e| format!("创建数据目录失败 ({}): {e}", data_dir.display()))?;
        let stream_cache_dir = data_dir.join("stream-cache");
        std::fs::create_dir_all(&stream_cache_dir)
            .map_err(|e| format!("创建临时流缓存目录失败: {e}"))?;

        let env = Arc::new(FnOsEnvironment::load(&data_dir)?);
        let registry = Arc::new(TrackRegistry::load(&data_dir));
        let playlists = Arc::new(PlaylistAndRecommendStore::load(&data_dir));
        let events = FnOsEvents::new(registry.clone(), upstream.clone());
        let tasks_path = data_dir.join("tasks.json");
        let repo = Arc::new(JsonTaskRepository::new(tasks_path.clone()));
        let tasks = match TaskState::load(repo.clone(), events.clone()) {
            Ok(ts) => Arc::new(ts),
            Err(e) => {
                log::warn!("任务记录文件异常 ({e})，已自动备份至 tasks.json.bak 并重置队列");
                let bak = data_dir.join("tasks.json.bak");
                let _ = std::fs::remove_file(&bak);
                let _ = std::fs::rename(&tasks_path, &bak);
                Arc::new(TaskState::load(repo, events.clone())?)
            }
        };

        let qq_cred_path = data_dir.join("qq-credentials.json");
        let qq_store = Arc::new(FileLoginStore::new(qq_cred_path.clone()));
        let netease_store = Arc::new(platforms::netease::login::Store::new(
            data_dir.join("netease-credentials.json"),
        ));
        let kugou_store = Arc::new(platforms::kugou::login::Store::new(
            data_dir.join("kugou-credentials.json"),
        ));

        let http_client = reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(45))
            .build()
            .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))?;

        let custom_sources = CustomSourceStore::load(&data_dir, http_client.clone());
        let updater = Arc::new(UpdateChecker::from_env());

        let queue = Arc::new(hotdownloader_core::download::queue::QueueControl::default());
        let native_links = Arc::new(
            PlatformDownloadLinkProvider::from_credentials_file(qq_cred_path)
                .with_netease_store(netease_store.clone())
                .with_kugou_store(kugou_store.clone()),
        );
        let links = Arc::new(CompositeLinkProvider {
            native: native_links,
            native_qq_queue: queue.clone(),
            custom_sources: custom_sources.clone(),
            registry: registry.clone(),
            env: env.clone(),
            qq_store: qq_store.clone(),
            netease_store: netease_store.clone(),
            kugou_store: kugou_store.clone(),
        });

        let progress = Arc::new(FnOsProgress {
            tasks: tasks.clone(),
            events,
            env: env.clone(),
            playlists: playlists.clone(),
        });
        let runner = Arc::new(FnOsRunner {
            env: env.clone(),
            links: links.clone(),
            progress,
            http_client: http_client.clone(),
        });
        let engine = DownloadEngine::new(
            runner,
            Arc::new(LocalFileDeleter),
            Arc::new(NoopCompletionNotifier),
        )
        .with_queue_control(queue);
        engine.set_concurrency(env.get().max_concurrent);

        let engine_bg = engine.clone();
        tokio::spawn(async move {
            engine_bg.run_scheduler().await;
        });

        let rt = Arc::new(Self {
            data_dir,
            stream_cache_dir,
            env,
            registry,
            playlists,
            upstream,
            tasks,
            engine,
            links,
            custom_sources,
            updater,
            qq_store,
            netease_store,
            kugou_store,
            http_client,
            lyric_cache: RwLock::new(HashMap::new()),
            cover_bytes_cache: RwLock::new(HashMap::new()),
            playback_url_cache: RwLock::new(HashMap::new()),
            search_backend: RwLock::new(Arc::new(PlatformOnlineSearchBackend)),
            search_pools: Mutex::new(HashMap::new()),
            temp_decrypt_locks: Mutex::new(HashMap::new()),
            client_downloads: RwLock::new(HashMap::new()),
            takeover_active: AtomicBool::new(false),
        });
        let synced = rt.sync_settings_with_auth();
        if synced.clear_after_download {
            rt.prune_finished_records_sync();
        }
        Ok(rt)
    }

    /// 判断指定平台是否可用于搜索与播放下载（酷我默认可用、或已完成官方登录认证、或已被启用的自定义音源覆盖）。
    pub fn is_platform_search_available(&self, platform: &str) -> bool {
        platform == "kuwo"
            || self.is_platform_logged_in_fast(platform)
            || self.custom_sources.has_enabled_source_for_platform(platform)
    }

    /// 自定义音源变更后同步刷新启用音源列表与试听/搜索缓存。
    pub fn on_custom_sources_changed(&self) -> FnOsSettings {
        self.playback_url_cache.write().unwrap().clear();
        self.clear_search_pools();
        self.sync_settings_with_auth()
    }

    /// 平台登录或退出认证后同步刷新搜索池、试听直链缓存、每日推荐缓存与已启用音源列表，
    /// 确保新解锁的会员无损音质立即生效，无需等待旧游客缓存过期。
    pub fn on_auth_changed(&self) -> FnOsSettings {
        self.playback_url_cache.write().unwrap().clear();
        self.clear_search_pools();
        self.playlists.clear_cached_daily();
        self.sync_settings_with_auth()
    }

    /// 根据当前平台认证状态与自定义音源覆盖同步修正配置：
    /// - 搜索音源默认酷我，其他平台既未认证登录也无启用自定义音源覆盖时自动从已启用列表中移除；
    /// - 每日推荐仅允许已认证登录的网易云 / QQ音乐 / 酷狗，未认证时重置为空。
    pub fn sync_settings_with_auth(&self) -> FnOsSettings {
        let cur = self.env.get();
        let mut next = cur.clone();

        next.enabled_platforms.retain(|p| {
            SUPPORTED_PLATFORMS.contains(&p.as_str()) && self.is_platform_search_available(p)
        });
        if next.enabled_platforms.is_empty() {
            next.enabled_platforms = vec!["kuwo".to_string()];
        }

        let valid_daily = matches!(
            next.daily_recommend_platform.as_str(),
            "netease" | "qqmusic" | "kugou"
        ) && self.is_platform_logged_in_fast(&next.daily_recommend_platform);
        if !valid_daily {
            next.daily_recommend_platform.clear();
        }

        if next.enabled_platforms != cur.enabled_platforms
            || next.daily_recommend_platform != cur.daily_recommend_platform
        {
            if cur.daily_recommend_platform != next.daily_recommend_platform {
                self.playlists.clear_cached_daily();
            }
            if let Ok(saved) = self.env.persist_sanitized(next.clone()) {
                return saved;
            }
        }
        next
    }

    pub fn update_settings(&self, mut next: FnOsSettings) -> Result<FnOsSettings, String> {
        // 1. 校验音源配置：选几个搜几个，非酷我平台必须先完成认证登录
        next.enabled_platforms
            .retain(|p| SUPPORTED_PLATFORMS.contains(&p.as_str()));
        let mut dedup = Vec::new();
        for p in &next.enabled_platforms {
            if !dedup.contains(p) {
                dedup.push(p.clone());
            }
        }
        if dedup.is_empty() {
            return Err("请至少勾选 1 个搜索音源".into());
        }
        for p in &dedup {
            if !self.is_platform_search_available(p) {
                return Err(format!(
                    "{}尚未认证登录且无可用自定义音源，请先在「音源认证」登录或在「自定义音源」导入对应音源后再启用",
                    platform_cn_name(p)
                ));
            }
        }
        next.enabled_platforms = dedup;

        // 2. 校验每日推荐：只能选网易云、QQ音乐、酷狗三家，且必须已认证登录
        next.daily_recommend_platform = next.daily_recommend_platform.trim().to_string();
        if !next.daily_recommend_platform.is_empty() {
            if !matches!(
                next.daily_recommend_platform.as_str(),
                "netease" | "qqmusic" | "kugou"
            ) {
                return Err("每日推荐仅支持网易云音乐、QQ 音乐、酷狗音乐三家平台".into());
            }
            if !self.is_platform_logged_in_fast(&next.daily_recommend_platform) {
                return Err(format!(
                    "{}尚未认证登录，请先在「音源认证」中登录后再选择",
                    platform_cn_name(&next.daily_recommend_platform)
                ));
            }
        }

        // 3. 校验排除后缀：至少保留 1 种可落盘的主输出音频后缀
        let norm_exts: Vec<String> = next
            .excluded_extensions
            .iter()
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .collect();
        let has_playable_ext = PRIMARY_OUTPUT_EXTENSIONS
            .iter()
            .any(|ext| !norm_exts.iter().any(|x| x == ext));
        if !has_playable_ext {
            return Err("不能排除全部音频后缀，请至少保留 1 种可下载格式（如 .flac 或 .mp3）".into());
        }

        let prev = self.env.get();
        let saved = self.env.update(next)?;
        self.engine.set_concurrency(saved.max_concurrent);
        if prev.enabled_platforms != saved.enabled_platforms
            || prev.excluded_extensions != saved.excluded_extensions
            || prev.disabled_qualities != saved.disabled_qualities
            || prev.quality_downgrade_order != saved.quality_downgrade_order
            || prev.search_size_filter_enabled != saved.search_size_filter_enabled
            || prev.effective_search_min_size_bytes() != saved.effective_search_min_size_bytes()
            || prev.search_limit_per_platform != saved.search_limit_per_platform
            || prev.artist_separator != saved.artist_separator
        {
            self.clear_search_pools();
        }
        if prev.daily_recommend_platform != saved.daily_recommend_platform {
            self.playlists.clear_cached_daily();
        }
        if saved.clear_after_download {
            self.prune_finished_records_sync();
        }
        Ok(saved)
    }

    /// 同步清理已完成下载任务记录及飞牛「⬇ 下载无损到曲库」歌单内的非活跃记录。
    pub fn prune_finished_records_sync(&self) -> (usize, usize) {
        let all_tasks = self.tasks.list();
        let completed_ids: Vec<String> = all_tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Completed)
            .map(|t| t.id.clone())
            .collect();
        let removed_tasks = self.tasks.remove_many(&completed_ids).unwrap_or(0);

        let active_guids: HashSet<String> = self
            .tasks
            .list()
            .into_iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TaskStatus::Waiting
                        | TaskStatus::Downloading
                        | TaskStatus::Processing
                        | TaskStatus::Paused
                )
            })
            .map(|t| make_disguised_guid(&t.platform, &t.song_mid))
            .collect();

        let removed_feiniu = self.playlists.clear_download_playlist_except(&active_guids);
        self.client_downloads
            .write()
            .unwrap()
            .retain(|_, job| active_guids.contains(&job.guid));
        (removed_tasks, removed_feiniu)
    }

    /// 手动一键清空全部已完成/失败/中断下载记录，并同步清空飞牛「⬇ 下载无损到曲库」歌单记录。
    pub async fn clear_all_finished_records(&self) -> Result<(usize, usize), String> {
        let service = TaskService::new(&self.tasks, &self.engine, self.env.as_ref());
        let ids: Vec<String> = self
            .tasks
            .list()
            .into_iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TaskStatus::Completed | TaskStatus::Error | TaskStatus::Interrupted
                )
            })
            .map(|t| t.id)
            .collect();
        let removed_tasks = if ids.is_empty() {
            0
        } else {
            service.remove_tasks(ids, false).await?.succeeded
        };

        let active_guids: HashSet<String> = self
            .tasks
            .list()
            .into_iter()
            .filter(|t| {
                matches!(
                    t.status,
                    TaskStatus::Waiting
                        | TaskStatus::Downloading
                        | TaskStatus::Processing
                        | TaskStatus::Paused
                )
            })
            .map(|t| make_disguised_guid(&t.platform, &t.song_mid))
            .collect();

        let removed_feiniu = self.playlists.clear_download_playlist_except(&active_guids);
        self.client_downloads
            .write()
            .unwrap()
            .retain(|_, job| active_guids.contains(&job.guid));
        Ok((removed_tasks, removed_feiniu))
    }

    /// 快速检测本地已保存凭据中指定平台是否处于已登录态。
    pub fn is_platform_logged_in_fast(&self, platform: &str) -> bool {
        match platform {
            "netease" => self
                .netease_store
                .cookie()
                .map(|c| c.contains("MUSIC_U="))
                .unwrap_or(false),
            "qqmusic" => self
                .qq_store
                .load()
                .map(|v| {
                    !v["loginUin"].as_str().unwrap_or("").trim().is_empty()
                        && !v["authst"].as_str().unwrap_or("").trim().is_empty()
                })
                .unwrap_or(false),
            "kugou" => self
                .kugou_store
                .request_params()
                .map(|v| {
                    let uid = v["userid"]
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| v["userid"].as_u64().map(|n| n.to_string()))
                        .unwrap_or_default();
                    let tok = v["token"].as_str().unwrap_or("");
                    !uid.is_empty() && uid != "0" && !tok.is_empty()
                })
                .unwrap_or(false),
            "kuwo" => true,
            _ => false,
        }
    }

    /// 返回当前实际生效的搜索音源列表（选几个搜几个，支持酷我、已认证平台以及被自定义音源解锁的平台）。
    pub fn effective_search_platforms(&self) -> Vec<String> {
        let settings = self.env.get();
        let list: Vec<String> = settings
            .enabled_platforms
            .into_iter()
            .filter(|p| self.is_platform_search_available(p))
            .collect();
        if list.is_empty() {
            vec!["kuwo".to_string()]
        } else {
            list
        }
    }

    /// 返回当前已启用且完成认证登录的「每日推荐」平台（仅限 netease / qqmusic / kugou）。
    pub fn active_daily_recommend_platform(&self) -> Option<String> {
        let settings = self.env.get();
        if !settings.daily_recommend_enabled {
            return None;
        }
        let p = settings.daily_recommend_platform.trim();
        if matches!(p, "netease" | "qqmusic" | "kugou") && self.is_platform_logged_in_fast(p) {
            Some(p.to_string())
        } else {
            None
        }
    }

    /// 获取或拉取今日「每日推荐」曲目列表（仅支持已认证登录的网易云、QQ音乐、酷狗三家平台）。
    pub async fn get_or_fetch_daily_recommend(
        &self,
        force_refresh: bool,
    ) -> Result<DailyRecommendBundle, String> {
        let settings = self.env.get();
        let (today_ymd, _) = today_date_cn();
        let requested = settings.daily_recommend_platform.trim().to_string();
        if !matches!(requested.as_str(), "netease" | "qqmusic" | "kugou") {
            return Err("请先在「每日推荐」中选择网易云音乐、QQ 音乐或酷狗音乐（需先认证登录）".into());
        }
        if !self.is_platform_logged_in_fast(&requested) {
            return Err(format!(
                "{}尚未认证登录，请先前往「音源认证」完成登录",
                platform_cn_name(&requested)
            ));
        }
        let target_plat = requested.clone();
        let expect_logged_in = true;

        if !force_refresh {
            if let Some(cached) = self.playlists.get_cached_daily() {
                let login_upgraded = expect_logged_in && !cached.personalized;
                if cached.day == today_ymd
                    && cached.resolved_platform == target_plat
                    && !cached.tracks.is_empty()
                    && !login_upgraded
                {
                    return Ok(cached);
                }
            }
        }

        let _lock = self.playlists.refresh_guard().lock().await;
        if !force_refresh {
            if let Some(cached) = self.playlists.get_cached_daily() {
                let login_upgraded = expect_logged_in && !cached.personalized;
                if cached.day == today_ymd
                    && cached.resolved_platform == target_plat
                    && !cached.tracks.is_empty()
                    && !login_upgraded
                {
                    return Ok(cached);
                }
            }
        }

        let sep = settings.artist_separator.clone();
        let netease_cookie = self.netease_store.cookie().unwrap_or_default();
        let raw_val = match target_plat.as_str() {
            "netease" => {
                platforms::netease::recommend::fetch_daily_recommend(&sep, &netease_cookie).await?
            }
            "qqmusic" => {
                platforms::qqmusic::recommend::fetch_daily_recommend(
                    self.qq_store.as_ref(),
                    &sep,
                )
                .await?
            }
            "kugou" => {
                platforms::kugou::recommend::fetch_daily_recommend(&self.kugou_store, &sep).await?
            }
            _ => return Err("每日推荐仅支持网易云音乐、QQ 音乐、酷狗音乐".into()),
        };

        let personalized = raw_val["personalized"].as_bool().unwrap_or(false);
        let source_label = raw_val["sourceLabel"]
            .as_str()
            .unwrap_or("每日推荐")
            .to_string();
        let songs_arr = raw_val["songs"]
            .as_array()
            .ok_or("每日推荐响应缺少歌曲列表")?;
        let parsed_entries: Vec<OnlineTrackEntry> = songs_arr
            .iter()
            .filter_map(|s| entry_from_core_song(&target_plat, s))
            .collect();
        if parsed_entries.is_empty() {
            return Err("每日推荐未解析到可播放曲目，请稍后重试或切换推荐音源".into());
        }

        let registered = self.registry.upsert_many(parsed_entries);
        let bundle = DailyRecommendBundle {
            day: today_ymd,
            requested_platform: requested,
            resolved_platform: target_plat,
            personalized,
            source_label,
            updated_at: now_secs(),
            tracks: registered,
        };
        self.playlists.set_cached_daily(bundle.clone());
        Ok(bundle)
    }

    /// 替换底层在线搜索实现（供离线集成测试验证深分页与跨页稳定性），并清空现有搜索池缓存。
    pub fn set_search_backend(&self, backend: Arc<dyn OnlineSearchBackend>) {
        *self.search_backend.write().unwrap() = backend;
        self.clear_search_pools();
    }

    pub fn clear_search_pools(&self) {
        self.search_pools.lock().unwrap().clear();
    }

    /// 供「自定义音源测速验证」直接按单一平台拉取少量候选曲目（不受该音源当前是否全局启用限制）。
    pub async fn search_single_platform_raw(
        &self,
        platform: &str,
        keyword: &str,
        limit: u32,
    ) -> Result<Vec<OnlineTrackEntry>, String> {
        let backend = self.search_backend.read().unwrap().clone();
        let sep = self.env.get().artist_separator;
        let cookie = self.netease_store.cookie().unwrap_or_default();
        let page = tokio::time::timeout(
            Duration::from_secs(8),
            backend.search_page(
                platform.to_string(),
                sep,
                keyword.to_string(),
                1,
                limit.clamp(1, 20),
                cookie,
            ),
        )
        .await
        .map_err(|_| "搜索响应超时".to_string())??;
        let entries: Vec<OnlineTrackEntry> = page
            .songs
            .iter()
            .filter_map(|s| entry_from_core_song(platform, s))
            .collect();
        Ok(self.registry.upsert_many(entries))
    }

    /// 按全局偏移 `[offset .. offset + limit)` 增量拉取在线曲目池（跨页前缀稳定、零重复、自动补齐过滤空缺）。
    pub async fn search_online_window(
        &self,
        keyword: &str,
        specific_platform: Option<&str>,
        offset: usize,
        limit: usize,
        allow_deep_page: bool,
        force_refresh: bool,
    ) -> Result<OnlineSearchWindow, OnlineSearchError> {
        let kw = keyword.trim();
        if kw.is_empty() || limit == 0 {
            return Ok(OnlineSearchWindow {
                tracks: Vec::new(),
                loaded_total: 0,
                has_more: false,
                upstream_total_hint: None,
            });
        }

        let single_plat = specific_platform
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let platforms_to_query: Vec<String> = if let Some(p) = single_plat {
            if !SUPPORTED_PLATFORMS.contains(&p) {
                return Err(OnlineSearchError::BadRequest("不支持的音源平台".into()));
            }
            if !self.is_platform_search_available(p) {
                return Err(OnlineSearchError::BadRequest(
                    "该音源尚未认证登录且无可用自定义音源，请先完成认证或导入自定义音源".into(),
                ));
            }
            vec![p.to_string()]
        } else {
            self.effective_search_platforms()
        };

        let settings = self.env.get();
        let min_size_bytes = settings.effective_search_min_size_bytes();
        let pool_key = SearchPoolKey {
            keyword: kw.to_string(),
            platforms: platforms_to_query.clone(),
            excluded_extensions: settings.excluded_extensions.clone(),
            disabled_qualities: settings.disabled_qualities.clone(),
            min_size_bytes,
            artist_separator: settings.artist_separator.clone(),
        };

        let pool_arc = {
            let mut map = self.search_pools.lock().unwrap();
            map.retain(|_, p| {
                p.try_lock()
                    .map(|g| g.last_accessed.elapsed() < SEARCH_POOL_TTL)
                    .unwrap_or(true)
            });
            if force_refresh {
                map.remove(&pool_key);
            }
            if !map.contains_key(&pool_key) && map.len() >= SEARCH_POOL_MAX_ENTRIES {
                let oldest_key = map
                    .iter()
                    .filter_map(|(k, v)| v.try_lock().ok().map(|g| (k.clone(), g.last_accessed)))
                    .min_by_key(|(_, ts)| *ts)
                    .map(|(k, _)| k)
                    .or_else(|| map.keys().next().cloned());
                if let Some(k) = oldest_key {
                    map.remove(&k);
                }
            }
            map.entry(pool_key.clone())
                .or_insert_with(|| {
                    let base_batch = if min_size_bytes > 0 {
                        50
                    } else {
                        SEARCH_UPSTREAM_BATCH
                    };
                    let batch_limit = base_batch.max(settings.search_limit_per_platform).min(50);
                    let cursors = platforms_to_query
                        .iter()
                        .map(|p| SourceCursor {
                            platform: p.clone(),
                            next_page: 1,
                            exhausted: false,
                            upstream_total: None,
                        })
                        .collect();
                    Arc::new(tokio::sync::Mutex::new(OnlineSearchPool {
                        last_accessed: Instant::now(),
                        batch_limit,
                        items: Vec::new(),
                        seen_guids: HashSet::new(),
                        raw_seen_guids: HashSet::new(),
                        cursors,
                        rounds_fetched: 0,
                    }))
                })
                .clone()
        };

        let mut pool = pool_arc.lock().await;
        pool.last_accessed = Instant::now();

        // 预取到 `offset + limit + 1`，既能准确判定是否存在下一页，又不虚报空尾页
        let target_len = offset.saturating_add(limit).saturating_add(1);
        let backend = self.search_backend.read().unwrap().clone();
        let netease_cookie = self.netease_store.cookie().unwrap_or_default();

        let max_rounds_this_call = if min_size_bytes > 0 {
            2
        } else {
            SEARCH_MAX_ROUNDS_PER_REQUEST
        };
        let max_empty_rounds = if min_size_bytes > 0 { 2 } else { 3 };
        let mut rounds_this_call = 0u32;
        let mut consecutive_empty_rounds = 0u32;

        while pool.items.len() < target_len {
            if !allow_deep_page && pool.rounds_fetched >= 1 {
                break;
            }
            if pool.rounds_fetched >= SEARCH_MAX_DEEP_ROUNDS {
                for c in &mut pool.cursors {
                    c.exhausted = true;
                }
                break;
            }
            if rounds_this_call >= max_rounds_this_call {
                break;
            }

            let active: Vec<(usize, String, u32)> = pool
                .cursors
                .iter()
                .enumerate()
                .filter(|(_, c)| !c.exhausted)
                .map(|(idx, c)| (idx, c.platform.clone(), c.next_page))
                .collect();
            if active.is_empty() {
                break;
            }

            let batch_limit = pool.batch_limit;
            let mut handles = Vec::with_capacity(active.len());
            for (cursor_idx, plat_name, page_no) in active {
                let backend_c = backend.clone();
                let sep_c = settings.artist_separator.clone();
                let kw_c = kw.to_string();
                let cookie_c = netease_cookie.clone();
                handles.push(tokio::spawn(async move {
                    let fut = backend_c.search_page(
                        plat_name.clone(),
                        sep_c,
                        kw_c,
                        page_no,
                        batch_limit,
                        cookie_c,
                    );
                    let res = tokio::time::timeout(Duration::from_secs(6), fut).await;
                    (cursor_idx, plat_name, res)
                }));
            }

            let mut round_results = Vec::with_capacity(handles.len());
            for h in handles {
                if let Ok(item) = h.await {
                    round_results.push(item);
                }
            }
            round_results.sort_by_key(|(idx, _, _)| *idx);

            let is_initial_round = pool.rounds_fetched == 0;
            let mut any_platform_ok = false;
            let mut first_err: Option<String> = None;
            let mut per_platform_filtered: Vec<Vec<OnlineTrackEntry>> = Vec::new();

            for (cursor_idx, plat_name, timed_res) in round_results {
                match timed_res {
                    Ok(Ok(page_data)) => {
                        any_platform_ok = true;
                        let cursor = &mut pool.cursors[cursor_idx];
                        cursor.next_page += 1;
                        if let Some(tot) = page_data.total {
                            cursor.upstream_total = Some(tot);
                        }

                        let raw_empty = page_data.songs.is_empty();
                        let mut new_raw_count = 0usize;
                        let mut filtered_list = Vec::new();

                        for s in &page_data.songs {
                            if let Some(raw_entry) = entry_from_core_song(&plat_name, s) {
                                if pool.raw_seen_guids.insert(raw_entry.guid.clone()) {
                                    new_raw_count += 1;
                                }
                                if let Some(valid) = settings.filter_search_track_entry(raw_entry) {
                                    filtered_list.push(valid);
                                }
                            }
                        }

                        if raw_empty
                            || !page_data.has_more
                            || new_raw_count == 0
                            || pool.cursors[cursor_idx].next_page > SEARCH_MAX_DEEP_ROUNDS
                        {
                            pool.cursors[cursor_idx].exhausted = true;
                        }

                        if !filtered_list.is_empty() {
                            per_platform_filtered.push(filtered_list);
                        }
                    }
                    Ok(Err(e)) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                        pool.cursors[cursor_idx].exhausted = true;
                    }
                    Err(_) => {
                        if first_err.is_none() {
                            first_err = Some(format!("{} 搜索响应超时", platform_cn_name(&plat_name)));
                        }
                        pool.cursors[cursor_idx].exhausted = true;
                    }
                }
            }

            if is_initial_round && !any_platform_ok {
                // 首轮全部失败时重置游标，避免临时网络抖动把空池锁死 10 分钟
                for c in &mut pool.cursors {
                    c.next_page = 1;
                    c.exhausted = false;
                }
                if single_plat.is_some() {
                    return Err(OnlineSearchError::Upstream(
                        first_err.unwrap_or_else(|| "搜索音源暂不可用".into()),
                    ));
                }
                break;
            }

            // 按平台优先级交错合并（Round-Robin），保证各启用平台同页均衡展现且跨页不重排已生成前缀
            let mut round_new_items = Vec::new();
            let max_len = per_platform_filtered.iter().map(Vec::len).max().unwrap_or(0);
            for idx in 0..max_len {
                for list in &per_platform_filtered {
                    if let Some(item) = list.get(idx) {
                        if pool.seen_guids.insert(item.guid.clone()) {
                            round_new_items.push(item.clone());
                        }
                    }
                }
            }

            pool.rounds_fetched += 1;
            rounds_this_call += 1;

            if round_new_items.is_empty() {
                consecutive_empty_rounds += 1;
                if consecutive_empty_rounds >= max_empty_rounds {
                    break;
                }
            } else {
                consecutive_empty_rounds = 0;
                let registered = self.registry.upsert_many(round_new_items);
                pool.items.extend(registered);
            }
        }

        let loaded_total = pool.items.len();
        let tracks: Vec<OnlineTrackEntry> = if offset >= loaded_total {
            Vec::new()
        } else {
            let end = offset.saturating_add(limit).min(loaded_total);
            pool.items[offset..end]
                .iter()
                .map(|item| self.registry.get(&item.guid).unwrap_or_else(|| item.clone()))
                .collect()
        };

        let any_cursor_active = (allow_deep_page || pool.rounds_fetched == 0)
            && pool.cursors.iter().any(|c| !c.exhausted);
        let has_more = (offset.saturating_add(tracks.len()) < loaded_total)
            || (!tracks.is_empty() && any_cursor_active);

        let sum_total: u64 = pool.cursors.iter().filter_map(|c| c.upstream_total).sum();
        let upstream_total_hint = if sum_total > 0 {
            Some(sum_total.max(loaded_total as u64))
        } else if !any_cursor_active && loaded_total > 0 {
            Some(loaded_total as u64)
        } else {
            None
        };

        Ok(OnlineSearchWindow {
            tracks,
            loaded_total,
            has_more,
            upstream_total_hint,
        })
    }

    /// 并发检索所有已启用平台的指定页歌曲，汇总去重并写入 `TrackRegistry`。
    pub async fn search_online_tracks(&self, keyword: &str, page: u32) -> Vec<OnlineTrackEntry> {
        let settings = self.env.get();
        let active_count = self.effective_search_platforms().len().max(1);
        let per_page = (settings.search_limit_per_platform as usize).saturating_mul(active_count);
        let offset = (page.max(1) as usize - 1).saturating_mul(per_page);
        self.search_online_window(keyword, None, offset, per_page.max(15), true, false)
            .await
            .map(|w| w.tracks)
            .unwrap_or_default()
    }

    /// 将指定在线曲目加入正式下载队列（按用户设定的默认音质解密并写入 `save_dir`）。
    pub async fn enqueue_save_track(
        &self,
        entry: &OnlineTrackEntry,
        override_quality: Option<&str>,
    ) -> Result<TaskRecord, String> {
        let settings = self.env.get();
        let filtered_entry = settings
            .filter_track_entry(entry.clone())
            .ok_or_else(|| "该歌曲仅提供已被排除的音频后缀格式，已跳过下载".to_string())?;
        if let Some(q) = override_quality.filter(|s| !s.is_empty()) {
            if entry.qualities.iter().any(|item| item.quality == q)
                && !filtered_entry.qualities.iter().any(|item| item.quality == q)
            {
                return Err(format!("音质「{q}」对应的音频后缀已被排除"));
            }
        }
        let _ = std::fs::create_dir_all(&settings.save_dir);
        let desired_quality = match override_quality {
            Some(q) if !q.is_empty() => q.to_string(),
            _ => settings.effective_desired_quality(&filtered_entry.platform),
        };
        let dup_action = match settings.duplicate_strategy.as_str() {
            "overwrite" => Some(DuplicateAction::Overwrite),
            "rename" => Some(DuplicateAction::Rename),
            _ => Some(DuplicateAction::Cancel),
        };

        let service = TaskService::new(&self.tasks, &self.engine, self.env.as_ref());
        // 若此前该曲目下载失败留在 Error 状态，自动清理旧失败记录与残余破损文件后重新发起下载，
        // 避免用户在飞牛音乐「⬇ 下载无损到曲库」或收藏中再次投递时被旧失败记录静默拦截。
        let stale_error_ids: Vec<String> = self
            .tasks
            .list()
            .into_iter()
            .filter(|t| {
                t.status == TaskStatus::Error
                    && t.platform == filtered_entry.platform
                    && ((!filtered_entry.song_mid.is_empty()
                        && t.song_mid == filtered_entry.song_mid)
                        || (filtered_entry.song_mid.is_empty()
                            && t.song_id == filtered_entry.song_id))
            })
            .map(|t| t.id)
            .collect();
        for old_id in stale_error_ids {
            let _ = service.remove_task(old_id, true).await;
        }

        let res = service
            .create_automatic_task(
                CreateTaskRequest {
                    song: filtered_entry.to_song_input(),
                    desired_quality,
                    duplicate_action: dup_action,
                },
                false,
            )
            .await?;

        match res {
            CreateTaskResult::Created { task } => Ok(*task),
            CreateTaskResult::Existing { task } => {
                if matches!(task.status, TaskStatus::Interrupted | TaskStatus::Paused) {
                    let tid = task.id.clone();
                    let _ = service.resume_task(tid.clone()).await;
                    if let Some(updated) = self.tasks.get(&tid) {
                        return Ok(updated);
                    }
                }
                Ok(*task)
            }
            CreateTaskResult::Cancelled => {
                // 已存在同名文件且策略为跳过：查找已有完成任务记录返回
                if let Some(existing) = self
                    .tasks
                    .list()
                    .into_iter()
                    .find(|t| t.platform == entry.platform && t.song_mid == entry.song_mid)
                {
                    Ok(existing)
                } else {
                    Err("目标目录已存在同名歌曲文件（已按设置跳过）".into())
                }
            }
            CreateTaskResult::NeedsConfirmation { song_title } => {
                Err(format!("歌曲《{song_title}》同名冲突"))
            }
        }
    }

    /// 供飞牛客户端「下载」接口创建并追踪下载任务。
    pub async fn prepare_client_download(&self, entry: &OnlineTrackEntry) -> Result<String, String> {
        let task = self.enqueue_save_track(entry, None).await?;
        let download_id = format!("hotdl_{}_{}", entry.guid, task.id);
        self.client_downloads.write().unwrap().insert(
            download_id.clone(),
            ClientDownloadJob {
                download_id: download_id.clone(),
                guid: entry.guid.clone(),
                task_id: task.id,
                created_at: Instant::now(),
            },
        );
        Ok(download_id)
    }

    pub fn find_client_download(&self, id_or_guid: &str) -> Option<(ClientDownloadJob, Option<TaskRecord>)> {
        let mut guard = self.client_downloads.write().unwrap();
        guard.retain(|_, job| job.created_at.elapsed() < Duration::from_secs(3600));
        let job = guard
            .get(id_or_guid)
            .cloned()
            .or_else(|| guard.values().find(|j| j.guid == id_or_guid).cloned())?;
        let task = self.tasks.get(&job.task_id);
        Some((job, task))
    }

    pub fn remove_client_download(&self, id_or_guid: &str) -> bool {
        let mut guard = self.client_downloads.write().unwrap();
        if guard.remove(id_or_guid).is_some() {
            return true;
        }
        let found_key = guard
            .iter()
            .find(|(_, v)| v.guid == id_or_guid)
            .map(|(k, _)| k.clone());
        if let Some(k) = found_key {
            guard.remove(&k);
            return true;
        }
        false
    }

    /// 获取并解密曲目 LRC 歌词（带内存缓存）。
    pub async fn resolve_lyrics(&self, entry: &OnlineTrackEntry) -> String {
        if let Some((ts, cached)) = self.lyric_cache.read().unwrap().get(&entry.guid) {
            if ts.elapsed() < Duration::from_secs(1800) {
                return cached.clone();
            }
        }
        let fut = async {
            match entry.platform.as_str() {
                "kuwo" => platforms::kuwo::lyrics::get_lyric_by_id(entry.song_id).await,
                "qqmusic" => platforms::qqmusic::lyrics::get_lyric_by_id(entry.song_id).await,
                "netease" => platforms::netease::lyrics::get_lyric_by_id(entry.song_id).await,
                "kugou" => platforms::kugou::lyrics::get_lyric(&entry.song_mid).await,
                "migu" => platforms::migu::lyrics::get_lyric_by_copyright_id(&entry.song_mid).await,
                _ => Err("不支持的平台".into()),
            }
        };
        let mut lyric_text = match tokio::time::timeout(Duration::from_secs(8), fut).await {
            Ok(Ok(data)) => data
                .lrc
                .or(data.elrc)
                .or(data.raw)
                .unwrap_or_default(),
            _ => String::new(),
        };
        if lyric_text.trim().is_empty() {
            if let Some(custom_lrc) = self.custom_sources.resolve_lyric_fallback(entry).await {
                lyric_text = custom_lrc;
            }
        }
        if !lyric_text.is_empty() {
            let mut guard = self.lyric_cache.write().unwrap();
            if guard.len() >= LYRIC_CACHE_MAX {
                guard.clear();
            }
            guard.insert(entry.guid.clone(), (Instant::now(), lyric_text.clone()));
        }
        lyric_text
    }

    /// 获取曲目封面图片字节与 Content-Type（自动按需补拉酷我/网易封面地址）。
    pub async fn resolve_cover_bytes(&self, entry: &OnlineTrackEntry) -> Option<(String, bytes::Bytes)> {
        if let Some((ts, ct, data)) = self.cover_bytes_cache.read().unwrap().get(&entry.guid) {
            if ts.elapsed() < Duration::from_secs(3600) {
                return Some((ct.clone(), data.clone()));
            }
        }

        let mut cover_url = entry.cover_url.clone();
        if cover_url.is_empty() {
            if entry.song_id > 0 {
                if entry.platform == "kuwo" {
                    if let Ok(u) = platforms::kuwo::cover::fetch_cover(entry.song_id).await {
                        cover_url = u;
                    }
                } else if entry.platform == "netease" {
                    let cookie = self.netease_store.cookie().unwrap_or_default();
                    if let Ok(u) = platforms::netease::cover::fetch_cover(entry.song_id, &cookie).await {
                        cover_url = u;
                    }
                }
            }
            if cover_url.is_empty() {
                if let Some(u) = self.custom_sources.resolve_pic_fallback(entry).await {
                    cover_url = u;
                }
            }
            if !cover_url.is_empty() {
                self.registry.set_cover_url(&entry.guid, cover_url.clone());
            }
        }
        if cover_url.is_empty() {
            return None;
        }

        let resp = tokio::time::timeout(
            Duration::from_secs(8),
            self.http_client.get(&cover_url).send(),
        )
        .await
        .ok()?
        .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/jpeg")
            .to_string();
        let bytes = resp.bytes().await.ok()?;
        if bytes.is_empty() || bytes.len() > 8 * 1024 * 1024 {
            return None;
        }

        let mut guard = self.cover_bytes_cache.write().unwrap();
        if guard.len() >= 256 {
            guard.retain(|_, (t, _, _)| t.elapsed() < Duration::from_secs(900));
        }
        guard.insert(entry.guid.clone(), (Instant::now(), ct.clone(), bytes.clone()));
        Some((ct, bytes))
    }

    /// 解析日常在线试听用的明文流会话（短期缓存 15 分钟，不写入正式音乐目录）。
    pub async fn resolve_casual_playback(
        &self,
        entry: &OnlineTrackEntry,
    ) -> Result<PlaybackSource, String> {
        if let Some((ts, src)) = self.playback_url_cache.read().unwrap().get(&entry.guid) {
            if ts.elapsed() < Duration::from_secs(900) {
                return Ok(src.clone());
            }
        }

        let platform: Platform = entry.platform.parse()?;
        let has_custom = self
            .custom_sources
            .has_enabled_source_for_platform(&entry.platform);
        let native_ready = self.links.is_native_ready(platform);
        let custom_first = self.env.get().custom_source_priority == "custom_first";

        let make_playback_src = |url: String, quality_label: &str| -> Result<PlaybackSource, String> {
            let parsed = reqwest::Url::parse(&url).map_err(|_| "音源返回了无效的试听链接".to_string())?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err("音源返回了无效的试听链接".into());
            }
            let default_ct = if quality_label == "flac" || quality_label == "hires" {
                "audio/flac"
            } else if quality_label.contains("aac") {
                "audio/mp4"
            } else if quality_label.contains("ogg") {
                "audio/ogg"
            } else {
                "audio/mpeg"
            };
            let ct = playback::infer_audio_content_type_from_url(&parsed)
                .unwrap_or(default_ct)
                .to_string();
            let id: String = rand::random::<[u8; 32]>()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            Ok(PlaybackSource {
                id,
                url,
                quality: quality_label.to_string(),
                content_type: ct,
            })
        };

        let try_native_playback = || async {
            playback::resolve(
                self.links.native.as_ref(),
                PlaybackRequest {
                    platform: entry.platform.clone(),
                    song_mid: entry.song_mid.clone(),
                    qualities: entry.qualities.clone(),
                },
            )
            .await
        };

        let try_custom_playback = || async {
            let summary = self.custom_sources.supported_platforms_summary();
            let supported_qs = summary.get(&entry.platform);
            let preferred_tiers: &[&str] = &["320kmp3", "128kmp3", "flac", "hires"];

            let mut candidates = Vec::new();
            for &tier in preferred_tiers {
                let tier_supported = supported_qs
                    .map(|list| list.iter().any(|q| q == tier))
                    .unwrap_or(true);
                if !tier_supported {
                    continue;
                }
                if let Some(q_item) = entry.qualities.iter().find(|q| q.quality == tier) {
                    candidates.push(q_item.clone());
                }
            }
            if candidates.is_empty() {
                if let Some(first) = entry.qualities.first() {
                    candidates.push(first.clone());
                }
            }

            let overall_start = Instant::now();
            let mut last_err = "自定义音源未返回可用试听链接".to_string();

            for (idx, cand) in candidates.iter().take(2).enumerate() {
                if idx > 0 && overall_start.elapsed() >= Duration::from_secs(10) {
                    // 首轮已耗时 >= 10s（如多源聚合脚本内部已完成跨档位降级仍超时），不再重复叠加长等待
                    break;
                }
                let attempt_start = Instant::now();
                let res = tokio::time::timeout(
                    Duration::from_secs(11),
                    self.custom_sources.resolve_music_url_for_playback(
                        platform,
                        &entry.song_mid,
                        &cand.filename,
                        Some(entry),
                    ),
                )
                .await;

                match res {
                    Ok(Ok((url, key))) if key.is_empty() => {
                        return make_playback_src(url, &cand.quality);
                    }
                    Ok(Ok(_)) => {
                        last_err = "自定义音源返回了加密流".into();
                    }
                    Ok(Err(e)) => {
                        last_err = e;
                        // 若首轮已是全源耗尽且耗时较长，直接跳出进入原生兜底
                        if attempt_start.elapsed() >= Duration::from_secs(7) {
                            break;
                        }
                    }
                    Err(_) => {
                        last_err = "自定义音源试听取链响应超时".into();
                        break;
                    }
                }
            }
            Err(last_err)
        };

        let try_native_free_fallback = || async {
            for tier in ["128kmp3", "320kmp3"] {
                if let Some(q_item) = entry.qualities.iter().find(|q| q.quality == tier) {
                    if let Ok(Ok((url, key))) = tokio::time::timeout(
                        Duration::from_secs(5),
                        self.links.fetch_native(platform, &entry.song_mid, &q_item.filename),
                    )
                    .await
                    {
                        if key.is_empty() {
                            // 排除网易云未登录 VIP 歌曲跳 /404 HTML 页的伪直链
                            if !url.contains("music.163.com/song/media/outer/url") {
                                if let Ok(src) = make_playback_src(url, &q_item.quality) {
                                    return Ok(src);
                                }
                            }
                        }
                    }
                }
            }
            Err("原生免登录兜底未获取到试听流".to_string())
        };

        let resolved = if !has_custom {
            try_native_playback().await
        } else if !native_ready {
            match try_custom_playback().await {
                Ok(src) => Ok(src),
                Err(custom_err) => try_native_free_fallback().await.map_err(|_| custom_err),
            }
        } else if custom_first {
            match try_custom_playback().await {
                Ok(src) => Ok(src),
                Err(_) => try_native_playback().await,
            }
        } else {
            match try_native_playback().await {
                Ok(src) => Ok(src),
                Err(_) => try_custom_playback().await,
            }
        }?;

        self.playback_url_cache
            .write()
            .unwrap()
            .insert(entry.guid.clone(), (Instant::now(), resolved.clone()));
        Ok(resolved)
    }

    pub fn invalidate_casual_playback_cache(&self, guid: &str) {
        self.playback_url_cache.write().unwrap().remove(guid);
    }

    /// 当曲目仅提供加密格式（`.mflac` / `.mgg`）而无明文试听流时，
    /// 下载并解密到独立临时缓存 `stream-cache/`（自动清理，绝不污染用户正式保存目录）。
    pub async fn decrypt_to_temp_cache(&self, entry: &OnlineTrackEntry) -> Result<PathBuf, String> {
        let lock = {
            let mut map = self.temp_decrypt_locks.lock().unwrap();
            map.entry(entry.guid.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        for ext in ["flac", "ogg", "mp3"] {
            let existing = self.stream_cache_dir.join(format!("{}.{ext}", entry.guid));
            if existing.is_file() {
                return Ok(existing);
            }
        }

        let platform: Platform = entry.platform.parse()?;
        // 仅在原生已认证（或无自定义音源）时才走加密 `.mgg`/`.mflac` 临时解密；优先选择小体积 ogg/标准 flac 保证起播迅速
        if !self.links.is_native_ready(platform)
            && self
                .custom_sources
                .has_enabled_source_for_platform(&entry.platform)
        {
            return Err("当前音源暂未返回可用播放链接".into());
        }
        let preferred_enc_order = ["192kogg", "96kogg", "flac", "hires"];
        let candidate = preferred_enc_order
            .iter()
            .find_map(|tier| {
                entry.qualities.iter().find(|q| {
                    q.quality == *tier
                        && (q.filename.ends_with(".mgg") || q.filename.ends_with(".mflac"))
                })
            })
            .or_else(|| {
                entry
                    .qualities
                    .iter()
                    .find(|q| q.filename.ends_with(".mgg") || q.filename.ends_with(".mflac"))
            })
            .or_else(|| entry.qualities.first())
            .ok_or("该曲目无可播放品质")?;

        let (url, key) = self
            .links
            .fetch(platform, &entry.song_mid, &candidate.filename)
            .await?;

        let out_ext = if candidate.filename.ends_with(".mflac") || candidate.filename.ends_with(".flac") {
            "flac"
        } else if candidate.filename.ends_with(".mgg") || candidate.filename.ends_with(".ogg") {
            "ogg"
        } else {
            "mp3"
        };
        let final_path = self.stream_cache_dir.join(format!("{}.{out_ext}", entry.guid));
        let part_path = self
            .stream_cache_dir
            .join(format!("{}.{out_ext}.part", entry.guid));

        let resp = self
            .http_client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("拉取加密试听流失败: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("加密试听流 HTTP {}", resp.status()));
        }

        let is_enc = candidate.filename.ends_with(".mflac") || candidate.filename.ends_with(".mgg");
        let cipher = if is_enc && !key.is_empty() {
            QMCv2Cipher::new_from_ekey(key.as_bytes()).ok()
        } else {
            None
        };
        let mut file = tokio::fs::File::create(&part_path)
            .await
            .map_err(|e| format!("创建临时缓存文件失败: {e}"))?;
        let mut offset: usize = 0;
        let mut stream = resp.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| format!("读取试听流中断: {e}"))?;
            let mut buf = chunk.to_vec();
            if let Some(c) = &cipher {
                c.decrypt(&mut buf, offset);
            }
            file.write_all(&buf)
                .await
                .map_err(|e| format!("写入临时缓存失败: {e}"))?;
            offset += buf.len();
        }
        file.flush().await.ok();
        drop(file);

        tokio::fs::rename(&part_path, &final_path)
            .await
            .map_err(|e| format!("提交临时缓存文件失败: {e}"))?;
        self.evict_stream_cache_if_needed();
        Ok(final_path)
    }

    fn evict_stream_cache_if_needed(&self) {
        let Ok(entries) = std::fs::read_dir(&self.stream_cache_dir) else {
            return;
        };
        let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
        let mut total: u64 = 0;
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    let len = meta.len();
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    total += len;
                    files.push((entry.path(), len, mtime));
                }
            }
        }
        if total <= STREAM_CACHE_MAX_BYTES {
            return;
        }
        files.sort_by_key(|(_, _, mtime)| *mtime);
        for (path, len, _) in files {
            if total <= STREAM_CACHE_MAX_BYTES / 2 {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
}
