//! 飞牛音乐扩展配置管理：保存目录、默认保存音质、启用音源、落盘触发策略等。

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use hotdownloader_core::download::config::{CoverQuality, DownloadConfig, DownloadConfigProvider, LyricFormat};
use hotdownloader_core::task::contract::{QualityItem, SongInput};
use hotdownloader_core::task::rules::TaskRules;
use hotdownloader_core::task::service::TaskEnvironment;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::registry::OnlineTrackEntry;

fn map_decrypted_extension(ext: &str) -> &str {
    match ext {
        "mflac" => "flac",
        "mgg" => "ogg",
        _ => ext,
    }
}

/// HotDownloader 核心支持的全部 19 档音质（默认推荐优先级：母带 -> Hi-Res -> FLAC -> 环绕/全景声 -> 有损）。
pub const ALL_QUALITIES: &[&str] = &[
    "臻品母带",
    "超清母带",
    "hires",
    "flac",
    "臻品全景声 7.1.4",
    "臻品全景声 5.1",
    "臻品全景声",
    "沉浸环绕声",
    "高清环绕声",
    "ape",
    "320kmp3",
    "300kogg",
    "192kogg",
    "192kaac",
    "128kmp3",
    "100kogg",
    "96kogg",
    "96kaac",
    "48kaac",
];

/// 四大音乐平台及落盘可能涉及的全部音频后缀名（供用户在设置中自由勾选排除）。
pub const ALL_AUDIO_EXTENSIONS: &[&str] = &[
    "flac",
    "mflac",
    "ape",
    "wav",
    "mp3",
    "ogg",
    "mgg",
    "m4a",
    "aac",
    "wma",
];

/// 最终落盘的主输出音频格式集合（校验至少保留 1 种可输出后缀）。
pub const PRIMARY_OUTPUT_EXTENSIONS: &[&str] = &[
    "flac", "ape", "wav", "mp3", "ogg", "m4a", "aac", "wma",
];

pub const SUPPORTED_PLATFORMS: &[&str] = &["kuwo", "qqmusic", "netease", "kugou", "migu"];
pub const CUSTOM_SOURCE_PRIORITIES: &[&str] = &["native_first", "custom_first"];
/// 每日推荐仅允许选择三家需登录认证的平台（未选时为空字符串 `""`）。
pub const DAILY_RECOMMEND_PLATFORMS: &[&str] = &["", "netease", "qqmusic", "kugou"];

fn default_save_dir() -> String {
    detect_default_fnos_music_dir()
}

fn default_quality() -> String {
    "臻品母带".to_string()
}

fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

fn default_platforms() -> Vec<String> {
    vec!["kuwo".to_string()]
}

fn default_naming_template() -> String {
    "{song} - {artist}".to_string()
}

fn default_artist_separator() -> String {
    "、".to_string()
}

fn default_duplicate_strategy() -> String {
    "cancel".to_string()
}

fn default_max_concurrent() -> u32 {
    3
}

fn default_search_limit() -> u32 {
    15
}

fn default_feiniu_search_result_limit() -> u32 {
    60
}

fn default_search_min_size_mb() -> f64 {
    30.0
}

fn default_daily_recommend_platform() -> String {
    String::new()
}

fn default_custom_source_priority() -> String {
    "native_first".to_string()
}

pub fn default_quality_downgrade_order() -> Vec<String> {
    ALL_QUALITIES.iter().map(|s| (*s).to_string()).collect()
}

