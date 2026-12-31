//! GitHub Releases 新版本检测模块（针对 `innboom/hotmusic-fnos`）。
//!
//! 特性：
//! - **双通道容错检测**：优先请求 GitHub 官方 REST API (`api.github.com/repos/.../releases/latest`) 获取完整更新日志与 `.fpk` 附件大小；
//!   当家庭宽带触发 GitHub API 匿名限流（HTTP 403/429）或 API 域名超时时，自动回退通过 `github.com/.../releases/latest` 的 `302 Location` 响应头零配额提取最新 Tag 并拼接对应架构 `.fpk` 下载地址。
//! - **自动匹配当前飞牛 NAS 架构**：编译期识别 `x86_64` (`x86`) 与 `aarch64` (`arm`)，自动推荐当前设备对应的 `.fpk` 安装包。
//! - **内存缓存与静默非阻塞**：自动检查结果缓存 30 分钟（失败缓存 10 分钟），绝不阻塞管理界面加载；支持手动强制刷新。

use std::sync::RwLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::registry::now_secs;

pub const DEFAULT_GITHUB_REPO: &str = "innboom/hotmusic-fnos";
const CACHE_TTL_OK: Duration = Duration::from_secs(30 * 60);
const CACHE_TTL_ERR: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseAssetInfo {
    pub name: String,
    pub download_url: String,
    pub size: u64,
    /// `"x86"` | `"arm"` | `"other"`
    pub platform: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheckResult {
    pub repo: String,
    pub current_version: String,
    /// 当前运行二进制对应的飞牛平台架构：`"x86"` 或 `"arm"`
    pub current_platform: String,
    pub latest_version: Option<String>,
    pub latest_tag: Option<String>,
    pub has_update: bool,
    pub release_title: String,
    pub release_notes: String,
    pub release_url: String,
    pub published_at: String,
    pub recommended_asset: Option<ReleaseAssetInfo>,
    pub assets: Vec<ReleaseAssetInfo>,
    pub checked_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_error: Option<String>,
}

pub fn current_fnos_platform() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" | "arm" => "arm",
        _ => "x86",
    }
}

fn classify_asset_platform(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    if !lower.ends_with(".fpk") {
        return "other";
    }
    if lower.contains("-arm") || lower.contains("aarch64") || lower.contains("arm64") {
        "arm"
    } else if lower.contains("-x86") || lower.contains("amd64") || lower.contains("x86_64") {
        "x86"
    } else {
        // 兼容早期未带架构后缀的 x86 .fpk 包
        "x86"
    }
}

/// 解析形如 `"v1.5.0"`、`"1.5.0"`、`"v1.5.1-beta.1"` 的语义化版本号并比较 `latest > current`。
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    fn parse_semver(raw: &str) -> Option<(u64, u64, u64, Option<String>)> {
        let trimmed = raw.trim().trim_start_matches(['v', 'V']);
        if trimmed.is_empty() {
            return None;
        }
        let (core, pre) = match trimmed.split_once('-') {
            Some((c, p)) => (c, Some(p.trim().to_string()).filter(|s| !s.is_empty())),
            None => (trimmed, None),
        };
        let core = core.split('+').next().unwrap_or(core);
        let mut parts = core.split('.');
        let major = parts.next()?.parse::<u64>().ok()?;
        let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
        let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
        Some((major, minor, patch, pre))
    }

    let Some((cmaj, cmin, cpat, cpre)) = parse_semver(current) else {
        return false;
    };
    let Some((lmaj, lmin, lpat, lpre)) = parse_semver(latest) else {
        return false;
    };

    match (lmaj, lmin, lpat).cmp(&(cmaj, cmin, cpat)) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => {
            // 同主版本号下：正式版 (None) 高于预发布版 (Some)
            match (&cpre, &lpre) {
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(cp), Some(lp)) => lp > cp,
                (None, None) => false,
            }
        }
    }
}

pub fn normalize_version_str(tag_or_ver: &str) -> String {
    tag_or_ver.trim().trim_start_matches(['v', 'V']).to_string()
}

pub struct UpdateChecker {
    repo: String,
    api_base_override: Option<String>,
    web_base_override: Option<String>,
    cache: RwLock<Option<(Instant, UpdateCheckResult)>>,
}

impl UpdateChecker {
    pub fn new(repo: impl Into<String>) -> Self {
        let repo_str = repo.into();
        let clean_repo = if repo_str.trim().is_empty() {
            DEFAULT_GITHUB_REPO.to_string()
        } else {
            repo_str.trim().trim_matches('/').to_string()
        };
        Self {
            repo: clean_repo,
            api_base_override: None,
            web_base_override: None,
            cache: RwLock::new(None),
        }
    }

    pub fn from_env() -> Self {
        let repo = std::env::var("HOTMUSIC_GITHUB_REPO")
            .ok()
            .filter(|s| s.contains('/') && !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_GITHUB_REPO.to_string());
        Self::new(repo)
    }

