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
use hotdownloader_core::adapters::local::postprocess::LocalDownloadPostprocessor;
use hotdownloader_core::adapters::local::task_repository::JsonTaskRepository;
use hotdownloader_core::download::config::DownloadConfigProvider;
use hotdownloader_core::download::context::TaskContext;
use umc_qmc::QMCv2Cipher;
use hotdownloader_core::download::engine::{DownloadEngine, DownloadTaskRunner, TaskController};
use hotdownloader_core::download::link::{DownloadLinkProvider, PlatformDownloadLinkProvider};
use hotdownloader_core::download::ports::{
    DownloadProgressSink, DownloadWorkerPorts, NoopCompletionNotifier,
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
use crate::recommend::{
    platform_cn_name, today_date_cn, DailyRecommendBundle, PlaylistAndRecommendStore,
    DOWNLOAD_PLAYLIST_GUID,
};
use crate::registry::{
    entry_from_core_song, make_disguised_guid, now_secs, OnlineTrackEntry, TrackRegistry,
};
use crate::upstream::UpstreamClient;

const STREAM_CACHE_MAX_BYTES: u64 = 512 * 1024 * 1024; // 512 MB 临时试听解密缓存上限
const LYRIC_CACHE_MAX: usize = 512;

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

struct FnOsRunner {
    env: Arc<FnOsEnvironment>,
    links: Arc<PlatformDownloadLinkProvider>,
    progress: Arc<FnOsProgress>,
}

impl DownloadTaskRunner for FnOsRunner {
    fn run(&self, context: TaskContext, controller: TaskController) -> BoxFuture<'static, bool> {
        let config = self.env.current();
        let links = self.links.clone();
        let progress = self.progress.clone();
        let env = self.env.clone();
        Box::pin(async move {
            let fallback = hotdownloader_core::download::fallback::TaskQualityFallback::new(
                &progress.tasks,
                env.as_ref(),
            );
            let opener = LocalDownloadFileOpener;
            let deleter = LocalFileDeleter;
            let postprocessor = LocalDownloadPostprocessor;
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
    pub links: Arc<PlatformDownloadLinkProvider>,
    pub qq_store: Arc<FileLoginStore>,
    pub netease_store: Arc<platforms::netease::login::Store>,
    pub kugou_store: Arc<platforms::kugou::login::Store>,
    pub http_client: reqwest::Client,
    lyric_cache: RwLock<HashMap<String, (Instant, String)>>,
    cover_bytes_cache: RwLock<HashMap<String, (Instant, String, bytes::Bytes)>>,
    playback_url_cache: RwLock<HashMap<String, (Instant, PlaybackSource)>>,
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
        let repo = Arc::new(JsonTaskRepository::new(data_dir.join("tasks.json")));
        let tasks = Arc::new(TaskState::load(repo, events.clone())?);

        let qq_cred_path = data_dir.join("qq-credentials.json");
        let qq_store = Arc::new(FileLoginStore::new(qq_cred_path.clone()));
        let netease_store = Arc::new(platforms::netease::login::Store::new(
            data_dir.join("netease-credentials.json"),
        ));
        let kugou_store = Arc::new(platforms::kugou::login::Store::new(
            data_dir.join("kugou-credentials.json"),
        ));

        let queue = Arc::new(hotdownloader_core::download::queue::QueueControl::default());
        let links = Arc::new(
            PlatformDownloadLinkProvider::from_credentials_file(qq_cred_path)
                .with_queue_control(queue.clone())
                .with_netease_store(netease_store.clone())
                .with_kugou_store(kugou_store.clone()),
        );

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

        let http_client = reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(45))
            .build()
            .map_err(|e| format!("初始化 HTTP 客户端失败: {e}"))?;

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
            qq_store,
            netease_store,
            kugou_store,
            http_client,
            lyric_cache: RwLock::new(HashMap::new()),
            cover_bytes_cache: RwLock::new(HashMap::new()),
            playback_url_cache: RwLock::new(HashMap::new()),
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

    /// 根据当前平台认证状态同步修正配置：
    /// - 搜索音源默认酷我，其他三家未认证登录时自动从已启用列表中移除；
    /// - 每日推荐仅允许已认证登录的网易云 / QQ音乐 / 酷狗，未认证时重置为空。
    pub fn sync_settings_with_auth(&self) -> FnOsSettings {
        let cur = self.env.get();
        let mut next = cur.clone();

        next.enabled_platforms.retain(|p| {
            SUPPORTED_PLATFORMS.contains(&p.as_str())
                && (p == "kuwo" || self.is_platform_logged_in_fast(p))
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
            if p != "kuwo" && !self.is_platform_logged_in_fast(p) {
                return Err(format!(
                    "{}尚未认证登录，请先在「音源认证」中登录后再启用",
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

    /// 返回当前实际生效的搜索音源列表（选几个搜几个，且非酷我音源需处于已认证登录态）。
    pub fn effective_search_platforms(&self) -> Vec<String> {
        let settings = self.env.get();
        let list: Vec<String> = settings
            .enabled_platforms
            .into_iter()
            .filter(|p| p == "kuwo" || self.is_platform_logged_in_fast(p))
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

    /// 并发检索所有已启用平台的歌曲，汇总去重并写入 `TrackRegistry`。
    pub async fn search_online_tracks(&self, keyword: &str, page: u32) -> Vec<OnlineTrackEntry> {
        let kw = keyword.trim();
        if kw.is_empty() {
            return Vec::new();
        }
        let settings = self.env.get();
        let sep = settings.artist_separator.clone();
        let limit = settings.search_limit_per_platform;
        let netease_cookie = self.netease_store.cookie().unwrap_or_default();

        let active_platforms = self.effective_search_platforms();
        let mut handles = Vec::new();
        for plat_name in active_platforms {
            let kw_owned = kw.to_string();
            let sep_owned = sep.clone();
            let cookie_owned = netease_cookie.clone();
            handles.push(tokio::spawn(async move {
                let fut = async {
                    match plat_name.as_str() {
                        "kuwo" => {
                            platforms::kuwo::search::search_songs(&sep_owned, kw_owned, page, limit)
                                .await
                        }
                        "qqmusic" => {
                            platforms::qqmusic::search::search_songs(
                                &sep_owned, kw_owned, page, limit,
                            )
                            .await
                        }
                        "netease" => {
                            platforms::netease::search::search_songs(
                                &sep_owned,
                                kw_owned,
                                page,
                                limit,
                                &cookie_owned,
                            )
                            .await
                        }
                        "kugou" => {
                            platforms::kugou::search::search_songs(
                                &sep_owned, kw_owned, page, limit,
                            )
                            .await
                        }
                        _ => Err("不支持的平台".to_string()),
                    }
                };
                let res = tokio::time::timeout(Duration::from_secs(6), fut).await;
                (plat_name, res)
            }));
        }

        // 按平台交错合并（Round-Robin），保证前排同时展现各启用平台的最佳匹配
        let mut per_platform: Vec<Vec<OnlineTrackEntry>> = Vec::new();
        for h in handles {
            if let Ok((plat_name, Ok(Ok(raw_json)))) = h.await {
                if let Ok(parsed) = serde_json::from_str::<Value>(&raw_json) {
                    let arr = parsed["songs"]
                        .as_array()
                        .or_else(|| parsed.as_array());
                    if let Some(songs) = arr {
                        let items: Vec<_> = songs
                            .iter()
                            .filter_map(|s| {
                                entry_from_core_song(&plat_name, s)
                                    .and_then(|e| settings.filter_track_entry(e))
                            })
                            .collect();
                        if !items.is_empty() {
                            per_platform.push(items);
                        }
                    }
                }
            }
        }

        let mut interleaved = Vec::new();
        let max_len = per_platform.iter().map(|v| v.len()).max().unwrap_or(0);
        for idx in 0..max_len {
            for list in &per_platform {
                if let Some(item) = list.get(idx) {
                    interleaved.push(item.clone());
                }
            }
        }

        self.registry.upsert_many(interleaved)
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
            CreateTaskResult::Created { task } | CreateTaskResult::Existing { task } => Ok(*task),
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
                _ => Err("不支持的平台".into()),
            }
        };
        let lyric_text = match tokio::time::timeout(Duration::from_secs(8), fut).await {
            Ok(Ok(data)) => data
                .lrc
                .or(data.elrc)
                .or(data.raw)
                .unwrap_or_default(),
            _ => String::new(),
        };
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
        if cover_url.is_empty() && entry.song_id > 0 {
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
        let src = playback::resolve(
            self.links.as_ref(),
            PlaybackRequest {
                platform: entry.platform.clone(),
                song_mid: entry.song_mid.clone(),
                qualities: entry.qualities.clone(),
            },
        )
        .await?;
        self.playback_url_cache
            .write()
            .unwrap()
            .insert(entry.guid.clone(), (Instant::now(), src.clone()));
        Ok(src)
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
        // 选择体积适中的可解密品质（优先普通 flac/ogg，其次高阶 mflac）保证起播迅速
        let candidate = entry
            .qualities
            .iter()
            .rev()
            .find(|q| q.filename.ends_with(".mgg") || q.filename.ends_with(".mflac"))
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