/// 持久化于 `<data_dir>/fnos-settings.json` 的配置模型。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FnOsSettings {
    /// 歌曲正式保存目录（飞牛 NAS 音乐文件夹，例如 `/vol1/1000/Music`）。
    #[serde(default = "default_save_dir")]
    pub save_dir: String,
    /// 默认保存音质（如 `臻品母带`、`超清母带`、`hires`、`flac`、`320kmp3`）。
    #[serde(default = "default_quality")]
    pub default_quality: String,
    /// 目标音质不可用时是否自动按序降级到最高可用音质。
    #[serde(default = "default_true")]
    pub auto_downgrade: bool,
    /// 用户自定义的音质降级顺序（包含全部 19 档音质，从首选音质所在位置向后依次尝试）。
    #[serde(default = "default_quality_downgrade_order")]
    pub quality_downgrade_order: Vec<String>,
    /// 自动降级时跳过（不启用）的音质档位列表。
    #[serde(default)]
    pub disabled_qualities: Vec<String>,
    /// 用户选择排除的音频文件后缀名列表（如 `["ape", "mp3", "ogg"]`，不带点的小写扩展名）。
    #[serde(default)]
    pub excluded_extensions: Vec<String>,
    /// 启用的音源平台列表（按优先级排序：`kuwo`, `qqmusic`, `netease`, `kugou`, `migu`）。
    #[serde(default = "default_platforms")]
    pub enabled_platforms: Vec<String>,
    /// 自定义音源（洛雪 JS / 第三方 HTTP API）与原生直连的调用优先级：
    /// - `native_first`（默认）：酷我及已登录平台优先原生直连解密母带，未登录或无 VIP 权限自动切换自定义音源；
    /// - `custom_first`：优先调用已启用的自定义音源，不支持该档位或失败时回退原生直连。
    #[serde(default = "default_custom_source_priority")]
    pub custom_source_priority: String,
    /// 在飞牛音乐中点击「收藏 ♥」时自动按默认音质解密保存到保存目录。
    #[serde(default = "default_true")]
    pub save_on_favorite: bool,
    /// 在线播放时是否自动保存（默认关闭：日常点播仅走临时流/缓存，不写入正式目录）。
    #[serde(default = "default_false")]
    pub save_on_play: bool,
    /// 搜索结果歌名前显示音源与最高音质前缀（如 `[酷我·臻品母带] `，落盘与标签自动去除）。
    #[serde(default = "default_true")]
    pub show_source_prefix: bool,
    /// 文件命名模板，支持 `{song}`, `{artist}`, `{album}`, `{quality}`。
    #[serde(default = "default_naming_template")]
    pub naming_template: String,
    /// 多歌手分隔符。
    #[serde(default = "default_artist_separator")]
    pub artist_separator: String,
    /// 下载完成后将封面、歌词与元数据标签写入音频文件（推荐开启以便飞牛音乐扫描识别）。
    #[serde(default = "default_true")]
    pub write_metadata: bool,
    /// 下载时同步生成同名 `.lrc` 歌词文件。
    #[serde(default = "default_false")]
    pub download_lrc: bool,
    /// 重名文件处理策略：`cancel`（跳过已存在）、`overwrite`（覆盖）、`rename`（保留两份）。
    #[serde(default = "default_duplicate_strategy")]
    pub duplicate_strategy: String,
    /// 最大并发下载任务数（1..=10）。
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent: u32,
    /// 单次搜索每个平台拉取的最大条数（5..=50）。
    #[serde(default = "default_search_limit")]
    pub search_limit_per_platform: u32,
    /// 飞牛音乐显式分页请求（如手机 App 或分页列表）是否启用在线深分页增量取页。
    #[serde(default = "default_true")]
    pub feiniu_search_deep_page: bool,
    /// 飞牛音乐官方网页版单曲无参搜索单次返回的最大合计条数（15..=200，默认 60）。
    #[serde(default = "default_feiniu_search_result_limit")]
    pub feiniu_search_result_limit: u32,
    /// 是否启用搜索结果文件大小过滤（0 耗时利用搜索响应自带的 `size` 元数据筛除低体积/低码率曲目，默认关闭）。
    #[serde(default = "default_false")]
    pub search_size_filter_enabled: bool,
    /// 搜索结果最小文件体积阈值（单位 MB，1.0..=500.0，默认 30.0 MB）。
    #[serde(default = "default_search_min_size_mb")]
    pub search_min_size_mb: f64,
    /// 是否在飞牛音乐「歌单」中启用「每日推荐」歌单。
    #[serde(default = "default_true")]
    pub daily_recommend_enabled: bool,
    /// 每日推荐音源平台：仅允许已认证登录的 `netease` / `qqmusic` / `kugou`（未选定或未登录时为 `""`）。
    #[serde(default = "default_daily_recommend_platform")]
    pub daily_recommend_platform: String,
    /// 是否在飞牛音乐「歌单」中注入「⬇ 下载无损到曲库」快捷投递歌单（解决飞牛音乐 Web 无下载按钮痛点）。
    #[serde(default = "default_true")]
    pub enable_download_playlist: bool,
    /// 将在线歌曲添加到任意飞牛本地歌单时是否同时自动触发下载落盘。
    #[serde(default = "default_false")]
    pub save_on_add_to_playlist: bool,
    /// 下载完成后是否自动清空下载记录（同时同步清空飞牛音乐「⬇ 下载无损到曲库」歌单内的记录）。
    #[serde(default = "default_true")]
    pub clear_after_download: bool,
}