    #[cfg(test)]
    pub fn with_test_endpoints(repo: &str, api_base: String, web_base: String) -> Self {
        Self {
            repo: repo.to_string(),
            api_base_override: Some(api_base),
            web_base_override: Some(web_base),
            cache: RwLock::new(None),
        }
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }

    /// 读取当前内存缓存（不发起网络请求，供 `/api/status` 零延迟返回）。
    pub fn peek_cached(&self) -> UpdateCheckResult {
        if let Some((_, cached)) = self.cache.read().unwrap().as_ref() {
            return cached.clone();
        }
        self.empty_baseline(None)
    }

    fn empty_baseline(&self, err: Option<String>) -> UpdateCheckResult {
        let web_base = self
            .web_base_override
            .as_deref()
            .unwrap_or("https://github.com");
        UpdateCheckResult {
            repo: self.repo.clone(),
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            current_platform: current_fnos_platform().to_string(),
            latest_version: None,
            latest_tag: None,
            has_update: false,
            release_title: String::new(),
            release_notes: String::new(),
            release_url: format!("{web_base}/{}/releases", self.repo),
            published_at: String::new(),
            recommended_asset: None,
            assets: Vec::new(),
            checked_at: now_secs(),
            check_error: err,
        }
    }

    /// 检查 GitHub 最新 Release（`force = false` 时命中有效缓存直接返回）。
    pub async fn check(&self, force: bool) -> UpdateCheckResult {
        if !force {
            if let Some((ts, cached)) = self.cache.read().unwrap().as_ref() {
                let ttl = if cached.check_error.is_none() {
                    CACHE_TTL_OK
                } else {
                    CACHE_TTL_ERR
                };
                if ts.elapsed() < ttl {
                    return cached.clone();
                }
            }
        }

        let result = match self.fetch_via_github_api().await {
            Ok(res) => res,
            Err(api_err) => match self.fetch_via_release_redirect().await {
                Ok(res) => res,
                Err(web_err) => {
                    log::debug!(
                        "检查 GitHub 更新暂不可达 (API: {api_err}; Web: {web_err})"
                    );
                    self.empty_baseline(Some(format!("无法连接 GitHub 检查更新：{api_err}")))
                }
            },
        };

        *self.cache.write().unwrap() = Some((Instant::now(), result.clone()));
        result
    }

