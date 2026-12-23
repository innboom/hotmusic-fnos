//! 飞牛音乐扩展配置管理：保存目录、默认保存音质、启用音源、落盘触发策略等。

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use hotdownloader_core::download::config::{CoverQuality, DownloadConfig, DownloadConfigProvider, LyricFormat};
use hotdownloader_core::task::contract::SongInput;
use hotdownloader_core::task::rules::TaskRules;
use hotdownloader_core::task::service::TaskEnvironment;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// HotDownloader 核心支持的全部 19 档音质（从高到低排列）。
pub const ALL_QUALITIES: &[&str] = &[
    "超清母带",
    "沉浸环绕声",
    "高清环绕声",
    "臻品母带",
    "臻品全景声 7.1.4",
    "臻品全景声 5.1",
    "臻品全景声",
    "hires",
    "flac",
    "ape",
    "320kmp3",
    "128kmp3",
    "300kogg",
    "192kogg",
    "100kogg",
    "96kogg",
    "192kaac",
    "96kaac",
    "48kaac",
];

pub const SUPPORTED_PLATFORMS: &[&str] = &["kuwo", "qqmusic", "netease", "kugou"];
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

fn default_daily_recommend_platform() -> String {
    String::new()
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
    /// 启用的音源平台列表（按优先级排序：`kuwo`, `qqmusic`, `netease`, `kugou`）。
    #[serde(default = "default_platforms")]
    pub enabled_platforms: Vec<String>,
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
    /// 单次搜索每个平台拉取的最大条数（5..=30）。
    #[serde(default = "default_search_limit")]
    pub search_limit_per_platform: u32,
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
            enabled_platforms: default_platforms(),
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
        self.search_limit_per_platform = self.search_limit_per_platform.clamp(5, 30);
        if !DAILY_RECOMMEND_PLATFORMS.contains(&self.daily_recommend_platform.as_str()) {
            self.daily_recommend_platform = default_daily_recommend_platform();
        }
    }

    pub fn to_core_settings_json(&self) -> Value {
        // 如果用户选择了 `臻品母带`，为了让网易云也能匹配到最高档 `超清母带`，
        // 当 default_quality 为 `臻品母带` 且开启自动降级时，顺序表保持从 `超清母带` 或 `臻品母带` 向下。
        json!({
            "downloadDir": self.save_dir,
            "defaultQuality": self.default_quality,
            "autoDowngrade": self.auto_downgrade,
            "namingTemplate": self.naming_template,
            "artistSeparator": self.artist_separator,
            "writeMetadata": self.write_metadata,
            "downloadLrc": self.download_lrc,
            "duplicateStrategy": self.duplicate_strategy,
            "maxConcurrent": self.max_concurrent,
            "coverQuality": "original",
        })
    }

    /// 针对不同平台映射等效的起始请求音质：
    /// 例如用户设为 `臻品母带`（QQ/酷我最高档），在网易云上自动对齐为 `超清母带`，避免漏掉网易母带档。
    pub fn effective_desired_quality(&self, platform: &str) -> String {
        if platform == "netease" && self.default_quality == "臻品母带" {
            return "超清母带".to_string();
        }
        self.default_quality.clone()
    }
}

/// 自动探测飞牛 NAS 上常见的音乐库路径。
pub fn detect_fnos_music_dirs() -> Vec<String> {
    let mut found = Vec::new();

    // 1. 尝试从飞牛 trim.music SQLite 数据库中只读嗅探 `/vol...` 路径字符串（无需依赖 libsqlite）
    let db_candidates = [
        "/usr/local/apps/@appdata/trim.music/db/music.db",
        "/usr/trim/var/trim_music/music.db",
        "/var/apps/trim.music/var/music.db",
        "/var/lib/trim.music/music.db",
    ];
    let vol_re = regex::Regex::new(r#"/vol[0-9]+/[^\x00-\x1f\x7f"'<>|*?]{1,200}"#).unwrap();
    for db_path in db_candidates {
        if let Ok(bytes) = std::fs::read(db_path) {
            let text = String::from_utf8_lossy(&bytes);
            for mat in vol_re.find_iter(&text) {
                let candidate = mat.as_str().trim_end_matches('/').to_string();
                if Path::new(&candidate).is_dir() && !found.contains(&candidate) {
                    found.push(candidate);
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
        let fallback_download_dir = if Path::new("/vol1").is_dir() {
            PathBuf::from(detect_default_fnos_music_dir())
        } else {
            data_dir.join("downloads")
        };
        let settings_path = data_dir.join("fnos-settings.json");
        let mut settings = match std::fs::read_to_string(&settings_path) {
            Ok(raw) => serde_json::from_str::<FnOsSettings>(&raw)
                .map_err(|e| format!("解析配置文件失败: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => FnOsSettings {
                save_dir: fallback_download_dir.to_string_lossy().to_string(),
                ..FnOsSettings::default()
            },
            Err(e) => return Err(format!("读取配置文件失败: {e}")),
        };
        settings.sanitize(&fallback_download_dir);
        let _ = std::fs::create_dir_all(&settings.save_dir);

        let env = Self {
            settings: RwLock::new(settings),
            settings_path,
            fallback_download_dir,
        };
        env.persist(&env.get())?;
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