impl Default for FnOsSettings {
    fn default() -> Self {
        Self {
            save_dir: default_save_dir(),
            default_quality: default_quality(),
            auto_downgrade: true,
            quality_downgrade_order: default_quality_downgrade_order(),
            disabled_qualities: Vec::new(),
            excluded_extensions: Vec::new(),
            enabled_platforms: default_platforms(),
            custom_source_priority: default_custom_source_priority(),
            save_on_favorite: true,
            save_on_play: false,
            show_source_prefix: true,
            naming_template: default_naming_template(),
            artist_separator: default_artist_separator(),
            write_metadata: true,
            download_lrc: false,
            duplicate_strategy: default_duplicate_strategy(),
            max_concurrent: default_max_concurrent(),
            search_limit_per_platform: default_search_limit(),
            feiniu_search_deep_page: true,
            feiniu_search_result_limit: default_feiniu_search_result_limit(),
            search_size_filter_enabled: false,
            search_min_size_mb: default_search_min_size_mb(),
            daily_recommend_enabled: true,
            daily_recommend_platform: default_daily_recommend_platform(),
            enable_download_playlist: true,
            save_on_add_to_playlist: false,
            clear_after_download: true,
        }
    }
}

impl FnOsSettings {
    pub fn sanitize(&mut self, fallback_dir: &Path) {
        self.save_dir = self.save_dir.trim().to_string();
        if self.save_dir.is_empty() || !Path::new(&self.save_dir).is_absolute() {
            self.save_dir = fallback_dir.to_string_lossy().to_string();
        }
        if !ALL_QUALITIES.contains(&self.default_quality.as_str()) {
            self.default_quality = default_quality();
        }

        // 归一化音质降级顺序：保留已知合法音质并按用户指定顺序去重，缺失的新档位自动补齐到末尾
        let mut clean_order = Vec::with_capacity(ALL_QUALITIES.len());
        for q in &self.quality_downgrade_order {
            let trimmed = q.trim();
            if ALL_QUALITIES.contains(&trimmed) && !clean_order.iter().any(|x| x == trimmed) {
                clean_order.push(trimmed.to_string());
            }
        }
        for &q in ALL_QUALITIES {
            if !clean_order.iter().any(|x| x == q) {
                clean_order.push(q.to_string());
            }
        }
        self.quality_downgrade_order = clean_order;

        // 归一化禁用的降级档位（首选音质自身不可被标为禁用）
        let mut clean_disabled = Vec::new();
        for q in &self.disabled_qualities {
            let trimmed = q.trim();
            if ALL_QUALITIES.contains(&trimmed)
                && trimmed != self.default_quality
                && !clean_disabled.iter().any(|x| x == trimmed)
            {
                clean_disabled.push(trimmed.to_string());
            }
        }
        self.disabled_qualities = clean_disabled;

        // 归一化排除的音频文件后缀
        let mut clean_exts = Vec::new();
        for ext in &self.excluded_extensions {
            let norm = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if ALL_AUDIO_EXTENSIONS.contains(&norm.as_str()) && !clean_exts.contains(&norm) {
                clean_exts.push(norm);
            }
        }
        self.excluded_extensions = clean_exts;

        self.enabled_platforms.retain(|p| SUPPORTED_PLATFORMS.contains(&p.as_str()));
        let mut dedup = Vec::new();
        for p in &self.enabled_platforms {
            if !dedup.contains(p) {
                dedup.push(p.clone());
            }
        }
        if dedup.is_empty() {
            dedup = vec!["kuwo".to_string()];
        }
        self.enabled_platforms = dedup;

        self.naming_template = self.naming_template.trim().to_string();
        if self.naming_template.is_empty() {
            self.naming_template = default_naming_template();
        }
        if self.artist_separator.is_empty() {
            self.artist_separator = default_artist_separator();
        }
        if !matches!(
            self.duplicate_strategy.as_str(),
            "cancel" | "overwrite" | "rename"
        ) {
            self.duplicate_strategy = "cancel".to_string();
        }
        self.max_concurrent = self.max_concurrent.clamp(1, 10);
        self.search_limit_per_platform = self.search_limit_per_platform.clamp(5, 50);
        self.feiniu_search_result_limit = self.feiniu_search_result_limit.clamp(15, 300);
        if !self.search_min_size_mb.is_finite() || self.search_min_size_mb <= 0.0 {
            self.search_min_size_mb = default_search_min_size_mb();
        }
        self.search_min_size_mb = (self.search_min_size_mb.clamp(1.0, 500.0) * 10.0).round() / 10.0;
        if !DAILY_RECOMMEND_PLATFORMS.contains(&self.daily_recommend_platform.as_str()) {
            self.daily_recommend_platform = default_daily_recommend_platform();
        }
        if !CUSTOM_SOURCE_PRIORITIES.contains(&self.custom_source_priority.as_str()) {
            self.custom_source_priority = default_custom_source_priority();
        }
    }