    async fn fetch_via_github_api(&self) -> Result<UpdateCheckResult, String> {
        let api_base = self
            .api_base_override
            .as_deref()
            .unwrap_or("https://api.github.com");
        let url = format!("{api_base}/repos/{}/releases/latest", self.repo);

        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(6))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))?;

        let resp = client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header(
                "User-Agent",
                format!("hotmusic-fnos/{}", env!("CARGO_PKG_VERSION")),
            )
            .send()
            .await
            .map_err(|e| format!("请求 GitHub API 失败: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!("GitHub API HTTP {}", resp.status().as_u16()));
        }

        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("解析 Release JSON 失败: {e}"))?;

        let tag_name = v["tag_name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Release 缺少 tag_name")?
            .to_string();
        let latest_ver = normalize_version_str(&tag_name);
        if latest_ver.is_empty() {
            return Err("Release 版本号为空".into());
        }

        let cur_ver = env!("CARGO_PKG_VERSION");
        let cur_plat = current_fnos_platform();
        let has_update = is_newer_version(cur_ver, &latest_ver);

        let mut assets = Vec::new();
        if let Some(arr) = v["assets"].as_array() {
            for item in arr {
                let name = item["name"].as_str().unwrap_or("").trim().to_string();
                let dl = item["browser_download_url"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if name.is_empty() || dl.is_empty() {
                    continue;
                }
                let size = item["size"].as_u64().unwrap_or(0);
                let plat = classify_asset_platform(&name).to_string();
                assets.push(ReleaseAssetInfo {
                    name,
                    download_url: dl,
                    size,
                    platform: plat,
                });
            }
        }

        let recommended_asset = assets
            .iter()
            .find(|a| a.platform == cur_plat)
            .cloned()
            .or_else(|| assets.iter().find(|a| a.name.ends_with(".fpk")).cloned());

        let web_base = self
            .web_base_override
            .as_deref()
            .unwrap_or("https://github.com");
        let release_url = v["html_url"]
            .as_str()
            .filter(|s| s.starts_with("http"))
            .map(str::to_string)
            .unwrap_or_else(|| format!("{web_base}/{}/releases/tag/{tag_name}", self.repo));

        let release_title = v["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&tag_name)
            .to_string();
        let release_notes = v["body"].as_str().unwrap_or("").trim().to_string();
        let published_at = v["published_at"].as_str().unwrap_or("").trim().to_string();

        Ok(UpdateCheckResult {
            repo: self.repo.clone(),
            current_version: cur_ver.to_string(),
            current_platform: cur_plat.to_string(),
            latest_version: Some(latest_ver),
            latest_tag: Some(tag_name),
            has_update,
            release_title,
            release_notes,
            release_url,
            published_at,
            recommended_asset,
            assets,
            checked_at: now_secs(),
            check_error: None,
        })
    }

    /// 零 API 配额兜底：通过 `https://github.com/<repo>/releases/latest` 的 `302 Location` 提取最新 Tag。
    async fn fetch_via_release_redirect(&self) -> Result<UpdateCheckResult, String> {
        let web_base = self
            .web_base_override
            .as_deref()
            .unwrap_or("https://github.com");
        let latest_url = format!("{web_base}/{}/releases/latest", self.repo);

        let no_redir = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(6))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))?;

        let resp = no_redir
            .get(&latest_url)
            .header(
                "User-Agent",
                format!("hotmusic-fnos/{}", env!("CARGO_PKG_VERSION")),
            )
            .send()
            .await
            .map_err(|e| format!("请求 GitHub Releases 页面失败: {e}"))?;

        if !resp.status().is_redirection() {
            return Err(format!("GitHub Releases 未返回重定向 (HTTP {})", resp.status().as_u16()));
        }

        let loc = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or("缺少 Location 响应头")?;

        let tag_name = loc
            .rsplit("/tag/")
            .next()
            .filter(|s| *s != loc && !s.trim().is_empty())
            .map(|s| s.split(['?', '#']).next().unwrap_or(s).trim().to_string())
            .ok_or_else(|| format!("无法从重定向地址解析版本标签: {loc}"))?;

        let latest_ver = normalize_version_str(&tag_name);
        if latest_ver.is_empty() {
            return Err("解析到的版本号为空".into());
        }

        let cur_ver = env!("CARGO_PKG_VERSION");
        let cur_plat = current_fnos_platform();
        let has_update = is_newer_version(cur_ver, &latest_ver);
        let release_url = format!("{web_base}/{}/releases/tag/{tag_name}", self.repo);

        let x86_name = format!("hotmusic-fnos-{latest_ver}-x86.fpk");
        let arm_name = format!("hotmusic-fnos-{latest_ver}-arm.fpk");
        let assets = vec![
            ReleaseAssetInfo {
                name: x86_name.clone(),
                download_url: format!(
                    "{web_base}/{}/releases/download/{tag_name}/{x86_name}",
                    self.repo
                ),
                size: 0,
                platform: "x86".into(),
            },
            ReleaseAssetInfo {
                name: arm_name.clone(),
                download_url: format!(
                    "{web_base}/{}/releases/download/{tag_name}/{arm_name}",
                    self.repo
                ),
                size: 0,
                platform: "arm".into(),
            },
        ];
        let recommended_asset = assets.iter().find(|a| a.platform == cur_plat).cloned();

        Ok(UpdateCheckResult {
            repo: self.repo.clone(),
            current_version: cur_ver.to_string(),
            current_platform: cur_plat.to_string(),
            latest_version: Some(latest_ver),
            latest_tag: Some(tag_name.clone()),
            has_update,
            release_title: format!("HotMusic 飞牛音乐无损扩展 {tag_name}"),
            release_notes: String::new(),
            release_url,
            published_at: String::new(),
            recommended_asset,
            assets,
            checked_at: now_secs(),
            check_error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn semver_comparison_handles_v_prefix_and_prereleases() {
        assert!(is_newer_version("1.4.4", "v1.5.0"));
        assert!(is_newer_version("1.5.0", "1.5.1"));
        assert!(is_newer_version("1.5.0", "v2.0.0"));
        assert!(is_newer_version("1.5.0-beta.1", "1.5.0"));
        assert!(!is_newer_version("1.5.0", "v1.5.0"));
        assert!(!is_newer_version("1.5.0", "v1.4.9"));
        assert!(!is_newer_version("1.5.0", "1.5.0-rc.1"));
    }

    #[tokio::test]
    async fn falls_back_to_302_redirect_when_github_api_is_rate_limited() {
        let api_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        api_listener.set_nonblocking(true).unwrap();

        let web_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let web_addr = web_listener.local_addr().unwrap();
        web_listener.set_nonblocking(true).unwrap();

        let t1 = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut s = loop {
                match api_listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            s.set_nonblocking(false).unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 12\r\nConnection: close\r\n\r\nrate limited");
        });

        let t2 = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut s = loop {
                match web_listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            s.set_nonblocking(false).unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{web_addr}/innboom/hotmusic-fnos/releases/tag/v9.8.7\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = s.write_all(resp.as_bytes());
        });

        let checker = UpdateChecker::with_test_endpoints(
            "innboom/hotmusic-fnos",
            format!("http://{api_addr}"),
            format!("http://{web_addr}"),
        );
        let res = checker.check(true).await;
        assert!(res.has_update);
        assert_eq!(res.latest_version.as_deref(), Some("9.8.7"));
        assert_eq!(res.latest_tag.as_deref(), Some("v9.8.7"));
        assert!(res.recommended_asset.is_some());
        let rec = res.recommended_asset.unwrap();
        assert!(rec.name.contains("9.8.7"));
        assert!(rec.name.ends_with(".fpk"));

        t1.join().unwrap();
        t2.join().unwrap();
    }
}