    pub fn to_core_settings_json(&self) -> Value {
        json!({
            "downloadDir": self.save_dir,
            "defaultQuality": self.default_quality,
            "autoDowngrade": self.auto_downgrade,
            "qualityDowngradeOrder": self.quality_downgrade_order,
            "disabledQualities": self.disabled_qualities,
            "excludedExtensions": self.excluded_extensions,
            "namingTemplate": self.naming_template,
            "artistSeparator": self.artist_separator,
            "writeMetadata": self.write_metadata,
            "downloadLrc": self.download_lrc,
            "duplicateStrategy": self.duplicate_strategy,
            "maxConcurrent": self.max_concurrent,
            "coverQuality": "original",
        })
    }

    /// 判断某个具体品质文件名是否命中了用户排除的后缀名（同时检查源后缀如 `.mflac`/`.mgg` 与解密落盘后缀如 `.flac`/`.ogg`）。
    pub fn is_filename_excluded(&self, filename: &str) -> bool {
        if self.excluded_extensions.is_empty() {
            return false;
        }
        let raw_ext = Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .unwrap_or_default();
        if raw_ext.is_empty() {
            return false;
        }
        let out_ext = map_decrypted_extension(&raw_ext);
        self.excluded_extensions
            .iter()
            .any(|ex| ex == &raw_ext || ex == out_ext)
    }

    /// 按用户当前自定义的降级顺序挑选曲目展示用的最高优先音质。
    pub fn select_preferred_top_quality<'a>(&self, qualities: &'a [QualityItem]) -> Option<&'a QualityItem> {
        for tier in &self.quality_downgrade_order {
            if !self.disabled_qualities.iter().any(|d| d == tier) {
                if let Some(q) = qualities.iter().find(|item| &item.quality == tier) {
                    return Some(q);
                }
            }
        }
        for tier in &self.quality_downgrade_order {
            if let Some(q) = qualities.iter().find(|item| &item.quality == tier) {
                return Some(q);
            }
        }
        qualities.first()
    }

    /// 当前生效的搜索结果最小文件大小阈值（字节）；未开启大小过滤时返回 `0`。
    pub fn effective_search_min_size_bytes(&self) -> u64 {
        if self.search_size_filter_enabled && self.search_min_size_mb.is_finite() && self.search_min_size_mb > 0.0 {
            (self.search_min_size_mb * 1024.0 * 1024.0).round() as u64
        } else {
            0
        }
    }

    /// 根据排除后缀过滤曲目的可用音质；若该歌曲所有音质后缀均被排除则返回 `None`（直接排除该歌曲）。
    pub fn filter_track_entry(&self, mut entry: OnlineTrackEntry) -> Option<OnlineTrackEntry> {
        if !self.excluded_extensions.is_empty() {
            entry
                .qualities
                .retain(|q| !self.is_filename_excluded(&q.filename));
            if entry.qualities.is_empty() {
                return None;
            }
        }
        if let Some(top) = self.select_preferred_top_quality(&entry.qualities) {
            entry.top_quality = top.quality.clone();
        }
        Some(entry)
    }

    /// 搜索链路专用过滤：先执行排除后缀过滤，再按可选开启的「最小文件大小阈值（0 耗时元数据筛选）」过滤曲目。
    /// 保留曲目内其余档位不变以确保飞牛音乐轻量在线试听不受影响，同时将展示的 `top_quality` 对齐到满足体积阈值的最高优先档位。
    pub fn filter_search_track_entry(&self, entry: OnlineTrackEntry) -> Option<OnlineTrackEntry> {
        let mut entry = self.filter_track_entry(entry)?;
        let min_bytes = self.effective_search_min_size_bytes();
        if min_bytes > 0 {
            let has_any_enabled = entry
                .qualities
                .iter()
                .any(|q| !self.disabled_qualities.iter().any(|d| d == &q.quality));
            let matched_top = self
                .quality_downgrade_order
                .iter()
                .filter(|tier| {
                    !has_any_enabled || !self.disabled_qualities.iter().any(|d| d == *tier)
                })
                .find_map(|tier| {
                    entry
                        .qualities
                        .iter()
                        .find(|q| &q.quality == tier && q.size >= min_bytes)
                })
                .or_else(|| {
                    entry.qualities.iter().find(|q| {
                        (!has_any_enabled
                            || !self.disabled_qualities.iter().any(|d| d == &q.quality))
                            && q.size >= min_bytes
                    })
                });
            match matched_top {
                Some(top) => {
                    entry.top_quality = top.quality.clone();
                }
                None => return None,
            }
        }
        Some(entry)
    }

    /// 针对不同平台映射等效的起始请求音质：
    /// 仅在不跨过用户显式排在中间的其他音质档位时，将 `臻品母带` 与网易云 `超清母带` 互相对齐。
    pub fn effective_desired_quality(&self, platform: &str) -> String {
        let pos_zhenpin = self
            .quality_downgrade_order
            .iter()
            .position(|q| q == "臻品母带");
        let pos_chaoqing = self
            .quality_downgrade_order
            .iter()
            .position(|q| q == "超清母带");

        if platform == "netease"
            && self.default_quality == "臻品母带"
            && !self.disabled_qualities.iter().any(|q| q == "超清母带")
        {
            let adjacent_or_higher = match (pos_zhenpin, pos_chaoqing) {
                (Some(pz), Some(pc)) => pc <= pz + 1,
                _ => true,
            };
            if !self.auto_downgrade || adjacent_or_higher {
                return "超清母带".to_string();
            }
        } else if platform != "netease"
            && self.default_quality == "超清母带"
            && !self.disabled_qualities.iter().any(|q| q == "臻品母带")
        {
            let adjacent_or_higher = match (pos_chaoqing, pos_zhenpin) {
                (Some(pc), Some(pz)) => pz <= pc + 1,
                _ => true,
            };
            if !self.auto_downgrade || adjacent_or_higher {
                return "臻品母带".to_string();
            }
        }
        self.default_quality.clone()
    }
}

static VOL_PATH_RE: Lazy<regex::Regex> =
    Lazy::new(|| regex::Regex::new(r#"/vol[0-9]+/[^\x00-\x1f\x7f"'<>|*?]{1,200}"#).unwrap());
static DETECTED_DIRS_CACHE: Lazy<Mutex<Option<(Instant, Vec<String>)>>> =
    Lazy::new(|| Mutex::new(None));

const DB_SNIFF_MAX_BYTES: u64 = 4 * 1024 * 1024;
const DB_SNIFF_MAX_DIR_PROBES: usize = 64;
const DETECTED_DIRS_CACHE_TTL: Duration = Duration::from_secs(60);

fn strip_audio_file_to_parent(candidate: &str) -> &str {
    let p = Path::new(candidate);
    let is_audio = p
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "flac"
                    | "mflac"
                    | "mp3"
                    | "wav"
                    | "ape"
                    | "ogg"
                    | "mgg"
                    | "m4a"
                    | "aac"
                    | "wma"
                    | "dsf"
                    | "dff"
            )
        });
    if is_audio {
        p.parent()
            .and_then(|par| par.to_str())
            .filter(|s| s.starts_with("/vol"))
            .unwrap_or(candidate)
    } else {
        candidate
    }
}

/// 自动探测飞牛 NAS 上常见的音乐库路径（带限流读取与 60s 内存缓存，防止大曲库阻塞冷启动或状态接口）。
pub fn detect_fnos_music_dirs() -> Vec<String> {
    if let Ok(guard) = DETECTED_DIRS_CACHE.lock() {
        if let Some((ts, cached)) = guard.as_ref() {
            if ts.elapsed() < DETECTED_DIRS_CACHE_TTL {
                return cached.clone();
            }
        }
    }

    let mut found = Vec::new();

    // 1. 尝试从飞牛 trim.music SQLite 数据库头部只读嗅探 `/vol...` 路径字符串（上限 4 MiB，无需依赖 libsqlite）
    let db_candidates = [
        "/usr/local/apps/@appdata/trim.music/db/music.db",
        "/usr/trim/var/trim_music/music.db",
        "/var/apps/trim.music/var/music.db",
        "/var/lib/trim.music/music.db",
    ];
    let mut probed = HashSet::new();
    for db_path in db_candidates {
        if let Ok(file) = std::fs::File::open(db_path) {
            let mut bytes = Vec::new();
            if file.take(DB_SNIFF_MAX_BYTES).read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                let text = String::from_utf8_lossy(&bytes);
                for mat in VOL_PATH_RE.find_iter(&text) {
                    if probed.len() >= DB_SNIFF_MAX_DIR_PROBES {
                        break;
                    }
                    let raw_cand = mat.as_str().trim_end_matches('/');
                    let dir_cand = strip_audio_file_to_parent(raw_cand).trim_end_matches('/');
                    if dir_cand.len() <= "/vol1".len() || !probed.insert(dir_cand.to_string()) {
                        continue;
                    }
                    if Path::new(dir_cand).is_dir() && !found.iter().any(|x| x == dir_cand) {
                        found.push(dir_cand.to_string());
                    }
                }
            }
        }
    }

    // 2. 扫描 `/vol1` ~ `/vol9` 下的常见用户音乐目录
    for vol_idx in 1..=9 {
        let vol_root = PathBuf::from(format!("/vol{vol_idx}"));
        if !vol_root.is_dir() {
            continue;
        }
        for sub in ["Music", "music", "音乐", "media/Music", "media/music"] {
            let p = vol_root.join(sub);
            if p.is_dir() {
                let s = p.to_string_lossy().to_string();
                if !found.contains(&s) {
                    found.push(s);
                }
            }
        }
        // 飞牛用户主目录形如 `/vol1/1000/Music` 或 `/vol1/1001/音乐`
        if let Ok(entries) = std::fs::read_dir(&vol_root) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str.starts_with('@') || name_str.starts_with('.') {
                    continue;
                }
                for sub in ["Music", "music", "音乐"] {
                    let p = entry.path().join(sub);
                    if p.is_dir() {
                        let s = p.to_string_lossy().to_string();
                        if !found.contains(&s) {
                            found.push(s);
                        }
                    }
                }
            }
        }
    }

    if let Ok(mut guard) = DETECTED_DIRS_CACHE.lock() {
        *guard = Some((Instant::now(), found.clone()));
    }
    found
}

pub fn detect_default_fnos_music_dir() -> String {
    if let Some(first) = detect_fnos_music_dirs().into_iter().next() {
        return first;
    }
    if Path::new("/vol1").is_dir() {
        return "/vol1/1000/Music".to_string();
    }
    std::env::temp_dir()
        .join("hotmusic-downloads")
        .to_string_lossy()
        .to_string()
}

pub struct FnOsEnvironment {
    settings: RwLock<FnOsSettings>,
    settings_path: PathBuf,
    fallback_download_dir: PathBuf,
}

impl FnOsEnvironment {
    pub fn load(data_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| format!("创建数据目录失败 ({}): {e}", data_dir.display()))?;
        let settings_path = data_dir.join("fnos-settings.json");

        // 优先加载现有配置文件；若配置异常损坏（如断电截断或手工编辑转义错误），自动备份并回退默认配置，防止服务无法启动导致桌面 502
        let loaded_opt: Option<FnOsSettings> = match std::fs::read_to_string(&settings_path) {
            Ok(raw) if raw.trim().is_empty() => {
                log::warn!(
                    "配置文件 {} 为空，将自动重建默认配置",
                    settings_path.display()
                );
                None
            }
            Ok(raw) => match serde_json::from_str::<FnOsSettings>(&raw) {
                Ok(parsed) => Some(parsed),
                Err(e) => {
                    let bak = data_dir.join("fnos-settings.json.bak");
                    let _ = std::fs::remove_file(&bak);
                    let _ = std::fs::rename(&settings_path, &bak);
                    log::warn!(
                        "解析配置文件失败 ({e})，已备份至 {} 并自动恢复默认配置",
                        bak.display()
                    );
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                log::warn!(
                    "读取配置文件 {} 失败 ({e})，回退内存默认配置",
                    settings_path.display()
                );
                None
            }
        };

        // 仅在尚未配置有效绝对保存目录时才探测飞牛默认曲库目录，避免常规重启做无谓磁盘扫描
        let has_valid_save_dir = loaded_opt
            .as_ref()
            .is_some_and(|s| !s.save_dir.trim().is_empty() && Path::new(s.save_dir.trim()).is_absolute());

        let fallback_download_dir = if has_valid_save_dir {
            if Path::new("/vol1").is_dir() {
                PathBuf::from("/vol1/1000/Music")
            } else {
                data_dir.join("downloads")
            }
        } else if Path::new("/vol1").is_dir() {
            PathBuf::from(detect_default_fnos_music_dir())
        } else {
            data_dir.join("downloads")
        };

        let mut settings = loaded_opt.unwrap_or_else(|| FnOsSettings {
            save_dir: fallback_download_dir.to_string_lossy().to_string(),
            ..FnOsSettings::default()
        });
        settings.sanitize(&fallback_download_dir);
        let _ = std::fs::create_dir_all(&settings.save_dir);

        let env = Self {
            settings: RwLock::new(settings),
            settings_path,
            fallback_download_dir,
        };
        if let Err(e) = env.persist(&env.get()) {
            log::warn!("启动时持久化归一化配置提示: {e}");
        }
        Ok(env)
    }

    pub fn get(&self) -> FnOsSettings {
        self.settings.read().unwrap().clone()
    }

    pub fn update(&self, mut next: FnOsSettings) -> Result<FnOsSettings, String> {
        next.sanitize(&self.fallback_download_dir);
        std::fs::create_dir_all(&next.save_dir)
            .map_err(|e| format!("无法创建或访问保存目录 '{}': {e}", next.save_dir))?;
        // 验证目录真实可写
        let probe = Path::new(&next.save_dir).join(format!(
            ".hotmusic_write_probe_{:x}",
            rand::random::<u32>()
        ));
        std::fs::write(&probe, b"ok")
            .map_err(|e| format!("保存目录 '{}' 无写入权限: {e}", next.save_dir))?;
        let _ = std::fs::remove_file(&probe);

        self.persist(&next)?;
        *self.settings.write().unwrap() = next.clone();
        Ok(next)
    }

    pub fn persist_sanitized(&self, mut next: FnOsSettings) -> Result<FnOsSettings, String> {
        next.sanitize(&self.fallback_download_dir);
        self.persist(&next)?;
        *self.settings.write().unwrap() = next.clone();
        Ok(next)
    }

    fn persist(&self, settings: &FnOsSettings) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(settings)
            .map_err(|e| format!("序列化设置失败: {e}"))?;
        let tmp = self.settings_path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes).map_err(|e| format!("写入设置临时文件失败: {e}"))?;
        #[cfg(windows)]
        if self.settings_path.exists() {
            std::fs::copy(&tmp, &self.settings_path)
                .map_err(|e| format!("更新设置文件失败: {e}"))?;
            let _ = std::fs::remove_file(&tmp);
            return Ok(());
        }
        std::fs::rename(&tmp, &self.settings_path)
            .map_err(|e| format!("保存设置文件失败: {e}"))?;
        Ok(())
    }
}

impl DownloadConfigProvider for FnOsEnvironment {
    fn current(&self) -> DownloadConfig {
        let s = self.settings.read().unwrap();
        DownloadConfig {
            download_dir: s.save_dir.clone(),
            naming_template: s.naming_template.clone(),
            saf_folder_uri: None,
            write_metadata: s.write_metadata,
            cover_quality: CoverQuality::Original,
            download_lrc: s.download_lrc,
            download_lrc_format: LyricFormat::Lrc,
            download_lrc_translation: true,
            lyric_romanization: false,
            download_cover: false,
        }
    }
}

impl TaskEnvironment for FnOsEnvironment {
    fn task_rules(&self) -> TaskRules {
        let s = self.settings.read().unwrap();
        TaskRules::from_settings(&s.to_core_settings_json())
    }

    fn download_config(&self) -> DownloadConfig {
        self.current()
    }

    fn file_exists(&self, path: &str, is_saf: bool, _saf_folder_uri: Option<&str>) -> bool {
        !is_saf && Path::new(path).exists()
    }

    fn file_len(&self, path: &str, is_saf: bool) -> Option<u64> {
        if is_saf {
            None
        } else {
            std::fs::metadata(path).ok().map(|m| m.len())
        }
    }

    fn existing_download(&self, _song: &SongInput) -> Result<Option<String>, String> {
        Ok(None)
    }
}
