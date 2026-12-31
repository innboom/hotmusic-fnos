//! 洛雪音乐 (`lxmusic` / `globalThis.lx`) 自定义 `.js` 音源沙箱与通用第三方 HTTP API 音源引擎。
//!
//! 纯 Rust 实现（基于 `boa_engine`），无 Node.js / Docker / C 交叉编译依赖，保持单静态二进制 `.fpk` 架构。

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use aes::{
    cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit},
    Aes128, Aes192, Aes256,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use boa_engine::{
    js_string, Context, JsArgs, JsNativeError, JsResult, JsValue, NativeFunction, Source,
};
use flate2::{
    read::{DeflateDecoder, GzDecoder, ZlibDecoder},
    write::ZlibEncoder,
    Compression,
};
use md5::{Digest, Md5};
use num_bigint::BigUint;
use rand::{Rng, RngCore};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use hotdownloader_core::platforms::Platform;

use crate::registry::{now_secs, OnlineTrackEntry};

const MAX_SCRIPT_BYTES: usize = 4 * 1024 * 1024; // 4 MiB 脚本体积上限（兼容多源内嵌聚合脚本）
const SANDBOX_STACK_BYTES: usize = 32 * 1024 * 1024; // 32 MiB 独立沙箱线程栈（防止深层混淆 AST 栈溢出，尤其在 musl 下）
const SANDBOX_INIT_TIMEOUT: Duration = Duration::from_secs(28);
const SANDBOX_ACTION_TIMEOUT: Duration = Duration::from_secs(18);
const SANDBOX_LOOP_LIMIT: u64 = 500_000_000;
const SANDBOX_RECURSION_LIMIT: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomSourceKind {
    LxScript,
    HttpApi,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LxPlatformCapability {
    /// 洛雪平台标识：`kw` | `kg` | `tx` | `wy` | `mg`
    pub lx_key: String,
    /// HotMusic 平台标识：`kuwo` | `kugou` | `qqmusic` | `netease` | `migu`
    pub platform: String,
    /// 支持的动作：`musicUrl` | `lyric` | `pic`
    pub actions: Vec<String>,
    /// 脚本原始声明的音质档位（如 `["128k", "320k", "flac", "flac24bit"]`）
    pub lx_qualities: Vec<String>,
    /// 映射后的 HotMusic 音质档位（如 `["128kmp3", "320kmp3", "flac", "hires"]`）
    pub mapped_qualities: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpApiSourceConfig {
    /// 支持占位符：`{platform}`, `{lx_source}`, `{id}`, `{mid}`, `{songmid}`, `{media_mid}`,
    /// `{hash}`, `{album_id}`, `{copyright_id}`, `{quality}`, `{lx_quality}`, `{br}`
    pub url_template: String,
    #[serde(default = "default_http_method")]
    pub method: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub body_template: String,
    #[serde(default)]
    pub response_url_path: String,
}

fn default_http_method() -> String {
    "GET".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomSourceEntry {
    pub id: String,
    pub kind: CustomSourceKind,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub homepage: String,
    #[serde(default)]
    pub source_url: Option<String>,
    pub enabled: bool,
    pub capabilities: Vec<LxPlatformCapability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_config: Option<HttpApiSourceConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_alert: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertHttpSourceInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub url_template: String,
    #[serde(default = "default_http_method")]
    pub method: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub body_template: String,
    #[serde(default)]
    pub response_url_path: String,
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub qualities: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CustomSourcesSnapshot {
    sources: Vec<CustomSourceEntry>,
}

/// 洛雪平台短名与 HotMusic 平台名双向映射。
pub fn lx_key_to_platform(lx_key: &str) -> Option<&'static str> {
    match lx_key.trim() {
        "kw" | "kuwo" => Some("kuwo"),
        "kg" | "kugou" => Some("kugou"),
        "tx" | "qq" | "qqmusic" => Some("qqmusic"),
        "wy" | "netease" => Some("netease"),
        "mg" | "migu" => Some("migu"),
        _ => None,
    }
}

pub fn platform_to_lx_key(platform: &str) -> Option<&'static str> {
    match platform {
        "kuwo" => Some("kw"),
        "kugou" => Some("kg"),
        "qqmusic" => Some("tx"),
        "netease" => Some("wy"),
        "migu" => Some("mg"),
        _ => None,
    }
}

pub fn lx_quality_to_hotmusic(lx_q: &str) -> Option<&'static str> {
    match lx_q.trim().to_ascii_lowercase().as_str() {
        "128k" | "128kmp3" => Some("128kmp3"),
        "192k" | "192kogg" => Some("192kogg"),
        "320k" | "320kmp3" => Some("320kmp3"),
        "flac" | "sq" | "lossless" => Some("flac"),
        "flac24bit" | "hires" | "hr" | "24bit" => Some("hires"),
        "master" | "atmos_plus" | "jymaster" | "臻品母带" => Some("臻品母带"),
        "超清母带" => Some("超清母带"),
        "atmos" | "臻品全景声" => Some("臻品全景声"),
        "sky" | "沉浸环绕声" => Some("沉浸环绕声"),
        "jyeffect" | "高清环绕声" => Some("高清环绕声"),
        _ => None,
    }
}

/// 为指定 HotMusic 音质挑选自定义源声明的匹配洛雪音质名称。
fn pick_lx_quality_for_hotmusic<'a>(desired: &str, declared_lx: &'a [String]) -> Option<&'a str> {
    let candidates: &[&str] = match desired {
        "128kmp3" | "96kaac" | "48kaac" | "100kogg" | "96kogg" => &["128k", "128kmp3"],
        "192kogg" | "192kaac" => &["192k", "192kogg", "320k", "128k"],
        "320kmp3" | "300kogg" => &["320k", "320kmp3"],
        "flac" => &["flac", "sq", "lossless"],
        "hires" => &["flac24bit", "hires", "24bit", "hr"],
        "臻品母带" => &["master", "atmos_plus", "jymaster"],
        "超清母带" => &["jymaster", "master", "atmos_plus"],
        "臻品全景声" | "臻品全景声 5.1" | "臻品全景声 7.1.4" => &["atmos", "atmos_plus"],
        "沉浸环绕声" => &["sky", "atmos", "atmos_plus"],
        "高清环绕声" => &["jyeffect", "flac24bit", "flac"],
        _ => return None,
    };
    for cand in candidates {
        if let Some(found) = declared_lx
            .iter()
            .find(|q| q.eq_ignore_ascii_case(cand))
        {
            return Some(found.as_str());
        }
    }
    None
}

fn hotmusic_quality_to_lx_default(quality: &str) -> &'static str {
    match quality {
        "128kmp3" => "128k",
        "320kmp3" => "320k",
        "flac" => "flac",
        "hires" => "flac24bit",
        "臻品母带" | "超清母带" => "master",
        _ => "320k",
    }
}

fn hotmusic_quality_to_br(quality: &str) -> &'static str {
    match quality {
        "128kmp3" => "128",
        "320kmp3" => "320",
        "flac" => "999",
        "hires" => "2000",
        "臻品母带" | "超清母带" => "4000",
        _ => "320",
    }
}

/// 从平台与 `quality_filename` 反推出本次请求的目标音质与附加参数（media_mid / hash / album_id / copyright_id）。
#[derive(Clone, Debug)]
struct ParsedLinkTarget {
    platform_str: &'static str,
    lx_source: &'static str,
    quality: String,
    expected_lossless: bool,
    song_mid: String,
    media_mid: String,
    kugou_hash: String,
    album_id: String,
    kugou_audio_id: String,
    migu_copyright_id: String,
    migu_content_id: String,
}

fn parse_link_target(
    platform: Platform,
    song_mid: &str,
    filename: &str,
    hint: Option<&OnlineTrackEntry>,
) -> Result<ParsedLinkTarget, String> {
    let (platform_str, lx_source) = match platform {
        Platform::Kuwo => ("kuwo", "kw"),
        Platform::Kugou => ("kugou", "kg"),
        Platform::QqMusic => ("qqmusic", "tx"),
        Platform::Netease => ("netease", "wy"),
        Platform::Migu => ("migu", "mg"),
    };

    // 优先用曲目候选列表精确匹配 filename -> quality
    let mut matched_quality = hint
        .and_then(|e| {
            e.qualities
                .iter()
                .find(|q| q.filename == filename)
                .map(|q| q.quality.clone())
        })
        .unwrap_or_default();

    let mut media_mid = hint
        .map(|e| e.media_mid.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| song_mid.to_string());
    let mut kugou_hash = String::new();
    let mut album_id = String::new();
    let mut kugou_audio_id = String::new();
    let mut migu_copyright_id = String::new();
    let mut migu_content_id = String::new();

    let (stem, ext) = filename
        .rsplit_once('.')
        .unwrap_or((filename, ""));

    match platform {
        Platform::Kuwo => {
            if matched_quality.is_empty() {
                matched_quality = match stem {
                    "128" => "128kmp3",
                    "320" => "320kmp3",
                    "2000" => "flac",
                    "4000" => "hires",
                    "20900" => "臻品母带",
                    "24000" => "臻品全景声 7.1.4",
                    "20501" => "臻品全景声 5.1",
                    "20201" => "臻品全景声",
                    "300" => "300kogg",
                    "192" => "192kogg",
                    "100" => "100kogg",
                    "48" => "48kaac",
                    _ => "",
                }
                .to_string();
            }
        }
        Platform::QqMusic => {
            for (prefix, q) in [
                ("AIM0", "臻品母带"),
                ("Q0M1", "臻品全景声 5.1"),
                ("Q0M0", "臻品全景声"),
                ("RSM1", "hires"),
                ("F0M0", "flac"),
                ("A000", "ape"),
                ("M800", "320kmp3"),
                ("M500", "128kmp3"),
                ("C600", "192kaac"),
                ("C400", "96kaac"),
                ("C200", "48kaac"),
                ("O6M0", "192kogg"),
                ("O4M0", "96kogg"),
            ] {
                if let Some(rest) = stem.strip_prefix(prefix) {
                    if matched_quality.is_empty() {
                        matched_quality = q.to_string();
                    }
                    if !rest.is_empty() && matches!(prefix, "RSM1" | "F0M0" | "M800" | "M500" | "A000") {
                        media_mid = rest.to_string();
                    }
                    break;
                }
            }
        }
        Platform::Netease => {
            if let Some((_, level)) = stem.rsplit_once('_') {
                if matched_quality.is_empty() {
                    matched_quality = match level {
                        "standard" => "128kmp3",
                        "exhigh" => "320kmp3",
                        "lossless" => "flac",
                        "hires" => "hires",
                        "jyeffect" => "高清环绕声",
                        "sky" => "沉浸环绕声",
                        "jymaster" => "超清母带",
                        _ => "",
                    }
                    .to_string();
                }
            }
        }
        Platform::Kugou => {
            let parts: Vec<&str> = stem.split('_').collect();
            if parts.len() == 4 {
                kugou_hash = parts[0].to_ascii_lowercase();
                album_id = parts[1].to_string();
                kugou_audio_id = parts[2].to_string();
                if matched_quality.is_empty() {
                    matched_quality = parts[3].to_string();
                }
            } else {
                kugou_hash = song_mid.to_ascii_lowercase();
            }
        }
        Platform::Migu => {
            let mut parts = stem.splitn(3, '_');
            migu_copyright_id = parts.next().unwrap_or(song_mid).to_string();
            migu_content_id = parts.next().unwrap_or("").to_string();
            let q = parts.next().unwrap_or("");
            if matched_quality.is_empty() && !q.is_empty() {
                matched_quality = q.to_string();
            }
        }
    }

    if matched_quality.is_empty() {
        matched_quality = match ext.to_ascii_lowercase().as_str() {
            "flac" | "mflac" => "flac".to_string(),
            "mp3" => "320kmp3".to_string(),
            _ => return Err("无法从文件名识别请求的音质档位".into()),
        };
    }

    let expected_lossless = matches!(
        matched_quality.as_str(),
        "flac" | "hires" | "臻品母带" | "超清母带" | "ape"
    ) || matches!(ext.to_ascii_lowercase().as_str(), "flac" | "mflac");

    Ok(ParsedLinkTarget {
        platform_str,
        lx_source,
        quality: matched_quality,
        expected_lossless,
        song_mid: song_mid.to_string(),
        media_mid,
        kugou_hash,
        album_id,
        kugou_audio_id,
        migu_copyright_id: if migu_copyright_id.is_empty() {
            song_mid.to_string()
        } else {
            migu_copyright_id
        },
        migu_content_id,
    })
}

/// 解析洛雪脚本顶部 JSDoc 注释元信息（`@name`, `@description`, `@version`, `@author`, `@homepage`）。
#[derive(Clone, Debug, Default)]
pub struct ScriptHeaderMeta {
    pub name: String,
    pub description: String,
    pub version: String,
    pub author: String,
    pub homepage: String,
}

pub fn parse_lx_script_header(script: &str) -> ScriptHeaderMeta {
    let mut meta = ScriptHeaderMeta::default();
    let head_slice = match script.find("*/") {
        Some(end) => &script[..end + 2],
        None => &script[..script.len().min(4096)],
    };
    for line in head_slice.lines() {
        let trimmed = line
            .trim()
            .trim_start_matches("/*")
            .trim_start_matches('*')
            .trim_start_matches("//")
            .trim();
        if let Some(rest) = trimmed.strip_prefix('@') {
            let mut sp = rest.splitn(2, char::is_whitespace);
            let tag = sp.next().unwrap_or("").trim().to_ascii_lowercase();
            let val = sp.next().unwrap_or("").trim().to_string();
            if val.is_empty() {
                continue;
            }
            match tag.as_str() {
                "name" if meta.name.is_empty() => meta.name = val,
                "description" | "desc" if meta.description.is_empty() => meta.description = val,
                "version" if meta.version.is_empty() => meta.version = val,
                "author" if meta.author.is_empty() => meta.author = val,
                "homepage" | "url" if meta.homepage.is_empty() => meta.homepage = val,
                _ => {}
            }
        }
    }
    meta
}

// =============================================================================
// Boa JS 沙箱宿主桥接（32 MiB 栈独立常驻线程 + 真实异步并发 HTTP + 到期时间定时器队列）
// =============================================================================

struct HttpCompletion {
    req_id: u64,
    resp_json: String,
}

struct SandboxHostState {
    http_client: reqwest::Client,
    tokio_handle: tokio::runtime::Handle,
    deadline: Instant,
    next_http_id: u64,
    http_done_tx: std::sync::mpsc::Sender<HttpCompletion>,
    inflight_aborts: HashMap<u64, tokio::task::AbortHandle>,
    current_action_id: u64,
    inited_payload: Option<Value>,
    update_alert: Option<String>,
    action_result: Option<Result<Value, String>>,
}

impl SandboxHostState {
    fn abort_all_inflight(&mut self) {
        for (_, handle) in self.inflight_aborts.drain() {
            handle.abort();
        }
    }
}

thread_local! {
    static SANDBOX_HOST: RefCell<Option<SandboxHostState>> = const { RefCell::new(None) };
}

struct SandboxHostGuard;

impl Drop for SandboxHostGuard {
    fn drop(&mut self) {
        SANDBOX_HOST.with(|cell| {
            if let Some(mut st) = cell.borrow_mut().take() {
                st.abort_all_inflight();
            }
        });
    }
}

fn js_arg_str(args: &[JsValue], idx: usize, ctx: &mut Context) -> JsResult<String> {
    Ok(args
        .get_or_undefined(idx)
        .to_string(ctx)?
        .to_std_string_escaped())
}

fn host_emit(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let kind = js_arg_str(args, 0, ctx)?;
    let payload_raw = js_arg_str(args, 1, ctx)?;
    SANDBOX_HOST.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            match kind.as_str() {
                "inited" => {
                    if let Ok(v) = serde_json::from_str::<Value>(&payload_raw) {
                        st.inited_payload = Some(v);
                    }
                }
                "updateAlert" => {
                    if let Ok(v) = serde_json::from_str::<Value>(&payload_raw) {
                        let log_msg = v["log"]
                            .as_str()
                            .unwrap_or("")
                            .chars()
                            .take(512)
                            .collect::<String>();
                        if !log_msg.trim().is_empty() {
                            st.update_alert = Some(log_msg);
                        }
                    }
                }
                "resolve" => {
                    if let Ok(wrapper) = serde_json::from_str::<Value>(&payload_raw) {
                        if let Some(aid) = wrapper.get("actionId").and_then(Value::as_u64) {
                            if aid == st.current_action_id && st.action_result.is_none() {
                                st.action_result = Some(Ok(wrapper["value"].clone()));
                            }
                            return;
                        }
                    }
                    if st.action_result.is_none() {
                        let val = serde_json::from_str::<Value>(&payload_raw)
                            .unwrap_or(Value::String(payload_raw));
                        st.action_result = Some(Ok(val));
                    }
                }
                "reject" => {
                    if let Ok(wrapper) = serde_json::from_str::<Value>(&payload_raw) {
                        if let Some(aid) = wrapper.get("actionId").and_then(Value::as_u64) {
                            if aid == st.current_action_id && st.action_result.is_none() {
                                let msg = wrapper["error"]
                                    .as_str()
                                    .unwrap_or("音源脚本解析失败")
                                    .to_string();
                                st.action_result = Some(Err(msg));
                            }
                            return;
                        }
                    }
                    if st.action_result.is_none() {
                        st.action_result = Some(Err(payload_raw));
                    }
                }
                "log" => {
                    log::debug!("[LX-JS] {payload_raw}");
                }
                _ => {}
            }
        }
    });
    Ok(JsValue::undefined())
}

fn host_md5(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let data_b64 = js_arg_str(args, 0, ctx)?;
    let bytes = B64
        .decode(data_b64.as_bytes())
        .map_err(|e| JsNativeError::typ().with_message(format!("md5 base64 error: {e}")))?;
    let hex = format!("{:x}", Md5::digest(&bytes));
    Ok(JsValue::from(js_string!(hex.as_str())))
}

fn host_random_bytes(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let size = args
        .get_or_undefined(0)
        .to_u32(ctx)
        .unwrap_or(16)
        .min(4096) as usize;
    let mut buf = vec![0u8; size];
    rand::rng().fill_bytes(&mut buf);
    let b64 = B64.encode(&buf);
    Ok(JsValue::from(js_string!(b64.as_str())))
}

fn aes_encrypt_blocks_cbc_or_ecb(
    data: &[u8],
    key: &[u8],
    iv: Option<&[u8]>,
    no_padding: bool,
) -> Result<Vec<u8>, String> {
    let mut buf = data.to_vec();
    if no_padding && !buf.is_empty() && buf.len() % 16 == 0 {
        // 保持无填充原长
    } else {
        let pad = 16 - (buf.len() % 16);
        buf.extend(std::iter::repeat_n(pad as u8, pad));
    }

    let mut prev_iv: Option<[u8; 16]> = match iv {
        Some(raw_iv) if !raw_iv.is_empty() => {
            let mut arr = [0u8; 16];
            let copy_len = raw_iv.len().min(16);
            arr[..copy_len].copy_from_slice(&raw_iv[..copy_len]);
            Some(arr)
        }
        _ => None,
    };

    let encrypt_chunk = |block: &mut [u8]| -> Result<(), String> {
        match key.len() {
            16 => {
                let c = Aes128::new(GenericArray::from_slice(key));
                c.encrypt_block(GenericArray::from_mut_slice(block));
                Ok(())
            }
            24 => {
                let c = Aes192::new(GenericArray::from_slice(key));
                c.encrypt_block(GenericArray::from_mut_slice(block));
                Ok(())
            }
            32 => {
                let c = Aes256::new(GenericArray::from_slice(key));
                c.encrypt_block(GenericArray::from_mut_slice(block));
                Ok(())
            }
            other => Err(format!("不支持的 AES 密钥长度: {other} 字节（需 16/24/32 字节）")),
        }
    };

    for chunk in buf.chunks_exact_mut(16) {
        if let Some(prev) = prev_iv {
            for (b, p) in chunk.iter_mut().zip(prev) {
                *b ^= p;
            }
        }
        encrypt_chunk(chunk)?;
        if prev_iv.is_some() {
            prev_iv = Some(chunk.try_into().unwrap());
        }
    }
    Ok(buf)
}

fn host_aes_encrypt(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let data_b64 = js_arg_str(args, 0, ctx)?;
    let mode = js_arg_str(args, 1, ctx)?.to_ascii_lowercase();
    let key_b64 = js_arg_str(args, 2, ctx)?;
    let iv_b64 = js_arg_str(args, 3, ctx)?;

    let data = B64
        .decode(data_b64.as_bytes())
        .map_err(|e| JsNativeError::typ().with_message(format!("aes data error: {e}")))?;
    let mut key = B64
        .decode(key_b64.as_bytes())
        .map_err(|e| JsNativeError::typ().with_message(format!("aes key error: {e}")))?;
    let iv = B64.decode(iv_b64.as_bytes()).unwrap_or_default();

    // 按 mode 提示修正密钥长度（部分脚本传入短字符串密钥）
    let target_key_len = if mode.contains("256") {
        Some(32)
    } else if mode.contains("192") {
        Some(24)
    } else if mode.contains("128") {
        Some(16)
    } else {
        None
    };
    if let Some(tlen) = target_key_len {
        if key.len() != tlen {
            key.resize(tlen, 0);
        }
    } else if !matches!(key.len(), 16 | 24 | 32) {
        let tlen = if key.len() < 16 {
            16
        } else if key.len() < 24 {
            24
        } else {
            32
        };
        key.resize(tlen, 0);
    }

    let is_ecb = mode.contains("ecb");
    let no_padding = mode.contains("nopadding");
    let iv_opt = if is_ecb {
        None
    } else if iv.is_empty() {
        Some(&[0u8; 16][..])
    } else {
        Some(iv.as_slice())
    };

    let out = aes_encrypt_blocks_cbc_or_ecb(&data, &key, iv_opt, no_padding)
        .map_err(|e| JsNativeError::typ().with_message(e))?;
    let encoded = B64.encode(&out);
    Ok(JsValue::from(js_string!(encoded.as_str())))
}

/// 纯 Rust 解析 ASN.1 DER RSA 公钥（兼容 SubjectPublicKeyInfo `BEGIN PUBLIC KEY` 与 PKCS#1 `BEGIN RSA PUBLIC KEY`）。
fn read_der_len(bytes: &[u8], pos: &mut usize) -> Result<usize, String> {
    let first = *bytes.get(*pos).ok_or("DER 长度越界")?;
    *pos += 1;
    if first & 0x80 == 0 {
        return Ok(first as usize);
    }
    let count = (first & 0x7f) as usize;
    if count == 0 || count > 4 || *pos + count > bytes.len() {
        return Err("DER 长度字节无效".into());
    }
    let mut len = 0usize;
    for _ in 0..count {
        len = (len << 8) | (bytes[*pos] as usize);
        *pos += 1;
    }
    Ok(len)
}

fn read_der_tlv<'a>(bytes: &'a [u8], pos: &mut usize, expected_tag: u8) -> Result<&'a [u8], String> {
    let tag = *bytes.get(*pos).ok_or("DER 标签越界")?;
    if tag != expected_tag {
        return Err(format!("DER 标签不匹配: 期望 0x{expected_tag:02x}, 实际 0x{tag:02x}"));
    }
    *pos += 1;
    let len = read_der_len(bytes, pos)?;
    if *pos + len > bytes.len() {
        return Err("DER 内容越界".into());
    }
    let slice = &bytes[*pos..*pos + len];
    *pos += len;
    Ok(slice)
}

fn parse_rsa_public_key_pem(pem: &str) -> Result<(BigUint, BigUint, usize), String> {
    let b64_body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();
    let der = B64
        .decode(b64_body.as_bytes())
        .map_err(|e| format!("解析 RSA 公钥 Base64 失败: {e}"))?;

    let parse_pkcs1 = |pkcs1: &[u8]| -> Result<(BigUint, BigUint, usize), String> {
        let mut p = 0;
        let seq = read_der_tlv(pkcs1, &mut p, 0x30)?;
        let mut sp = 0;
        let mut n_bytes = read_der_tlv(seq, &mut sp, 0x02)?;
        let e_bytes = read_der_tlv(seq, &mut sp, 0x02)?;
        while n_bytes.first() == Some(&0) && n_bytes.len() > 1 {
            n_bytes = &n_bytes[1..];
        }
        let k = n_bytes.len();
        let n = BigUint::from_bytes_be(n_bytes);
        let e = BigUint::from_bytes_be(e_bytes);
        if k == 0 || n == BigUint::from(0u32) || e == BigUint::from(0u32) {
            return Err("RSA 公钥模数或指数无效".into());
        }
        Ok((n, e, k))
    };

    if pem.contains("RSA PUBLIC KEY") {
        return parse_pkcs1(&der);
    }

    // SubjectPublicKeyInfo: SEQUENCE { AlgorithmIdentifier, BIT STRING { RSAPublicKey } }
    let mut pos = 0;
    if let Ok(outer) = read_der_tlv(&der, &mut pos, 0x30) {
        let mut op = 0;
        if read_der_tlv(outer, &mut op, 0x30).is_ok() {
            if let Ok(bit_str) = read_der_tlv(outer, &mut op, 0x03) {
                if bit_str.len() > 1 {
                    return parse_pkcs1(&bit_str[1..]);
                }
            }
        }
    }
    parse_pkcs1(&der)
}

fn host_rsa_encrypt(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let data_b64 = js_arg_str(args, 0, ctx)?;
    let key_pem = js_arg_str(args, 1, ctx)?;
    let padding = js_arg_str(args, 2, ctx)?.to_ascii_lowercase();

    let data = B64
        .decode(data_b64.as_bytes())
        .map_err(|e| JsNativeError::typ().with_message(format!("rsa data error: {e}")))?;
    let (n, e, k) = parse_rsa_public_key_pem(&key_pem)
        .map_err(|err| JsNativeError::typ().with_message(err))?;

    if data.len() > k {
        return Err(
            JsNativeError::typ()
                .with_message(format!("RSA 明文长度 ({}) 超过模数长度 ({k})", data.len()))
                .into(),
        );
    }

    let block = if padding.contains("pkcs1") && data.len() + 11 <= k {
        // PKCS#1 v1.5 填充：0x00 || 0x02 || PS (非零随机字节) || 0x00 || M
        let ps_len = k - data.len() - 3;
        let mut em = Vec::with_capacity(k);
        em.push(0x00);
        em.push(0x02);
        let mut rng = rand::rng();
        for _ in 0..ps_len {
            em.push(rng.random_range(1u8..=255u8));
        }
        em.push(0x00);
        em.extend_from_slice(&data);
        em
    } else {
        // 洛雪 `lx.utils.crypto.rsaEncrypt` 默认标准：RSA_NO_PADDING（前导 0x00 左填充至模数字节数 k）
        let mut em = vec![0u8; k - data.len()];
        em.extend_from_slice(&data);
        em
    };

    let m = BigUint::from_bytes_be(&block);
    let c = m.modpow(&e, &n);
    let raw_c = c.to_bytes_be();
    let mut out = vec![0u8; k.saturating_sub(raw_c.len())];
    out.extend_from_slice(&raw_c);
    let encoded = B64.encode(&out);
    Ok(JsValue::from(js_string!(encoded.as_str())))
}

fn host_zlib(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let op = js_arg_str(args, 0, ctx)?;
    let data_b64 = js_arg_str(args, 1, ctx)?;
    let data = B64
        .decode(data_b64.as_bytes())
        .map_err(|e| JsNativeError::typ().with_message(format!("zlib base64 error: {e}")))?;

    let out = if op == "deflate" {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&data)
            .and_then(|_| enc.finish())
            .map_err(|e| JsNativeError::typ().with_message(format!("zlib deflate error: {e}")))?
    } else {
        // inflate: 依次兼容 zlib header / raw deflate / gzip
        let mut decoded = Vec::new();
        if ZlibDecoder::new(&data[..]).read_to_end(&mut decoded).is_err() {
            decoded.clear();
            if GzDecoder::new(&data[..]).read_to_end(&mut decoded).is_err() {
                decoded.clear();
                DeflateDecoder::new(&data[..])
                    .read_to_end(&mut decoded)
                    .map_err(|e| {
                        JsNativeError::typ().with_message(format!("zlib inflate error: {e}"))
                    })?;
            }
        }
        decoded
    };

    let encoded = B64.encode(&out);
    Ok(JsValue::from(js_string!(encoded.as_str())))
}

/// 异步启动非阻塞 HTTP 请求（支持多源聚合脚本并发竞速与随时中止失败分支，并对音频流探测自动限流）。
fn host_http_start(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let req_raw = js_arg_str(args, 0, ctx)?;
    let req_val: Value = serde_json::from_str(&req_raw).unwrap_or_else(|_| json!({}));

    let req_id = SANDBOX_HOST.with(|cell| -> u64 {
        let mut borrow = cell.borrow_mut();
        let Some(state) = borrow.as_mut() else {
            return 0;
        };
        state.next_http_id += 1;
        let id = state.next_http_id;
        let tx = state.http_done_tx.clone();
        let now = Instant::now();
        if now >= state.deadline {
            let _ = tx.send(HttpCompletion {
                req_id: id,
                resp_json: json!({ "ok": false, "error": "音源脚本执行超时" }).to_string(),
            });
            return id;
        }

        let remaining = state.deadline.saturating_duration_since(now);
        let req_timeout_ms = req_val["timeout"]
            .as_u64()
            .unwrap_or(8_000)
            .clamp(1_000, 10_000);
        let effective_timeout = Duration::from_millis(req_timeout_ms).min(remaining);

        let url_str = req_val["url"].as_str().unwrap_or("").trim().to_string();
        let parsed_url = match reqwest::Url::parse(&url_str) {
            Ok(u) if matches!(u.scheme(), "http" | "https") => u,
            _ => {
                let _ = tx.send(HttpCompletion {
                    req_id: id,
                    resp_json: json!({ "ok": false, "error": format!("无效请求 URL: {url_str}") }).to_string(),
                });
                return id;
            }
        };

        let method_str = req_val["method"]
            .as_str()
            .unwrap_or("GET")
            .trim()
            .to_ascii_uppercase();
        let method = reqwest::Method::from_bytes(method_str.as_bytes())
            .unwrap_or(reqwest::Method::GET);

        let mut hdr_map = HeaderMap::new();
        let mut is_range_probe = false;
        if let Some(obj) = req_val["headers"].as_object() {
            for (k, v) in obj {
                let val_s = match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => continue,
                };
                if k.eq_ignore_ascii_case("range") && val_s.contains("0-0") {
                    is_range_probe = true;
                }
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(&val_s),
                ) {
                    hdr_map.insert(hn, hv);
                }
            }
        }
        if !hdr_map.contains_key(reqwest::header::USER_AGENT) {
            hdr_map.insert(
                reqwest::header::USER_AGENT,
                HeaderValue::from_static(
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) lx-music-desktop/2.10.0 Chrome/114.0.5735.289 Electron/25.9.8 Safari/537.36",
                ),
            );
        }

        let body_bytes = req_val["bodyBase64"]
            .as_str()
            .filter(|s| !s.is_empty())
            .and_then(|s| B64.decode(s.as_bytes()).ok());
        let follow_redirect = req_val["followRedirect"].as_bool().unwrap_or(true);
        let client = state.http_client.clone();

        let join_handle = state.tokio_handle.spawn(async move {
            let fut = async {
                let active_client = if follow_redirect {
                    client
                } else {
                    reqwest::Client::builder()
                        .redirect(reqwest::redirect::Policy::none())
                        .connect_timeout(Duration::from_secs(8))
                        .timeout(effective_timeout)
                        .build()
                        .unwrap_or(client)
                };
                let mut builder = active_client
                    .request(method, parsed_url)
                    .headers(hdr_map)
                    .timeout(effective_timeout);
                if let Some(b) = body_bytes {
                    builder = builder.body(b);
                }
                let mut resp = builder.send().await.map_err(|e| e.to_string())?;
                let status_code = resp.status().as_u16();
                let status_message = resp
                    .status()
                    .canonical_reason()
                    .unwrap_or("")
                    .to_string();
                let mut headers_json = serde_json::Map::new();
                for (k, v) in resp.headers() {
                    if let Ok(vs) = v.to_str() {
                        headers_json.insert(
                            k.as_str().to_ascii_lowercase(),
                            Value::String(vs.to_string()),
                        );
                    }
                }
                let ct = headers_json
                    .get("content-type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_media_stream = is_range_probe
                    || ct.starts_with("audio/")
                    || ct.starts_with("video/");

                let max_read = if is_media_stream {
                    16 * 1024 // 音频体积探活（如星尘 probeUrl）若遇上游忽略 Range 返回整曲流，最多读 16 KiB 即截断返回响应头
                } else {
                    8 * 1024 * 1024
                };

                let mut collected = Vec::new();
                while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
                    if collected.len() + chunk.len() > max_read {
                        if is_media_stream {
                            let remain = max_read.saturating_sub(collected.len());
                            collected.extend_from_slice(&chunk[..remain]);
                            break;
                        } else {
                            return Err("响应体积超过 8 MiB 安全限制".to_string());
                        }
                    }
                    collected.extend_from_slice(&chunk);
                }

                let body_b64 = B64.encode(&collected);
                let body_text = String::from_utf8_lossy(&collected).into_owned();
                Ok::<Value, String>(json!({
                    "ok": true,
                    "statusCode": status_code,
                    "statusMessage": status_message,
                    "headers": headers_json,
                    "bodyBase64": body_b64,
                    "bodyText": body_text,
                }))
            };

            let resp_val = match tokio::time::timeout(effective_timeout, fut).await {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => json!({ "ok": false, "error": e }),
                Err(_) => json!({ "ok": false, "error": "HTTP 请求超时" }),
            };
            let _ = tx.send(HttpCompletion {
                req_id: id,
                resp_json: resp_val.to_string(),
            });
        });

        state.inflight_aborts.insert(id, join_handle.abort_handle());
        id
    });

    Ok(JsValue::from(req_id as f64))
}

fn host_http_abort(_: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let req_id = args.get_or_undefined(0).to_u32(ctx).unwrap_or(0) as u64;
    if req_id > 0 {
        SANDBOX_HOST.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                if let Some(handle) = st.inflight_aborts.remove(&req_id) {
                    handle.abort();
                }
            }
        });
    }
    Ok(JsValue::undefined())
}

/// 洛雪 `globalThis.lx` + `window.lx` 标准沙箱引导脚本（完整实现 Buffer / crypto / zlib / request / timers / URLSearchParams / JSON.parse 兼容）。
const LX_SANDBOX_BOOTSTRAP_JS: &str = r#"
(function () {
  const g = globalThis;
  g.window = g;
  g.self = g;

  // 兼容部分脚本对已自动解析为 Object 的 resp.body 再次调用 JSON.parse(resp.body)
  const _origJsonParse = JSON.parse;
  JSON.parse = function (input, reviver) {
    if (input !== null && typeof input === "object" && !(input instanceof Uint8Array)) {
      return reviver ? _origJsonParse(JSON.stringify(input), reviver) : input;
    }
    return _origJsonParse(input, reviver);
  };

  const B64_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  function bytesToBase64(bytes) {
    let out = "";
    const len = bytes.length;
    for (let i = 0; i < len; i += 3) {
      const b0 = bytes[i];
      const b1 = i + 1 < len ? bytes[i + 1] : 0;
      const b2 = i + 2 < len ? bytes[i + 2] : 0;
      const trip = (b0 << 16) | (b1 << 8) | b2;
      out += B64_CHARS[(trip >> 18) & 63];
      out += B64_CHARS[(trip >> 12) & 63];
      out += i + 1 < len ? B64_CHARS[(trip >> 6) & 63] : "=";
      out += i + 2 < len ? B64_CHARS[trip & 63] : "=";
    }
    return out;
  }

  function base64ToBytes(str) {
    const clean = String(str || "").replace(/[\r\n\s]/g, "").replace(/-/g, "+").replace(/_/g, "/");
    const padLen = clean.endsWith("==") ? 2 : clean.endsWith("=") ? 1 : 0;
    const byteLen = Math.max(0, Math.floor((clean.length * 3) / 4) - padLen);
    const out = new Uint8Array(byteLen);
    let outIdx = 0;
    for (let i = 0; i < clean.length; i += 4) {
      const c0 = Math.max(0, B64_CHARS.indexOf(clean[i]));
      const c1 = Math.max(0, B64_CHARS.indexOf(clean[i + 1]));
      const c2 = clean[i + 2] === "=" || i + 2 >= clean.length ? 0 : Math.max(0, B64_CHARS.indexOf(clean[i + 2]));
      const c3 = clean[i + 3] === "=" || i + 3 >= clean.length ? 0 : Math.max(0, B64_CHARS.indexOf(clean[i + 3]));
      const trip = (c0 << 18) | (c1 << 12) | (c2 << 6) | c3;
      if (outIdx < byteLen) out[outIdx++] = (trip >> 16) & 255;
      if (outIdx < byteLen) out[outIdx++] = (trip >> 8) & 255;
      if (outIdx < byteLen) out[outIdx++] = trip & 255;
    }
    return out;
  }

  function utf8ToBytes(str) {
    const s = String(str);
    const arr = [];
    for (let i = 0; i < s.length; i++) {
      let code = s.charCodeAt(i);
      if (code >= 0xd800 && code <= 0xdbff && i + 1 < s.length) {
        const next = s.charCodeAt(i + 1);
        if (next >= 0xdc00 && next <= 0xdfff) {
          code = ((code - 0xd800) << 10) + (next - 0xdc00) + 0x10000;
          i++;
        }
      }
      if (code < 0x80) {
        arr.push(code);
      } else if (code < 0x800) {
        arr.push(0xc0 | (code >> 6), 0x80 | (code & 0x3f));
      } else if (code < 0x10000) {
        arr.push(0xe0 | (code >> 12), 0x80 | ((code >> 6) & 0x3f), 0x80 | (code & 0x3f));
      } else {
        arr.push(
          0xf0 | (code >> 18),
          0x80 | ((code >> 12) & 0x3f),
          0x80 | ((code >> 6) & 0x3f),
          0x80 | (code & 0x3f)
        );
      }
    }
    return new Uint8Array(arr);
  }

  function bytesToUtf8(bytes) {
    let out = "";
    let i = 0;
    while (i < bytes.length) {
      const b0 = bytes[i++];
      if (b0 < 0x80) {
        out += String.fromCharCode(b0);
      } else if ((b0 & 0xe0) === 0xc0 && i < bytes.length) {
        const b1 = bytes[i++] & 0x3f;
        out += String.fromCharCode(((b0 & 0x1f) << 6) | b1);
      } else if ((b0 & 0xf0) === 0xe0 && i + 1 < bytes.length) {
        const b1 = bytes[i++] & 0x3f;
        const b2 = bytes[i++] & 0x3f;
        out += String.fromCharCode(((b0 & 0x0f) << 12) | (b1 << 6) | b2);
      } else if ((b0 & 0xf8) === 0xf0 && i + 2 < bytes.length) {
        const b1 = bytes[i++] & 0x3f;
        const b2 = bytes[i++] & 0x3f;
        const b3 = bytes[i++] & 0x3f;
        const cp = (((b0 & 0x07) << 18) | (b1 << 12) | (b2 << 6) | b3) - 0x10000;
        out += String.fromCharCode(0xd800 + (cp >> 10), 0xdc00 + (cp & 0x3ff));
      }
    }
    return out;
  }

  function hexToBytes(hex) {
    const clean = String(hex || "").replace(/[^0-9a-fA-F]/g, "");
    const out = new Uint8Array(Math.floor(clean.length / 2));
    for (let i = 0; i < out.length; i++) {
      out[i] = parseInt(clean.substr(i * 2, 2), 16) || 0;
    }
    return out;
  }

  function bytesToHex(bytes) {
    let out = "";
    for (let i = 0; i < bytes.length; i++) {
      const h = bytes[i].toString(16);
      out += h.length === 1 ? "0" + h : h;
    }
    return out;
  }

  function latin1ToBytes(str) {
    const s = String(str);
    const out = new Uint8Array(s.length);
    for (let i = 0; i < s.length; i++) out[i] = s.charCodeAt(i) & 0xff;
    return out;
  }

  function bytesToLatin1(bytes) {
    let out = "";
    for (let i = 0; i < bytes.length; i++) out += String.fromCharCode(bytes[i]);
    return out;
  }

  g.btoa = function (str) {
    return bytesToBase64(latin1ToBytes(str));
  };
  g.atob = function (b64) {
    return bytesToLatin1(base64ToBytes(b64));
  };

  class LxBuffer extends Uint8Array {
    toString(encoding) {
      return bufToString(this, encoding);
    }
    toJSON() {
      return { type: "Buffer", data: Array.from(this) };
    }
  }

  function toLxBuffer(input, encoding) {
    if (input instanceof LxBuffer) return input;
    if (input instanceof Uint8Array) {
      const out = new LxBuffer(input.length);
      out.set(input);
      return out;
    }
    if (input instanceof ArrayBuffer) {
      const view = new Uint8Array(input);
      const out = new LxBuffer(view.length);
      out.set(view);
      return out;
    }
    if (Array.isArray(input)) {
      const out = new LxBuffer(input.length);
      for (let i = 0; i < input.length; i++) out[i] = input[i] & 0xff;
      return out;
    }
    if (input && typeof input === "object" && input.type === "Buffer" && Array.isArray(input.data)) {
      return toLxBuffer(input.data);
    }
    const str = String(input == null ? "" : input);
    const enc = String(encoding || "utf8").toLowerCase();
    let raw;
    if (enc === "base64" || enc === "base64url") raw = base64ToBytes(str);
    else if (enc === "hex") raw = hexToBytes(str);
    else if (enc === "binary" || enc === "latin1" || enc === "ascii") raw = latin1ToBytes(str);
    else raw = utf8ToBytes(str);
    const out = new LxBuffer(raw.length);
    out.set(raw);
    return out;
  }

  function bufToString(buf, format) {
    const bytes = toLxBuffer(buf);
    const enc = String(format || "utf8").toLowerCase();
    if (enc === "hex") return bytesToHex(bytes);
    if (enc === "base64") return bytesToBase64(bytes);
    if (enc === "binary" || enc === "latin1" || enc === "ascii") return bytesToLatin1(bytes);
    return bytesToUtf8(bytes);
  }

  g.Buffer = {
    from: toLxBuffer,
    alloc: function (size, fill) {
      const b = new LxBuffer(Math.max(0, Number(size) || 0));
      if (fill !== undefined) b.fill(typeof fill === "number" ? fill & 0xff : toLxBuffer(fill)[0] || 0);
      return b;
    },
    allocUnsafe: function (size) {
      return new LxBuffer(Math.max(0, Number(size) || 0));
    },
    isBuffer: function (v) {
      return v instanceof Uint8Array;
    },
    concat: function (list, totalLength) {
      const bufs = (list || []).map(item => toLxBuffer(item));
      const len = totalLength !== undefined
        ? Number(totalLength)
        : bufs.reduce((acc, b) => acc + b.length, 0);
      const out = new LxBuffer(len);
      let offset = 0;
      for (const b of bufs) {
        if (offset >= len) break;
        const slice = b.length > len - offset ? b.subarray(0, len - offset) : b;
        out.set(slice, offset);
        offset += slice.length;
      }
      return out;
    },
    byteLength: function (input, enc) {
      return toLxBuffer(input, enc).length;
    }
  };

  if (typeof g.URLSearchParams === "undefined") {
    g.URLSearchParams = class URLSearchParams {
      constructor(init) {
        this._pairs = [];
        if (!init) return;
        if (typeof init === "string") {
          const s = init.startsWith("?") ? init.slice(1) : init;
          if (!s) return;
          for (const part of s.split("&")) {
            if (!part) continue;
            const eq = part.indexOf("=");
            if (eq < 0) this._pairs.push([decodeURIComponent(part.replace(/\+/g, " ")), ""]);
            else this._pairs.push([
              decodeURIComponent(part.slice(0, eq).replace(/\+/g, " ")),
              decodeURIComponent(part.slice(eq + 1).replace(/\+/g, " "))
            ]);
          }
        } else if (Array.isArray(init)) {
          for (const pair of init) {
            if (pair && pair.length >= 2) this.append(pair[0], pair[1]);
          }
        } else if (typeof init === "object") {
          for (const k of Object.keys(init)) this.append(k, init[k]);
        }
      }
      append(k, v) { this._pairs.push([String(k), String(v ?? "")]); }
      set(k, v) {
        const key = String(k);
        this.delete(key);
        this._pairs.push([key, String(v ?? "")]);
      }
      get(k) {
        const key = String(k);
        const found = this._pairs.find(p => p[0] === key);
        return found ? found[1] : null;
      }
      has(k) { return this._pairs.some(p => p[0] === String(k)); }
      delete(k) {
        const key = String(k);
        this._pairs = this._pairs.filter(p => p[0] !== key);
      }
      toString() {
        return this._pairs
          .map(([k, v]) => encodeURIComponent(k) + "=" + encodeURIComponent(v))
          .join("&");
      }
    };
  }

  if (typeof g.URL === "undefined") {
    g.URL = class URL {
      constructor(input, base) {
        let raw = String(input || "");
        if (base && !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(raw)) {
          const b = String(base).replace(/\/+$/, "");
          raw = raw.startsWith("/") ? b.replace(/^(https?:\/\/[^/]+).*$/, "$1") + raw : b + "/" + raw;
        }
        const m = raw.match(/^([a-zA-Z][a-zA-Z0-9+.-]*:)\/\/([^/?#]*)([^?#]*)(\?[^#]*)?(#.*)?$/);
        if (!m) throw new TypeError("Invalid URL: " + raw);
        this.protocol = m[1].toLowerCase();
        this.host = m[2];
        const colonIdx = this.host.lastIndexOf(":");
        if (colonIdx > 0 && !this.host.endsWith("]")) {
          this.hostname = this.host.slice(0, colonIdx);
          this.port = this.host.slice(colonIdx + 1);
        } else {
          this.hostname = this.host;
          this.port = "";
        }
        this.pathname = m[3] || "/";
        this.search = m[4] || "";
        this.hash = m[5] || "";
        this.origin = this.protocol + "//" + this.host;
        this.searchParams = new g.URLSearchParams(this.search);
      }
      get href() {
        const qs = this.searchParams ? this.searchParams.toString() : "";
        const searchPart = qs ? ("?" + qs) : this.search;
        return this.protocol + "//" + this.host + this.pathname + searchPart + this.hash;
      }
      toString() { return this.href; }
    };
  }

  const _fmtLog = (a) => a.map(x => {
    if (typeof x === "string") return x;
    try { return JSON.stringify(x); } catch (_) { return String(x); }
  }).join(" ");
  const _noop = () => {};
  g.console = {
    log: (...a) => __hm_emit("log", _fmtLog(a)),
    info: (...a) => __hm_emit("log", _fmtLog(a)),
    warn: (...a) => __hm_emit("log", _fmtLog(a)),
    error: (...a) => __hm_emit("log", _fmtLog(a)),
    debug: _noop,
    trace: _noop,
    dir: _noop,
    table: _noop,
    group: (...a) => { if (a.length) __hm_emit("log", _fmtLog(a)); },
    groupCollapsed: _noop,
    groupEnd: _noop,
    time: _noop,
    timeLog: _noop,
    timeEnd: _noop,
    clear: _noop,
    count: _noop,
    countReset: _noop,
    assert: (cond, ...a) => { if (!cond && a.length) __hm_emit("log", _fmtLog(a)); }
  };

  // 按真实到期时间戳 (dueAt) 排序的单线程协作式定时器队列 + 动作作用域清理
  let _nextTimerId = 1;
  let _activeActionScope = 0;
  const _timers = new Map();

  g.setTimeout = function (fn, delay, ...args) {
    const id = _nextTimerId++;
    const ms = Math.max(0, Number(delay) || 0);
    _timers.set(id, {
      fn,
      args,
      once: true,
      intervalMs: ms,
      dueAt: Date.now() + ms,
      scope: _activeActionScope
    });
    return id;
  };
  g.clearTimeout = function (id) { _timers.delete(Number(id)); };
  g.setInterval = function (fn, delay, ...args) {
    const id = _nextTimerId++;
    const ms = Math.max(10, Number(delay) || 10);
    _timers.set(id, {
      fn,
      args,
      once: false,
      intervalMs: ms,
      dueAt: Date.now() + ms,
      scope: _activeActionScope
    });
    return id;
  };
  g.clearInterval = function (id) { _timers.delete(Number(id)); };
  g.setImmediate = function (fn, ...args) { return g.setTimeout(fn, 0, ...args); };
  g.clearImmediate = function (id) { _timers.delete(Number(id)); };
  g.queueMicrotask = function (fn) { Promise.resolve().then(fn); };

  // 执行所有已到期定时器，并返回距离下一个待执行定时器的剩余毫秒数（无定时器时返回 -1）
  g.__hm_fire_due_timers = function () {
    const now = Date.now();
    const dueIds = [];
    for (const [id, item] of _timers.entries()) {
      if (item.dueAt <= now) {
        dueIds.push([id, item.dueAt]);
      }
    }
    dueIds.sort((a, b) => a[1] - b[1]);
    for (let i = 0; i < dueIds.length; i++) {
      const id = dueIds[i][0];
      const item = _timers.get(id);
      if (!item) continue;
      if (item.once) {
        _timers.delete(id);
      } else {
        item.dueAt = Date.now() + item.intervalMs;
      }
      if (typeof item.fn === "function") {
        const prevScope = _activeActionScope;
        _activeActionScope = item.scope;
        try {
          item.fn(...item.args);
        } finally {
          _activeActionScope = prevScope;
        }
      }
    }

    if (_timers.size === 0) return -1;
    const afterNow = Date.now();
    let minDue = Infinity;
    for (const item of _timers.values()) {
      // 忽略初始化阶段注册的 >= 60s 后台轮询定时器（如自动检查脚本更新），避免阻塞初始化返回
      if (_activeActionScope === 0 && item.scope === 0 && item.intervalMs >= 60000) {
        continue;
      }
      if (item.dueAt < minDue) minDue = item.dueAt;
    }
    if (!Number.isFinite(minDue)) return -1;
    return Math.max(0, minDue - afterNow);
  };

  const _httpCallbacks = new Map();

  g.__hm_complete_http = function (reqId, rawRespStr) {
    const entry = _httpCallbacks.get(reqId);
    if (!entry) return;
    _httpCallbacks.delete(reqId);
    if (entry.aborted || typeof entry.callback !== "function") return;

    const prevScope = _activeActionScope;
    _activeActionScope = entry.scope;
    try {
      const parsed = _origJsonParse(rawRespStr);
      if (!parsed.ok) {
        entry.callback(new Error(parsed.error || "Network request failed"), null, null);
        return;
      }

      const rawBuf = toLxBuffer(parsed.bodyBase64 || "", "base64");
      let bodyVal = parsed.bodyText ?? "";
      const ct = String((parsed.headers && parsed.headers["content-type"]) || "").toLowerCase();
      const trimmedText = typeof bodyVal === "string" ? bodyVal.trim() : "";
      if (entry.binary === true) {
        bodyVal = rawBuf;
      } else if (
        entry.wantJson === true ||
        ct.includes("json") ||
        trimmedText.startsWith("{") ||
        trimmedText.startsWith("[")
      ) {
        try {
          bodyVal = _origJsonParse(bodyVal);
        } catch (_) {}
      }

      const respObj = {
        statusCode: parsed.statusCode,
        statusMessage: parsed.statusMessage || "",
        headers: parsed.headers || {},
        body: bodyVal,
        raw: rawBuf,
        bytes: rawBuf.length
      };
      entry.callback(null, respObj, respObj.body);
    } catch (err) {
      if (!entry.aborted) {
        entry.callback(err instanceof Error ? err : new Error(String(err)), null, null);
      }
    } finally {
      _activeActionScope = prevScope;
    }
  };

  g.__hm_cleanup_action = function (actionId) {
    _activeActionScope = 0;
    for (const [id, item] of _timers.entries()) {
      if (actionId === 0 ? item.once : item.scope === actionId) {
        _timers.delete(id);
      }
    }
    const pendingToFail = [];
    for (const [reqId, entry] of _httpCallbacks.entries()) {
      if (actionId === 0 || entry.scope === actionId || entry.scope === 0) {
        _httpCallbacks.delete(reqId);
        if (!entry.aborted && typeof entry.callback === "function") {
          pendingToFail.push(entry);
        }
        entry.aborted = true;
      }
    }
    for (let i = 0; i < pendingToFail.length; i++) {
      try {
        pendingToFail[i].callback(new Error("Request aborted"), null, null);
      } catch (_) {}
    }
  };

  const EVENT_NAMES = {
    request: "request",
    inited: "inited",
    updateAlert: "updateAlert"
  };

  const _listeners = {};

  function encodeFormPairs(obj) {
    const parts = [];
    for (const k of Object.keys(obj)) {
      if (obj[k] === undefined || obj[k] === null) continue;
      parts.push(encodeURIComponent(k) + "=" + encodeURIComponent(String(obj[k])));
    }
    return parts.join("&");
  }

  function lxRequest(url, options, callback) {
    if (typeof options === "function") {
      callback = options;
      options = {};
    }
    const opts = options && typeof options === "object" ? options : {};
    const scope = _activeActionScope;

    let headers = {};
    if (opts.headers && typeof opts.headers === "object") {
      for (const k of Object.keys(opts.headers)) {
        if (opts.headers[k] !== undefined && opts.headers[k] !== null) {
          headers[k] = String(opts.headers[k]);
        }
      }
    }
    let method = String(opts.method || "GET").toUpperCase();
    let bodyBytes = null;
    const hasContentType = Object.keys(headers).some(k => k.toLowerCase() === "content-type");

    if (opts.form && typeof opts.form === "object") {
      if (method === "GET") method = "POST";
      if (!hasContentType) headers["Content-Type"] = "application/x-www-form-urlencoded";
      bodyBytes = utf8ToBytes(encodeFormPairs(opts.form));
    } else if (opts.formData && typeof opts.formData === "object") {
      if (method === "GET") method = "POST";
      if (!hasContentType) headers["Content-Type"] = "application/x-www-form-urlencoded";
      bodyBytes = utf8ToBytes(encodeFormPairs(opts.formData));
    } else if (opts.json && typeof opts.json === "object") {
      if (!hasContentType) headers["Content-Type"] = "application/json";
      bodyBytes = utf8ToBytes(JSON.stringify(opts.json));
    } else if (opts.body !== undefined && opts.body !== null) {
      if (opts.body instanceof Uint8Array) {
        bodyBytes = opts.body;
      } else if (typeof opts.body === "object") {
        if (!hasContentType) headers["Content-Type"] = "application/json";
        bodyBytes = utf8ToBytes(JSON.stringify(opts.body));
      } else {
        bodyBytes = utf8ToBytes(String(opts.body));
      }
    }

    const reqId = __hm_http_start(JSON.stringify({
      url: String(url || ""),
      method,
      headers,
      bodyBase64: bodyBytes ? bytesToBase64(bodyBytes) : "",
      timeout: Number(opts.timeout) || 12000,
      followRedirect: opts.follow_max !== 0 && opts.followRedirect !== false
    }));

    const entry = {
      callback,
      aborted: false,
      binary: opts.binary === true,
      wantJson: opts.json === true,
      scope
    };
    _httpCallbacks.set(reqId, entry);

    return function cancelRequest() {
      if (!entry.aborted) {
        entry.aborted = true;
        _httpCallbacks.delete(reqId);
        __hm_http_abort(reqId);
      }
    };
  }

  g.lx = {
    EVENT_NAMES,
    version: "2.0.0",
    env: "desktop",
    currentScriptInfo: g.__HM_SCRIPT_INFO__ || {
      name: "",
      description: "",
      version: "",
      author: "",
      homepage: "",
      rawScript: ""
    },
    on: function (eventName, handler) {
      if (typeof handler !== "function") {
        return Promise.reject(new Error("handler must be a function"));
      }
      _listeners[eventName] = handler;
      return Promise.resolve();
    },
    send: function (eventName, data) {
      return new Promise((resolve, reject) => {
        try {
          __hm_emit(String(eventName), JSON.stringify(data === undefined ? null : data));
          resolve();
        } catch (e) {
          reject(e);
        }
      });
    },
    request: lxRequest,
    utils: {
      buffer: {
        from: toLxBuffer,
        bufToString
      },
      crypto: {
        md5: function (input) {
          const buf = toLxBuffer(input);
          return __hm_md5(bytesToBase64(buf));
        },
        randomBytes: function (size) {
          const b64 = __hm_random_bytes(Number(size) || 16);
          return toLxBuffer(b64, "base64");
        },
        aesEncrypt: function (buffer, mode, key, iv) {
          const dataBuf = toLxBuffer(buffer);
          const keyBuf = toLxBuffer(key || "");
          const ivBuf = iv ? toLxBuffer(iv) : new LxBuffer(0);
          const outB64 = __hm_aes_encrypt(
            bytesToBase64(dataBuf),
            String(mode || "aes-128-cbc"),
            bytesToBase64(keyBuf),
            bytesToBase64(ivBuf)
          );
          return toLxBuffer(outB64, "base64");
        },
        rsaEncrypt: function (buffer, key, padding) {
          const dataBuf = toLxBuffer(buffer);
          const keyStr = key instanceof Uint8Array ? bufToString(key, "utf8") : String(key || "");
          const outB64 = __hm_rsa_encrypt(
            bytesToBase64(dataBuf),
            keyStr,
            String(padding || "")
          );
          return toLxBuffer(outB64, "base64");
        }
      },
      zlib: {
        inflate: function (buf) {
          return new Promise((resolve, reject) => {
            try {
              const outB64 = __hm_zlib("inflate", bytesToBase64(toLxBuffer(buf)));
              resolve(toLxBuffer(outB64, "base64"));
            } catch (e) {
              reject(e);
            }
          });
        },
        deflate: function (buf) {
          return new Promise((resolve, reject) => {
            try {
              const outB64 = __hm_zlib("deflate", bytesToBase64(toLxBuffer(buf)));
              resolve(toLxBuffer(outB64, "base64"));
            } catch (e) {
              reject(e);
            }
          });
        }
      }
    }
  };

  g.__hm_dispatch_lx_request = function (actionId, payloadJson) {
    const handler = _listeners[EVENT_NAMES.request];
    if (typeof handler !== "function") {
      __hm_emit("reject", JSON.stringify({ actionId, error: "音源脚本未注册 EVENT_NAMES.request 处理器" }));
      return;
    }
    _activeActionScope = actionId;
    try {
      const payload = _origJsonParse(payloadJson);
      Promise.resolve(handler(payload)).then(
        (res) => __hm_emit("resolve", JSON.stringify({ actionId, value: res === undefined ? null : res })),
        (err) => {
          const msg = err && err.message ? err.message : String(err || "音源脚本解析失败");
          __hm_emit("reject", JSON.stringify({ actionId, error: msg }));
        }
      );
    } catch (err) {
      const msg = err && err.message ? err.message : String(err || "音源脚本调用异常");
      __hm_emit("reject", JSON.stringify({ actionId, error: msg }));
    }
  };
})();
"#;

fn create_lx_context(raw_script: &str, header: &ScriptHeaderMeta) -> Result<Context, String> {
    let mut ctx = Context::default();
    ctx.runtime_limits_mut()
        .set_loop_iteration_limit(SANDBOX_LOOP_LIMIT);
    ctx.runtime_limits_mut()
        .set_recursion_limit(SANDBOX_RECURSION_LIMIT);

    for (name, len, ptr) in [
        ("__hm_emit", 2, host_emit as fn(&JsValue, &[JsValue], &mut Context) -> JsResult<JsValue>),
        ("__hm_md5", 1, host_md5),
        ("__hm_random_bytes", 1, host_random_bytes),
        ("__hm_aes_encrypt", 4, host_aes_encrypt),
        ("__hm_rsa_encrypt", 3, host_rsa_encrypt),
        ("__hm_zlib", 2, host_zlib),
        ("__hm_http_start", 1, host_http_start),
        ("__hm_http_abort", 1, host_http_abort),
    ] {
        ctx.register_global_builtin_callable(
            js_string!(name),
            len,
            NativeFunction::from_fn_ptr(ptr),
        )
        .map_err(|e| format!("注册沙箱函数 {name} 失败: {e}"))?;
    }

    let script_info_json = json!({
        "name": header.name,
        "description": header.description,
        "version": header.version,
        "author": header.author,
        "homepage": header.homepage,
        "rawScript": raw_script,
    });
    let pre_init = format!("globalThis.__HM_SCRIPT_INFO__ = {script_info_json};");
    ctx.eval(Source::from_bytes(pre_init.as_bytes()))
        .map_err(|e| format!("注入脚本元信息失败: {e}"))?;
    ctx.eval(Source::from_bytes(LX_SANDBOX_BOOTSTRAP_JS.as_bytes()))
        .map_err(|e| format!("初始化洛雪沙箱环境失败: {e}"))?;

    Ok(ctx)
}

fn deliver_http_completion_to_js(ctx: &mut Context, item: HttpCompletion) {
    SANDBOX_HOST.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            st.inflight_aborts.remove(&item.req_id);
        }
    });
    let lit = serde_json::to_string(&item.resp_json).unwrap_or_else(|_| "\"{}\"".into());
    let code = format!("globalThis.__hm_complete_http({}, {lit});", item.req_id);
    let _ = ctx.eval(Source::from_bytes(code.as_bytes()));
    let _ = ctx.run_jobs();
}

fn pump_sandbox_event_loop<F>(
    ctx: &mut Context,
    http_done_rx: &std::sync::mpsc::Receiver<HttpCompletion>,
    deadline: Instant,
    is_done: F,
) -> Result<(), String>
where
    F: Fn() -> bool,
{
    loop {
        if let Err(e) = ctx.run_jobs() {
            return Err(format!("音源脚本异步任务异常: {e}"));
        }
        while let Ok(done_http) = http_done_rx.try_recv() {
            deliver_http_completion_to_js(ctx, done_http);
            if is_done() {
                return Ok(());
            }
        }
        if is_done() {
            return Ok(());
        }

        let wait_ms = match ctx.eval(Source::from_bytes(b"globalThis.__hm_fire_due_timers()")) {
            Ok(v) => v.to_number(ctx).ok().map(|n| n as i64).unwrap_or(-1),
            Err(e) => return Err(format!("音源脚本定时器执行异常: {e}")),
        };
        if let Err(e) = ctx.run_jobs() {
            return Err(format!("音源脚本微任务执行异常: {e}"));
        }

        while let Ok(done_http) = http_done_rx.try_recv() {
            deliver_http_completion_to_js(ctx, done_http);
            if is_done() {
                return Ok(());
            }
        }
        if is_done() {
            return Ok(());
        }

        let now = Instant::now();
        if now >= deadline {
            return Err("音源脚本执行超时".into());
        }

        let inflight_count = SANDBOX_HOST.with(|cell| {
            cell.borrow()
                .as_ref()
                .map(|st| st.inflight_aborts.len())
                .unwrap_or(0)
        });
        if inflight_count == 0 && wait_ms < 0 {
            break;
        }
        if wait_ms == 0 {
            continue;
        }

        // 单次等待切片上限 120ms，确保调用方取消（如飞牛切歌关闭流连接）时能立即中断释放工作线程
        let mut sleep_dur = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(120));
        if wait_ms > 0 {
            sleep_dur = sleep_dur.min(Duration::from_millis(wait_ms as u64));
        }
        if let Ok(done_http) = http_done_rx.recv_timeout(sleep_dur) {
            deliver_http_completion_to_js(ctx, done_http);
            if is_done() {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn extract_capabilities_from_inited(inited: &Value) -> Result<Vec<LxPlatformCapability>, String> {
    if inited.get("status").and_then(Value::as_bool) == Some(false) {
        return Err("音源脚本初始化返回 status=false（可能源服务端维护或授权失效）".into());
    }
    let sources_obj = inited["sources"]
        .as_object()
        .ok_or("音源脚本未在 inited 事件中声明 sources 对象")?;

    let mut caps = Vec::new();
    for (lx_key, cfg) in sources_obj {
        let Some(platform) = lx_key_to_platform(lx_key) else {
            continue;
        };
        if let Some(t) = cfg.get("type").and_then(Value::as_str) {
            if t != "music" {
                continue;
            }
        }
        let mut actions: Vec<String> = cfg["actions"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if actions.is_empty() {
            actions.push("musicUrl".to_string());
        }

        let lx_qualities: Vec<String> = cfg["qualitys"]
            .as_array()
            .or_else(|| cfg["qualities"].as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_else(|| vec!["128k".into(), "320k".into(), "flac".into()]);

        let mut mapped_qualities = Vec::new();
        for q in &lx_qualities {
            if let Some(mq) = lx_quality_to_hotmusic(q) {
                if !mapped_qualities.iter().any(|x| x == mq) {
                    mapped_qualities.push(mq.to_string());
                    // 若脚本支持母带，同时解锁网易超清母带对齐档位
                    if mq == "臻品母带" && platform == "netease" {
                        mapped_qualities.push("超清母带".to_string());
                    }
                }
            }
        }
        if mapped_qualities.is_empty() {
            continue;
        }
        caps.push(LxPlatformCapability {
            lx_key: platform_to_lx_key(platform).unwrap_or(lx_key).to_string(),
            platform: platform.to_string(),
            actions,
            lx_qualities,
            mapped_qualities,
        });
    }

    // 固定平台展示顺序
    let order = ["kuwo", "qqmusic", "netease", "kugou", "migu"];
    caps.sort_by_key(|c| {
        order
            .iter()
            .position(|p| *p == c.platform)
            .unwrap_or(order.len())
    });

    if caps.is_empty() {
        return Err("音源脚本未声明任何受支持的音乐平台（需支持 kw / tx / wy / kg / mg 之一）".into());
    }
    Ok(caps)
}

enum LxWorkerCommand {
    Dispatch {
        lx_source: String,
        action: String,
        lx_quality: Option<String>,
        music_info: Value,
        reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
    },
}

#[derive(Clone)]
struct LxWorkerHandle {
    cmd_tx: std::sync::mpsc::Sender<LxWorkerCommand>,
}

impl LxWorkerHandle {
    /// 在 32 MiB 独立栈线程上启动并常驻洛雪 JS 沙箱实例：
    /// - 彻底解决 musl Linux / Tokio 默认小栈在大体积混淆脚本（如 820 KB `juhe.js`）下触发线程栈溢出的问题；
    /// - 初始化仅执行一次，后续每次搜歌播放/下载零重复解析开销，并保留脚本内部测速打分与短期直链缓存。
    async fn spawn_and_init(
        http_client: reqwest::Client,
        raw_script: String,
    ) -> Result<(Self, ScriptHeaderMeta, Vec<LxPlatformCapability>, Option<String>), String> {
        let tokio_handle = tokio::runtime::Handle::current();
        let (init_tx, init_rx) = tokio::sync::oneshot::channel();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<LxWorkerCommand>();

        std::thread::Builder::new()
            .name("hm-lx-sandbox".to_string())
            .stack_size(SANDBOX_STACK_BYTES)
            .spawn(move || {
                let (http_done_tx, http_done_rx) = std::sync::mpsc::channel::<HttpCompletion>();
                let header = parse_lx_script_header(&raw_script);
                let init_deadline = Instant::now() + SANDBOX_INIT_TIMEOUT;

                SANDBOX_HOST.with(|cell| {
                    *cell.borrow_mut() = Some(SandboxHostState {
                        http_client,
                        tokio_handle,
                        deadline: init_deadline,
                        next_http_id: 0,
                        http_done_tx,
                        inflight_aborts: HashMap::new(),
                        current_action_id: 0,
                        inited_payload: None,
                        update_alert: None,
                        action_result: None,
                    });
                });
                let _guard = SandboxHostGuard;

                let mut ctx = match create_lx_context(&raw_script, &header) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                if let Err(e) = ctx.eval(Source::from_bytes(raw_script.as_bytes())) {
                    let _ = init_tx.send(Err(format!("执行洛雪音源脚本语法或运行时错误: {e}")));
                    return;
                }

                let pump_res = pump_sandbox_event_loop(&mut ctx, &http_done_rx, init_deadline, || {
                    SANDBOX_HOST.with(|cell| {
                        cell.borrow()
                            .as_ref()
                            .is_some_and(|st| st.inited_payload.is_some())
                    })
                });
                if let Err(e) = pump_res {
                    let _ = init_tx.send(Err(e));
                    return;
                }

                let (inited_opt, alert_opt) = SANDBOX_HOST.with(|cell| {
                    let mut b = cell.borrow_mut();
                    let st = b.as_mut().unwrap();
                    st.abort_all_inflight();
                    (st.inited_payload.take(), st.update_alert.take())
                });
                // 通知 JS 结清初始化阶段尚未完成的后台 HTTP 回调（如 fish_music 的 version.json 检查 Promise），防止遗留永久挂起锁
                let _ = ctx.eval(Source::from_bytes(b"globalThis.__hm_cleanup_action(0);"));
                let _ = ctx.run_jobs();
                while http_done_rx.try_recv().is_ok() {}

                let Some(inited) = inited_opt else {
                    let _ = init_tx.send(Err(
                        "音源脚本未触发 lx.send(EVENT_NAMES.inited, ...) 初始化事件，请确认它是有效的洛雪自定义音源 (.js)".into(),
                    ));
                    return;
                };

                let caps = match extract_capabilities_from_inited(&inited) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                if init_tx.send(Ok((header, caps, alert_opt))).is_err() {
                    return;
                }

                // 进入常驻事件等待循环：收到单曲请求即复用已初始化上下文执行
                let mut action_seq: u64 = 0;
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        LxWorkerCommand::Dispatch {
                            lx_source,
                            action,
                            lx_quality,
                            music_info,
                            reply,
                        } => {
                            if reply.is_closed() {
                                continue;
                            }
                            action_seq = action_seq.wrapping_add(1).max(1);
                            let action_deadline = Instant::now() + SANDBOX_ACTION_TIMEOUT;
                            SANDBOX_HOST.with(|cell| {
                                if let Some(st) = cell.borrow_mut().as_mut() {
                                    st.abort_all_inflight();
                                    st.deadline = action_deadline;
                                    st.current_action_id = action_seq;
                                    st.action_result = None;
                                }
                            });
                            while http_done_rx.try_recv().is_ok() {}

                            let mut info_obj = json!({
                                "musicInfo": music_info,
                            });
                            if let Some(q) = lx_quality {
                                info_obj["type"] = json!(q);
                                info_obj["quality"] = json!(q);
                            }
                            let req_payload = json!({
                                "source": lx_source,
                                "action": action,
                                "info": info_obj,
                            });
                            let payload_literal =
                                serde_json::to_string(&req_payload.to_string()).unwrap();
                            let dispatch_code = format!(
                                "globalThis.__hm_dispatch_lx_request({action_seq}, {payload_literal});"
                            );

                            let eval_res = ctx
                                .eval(Source::from_bytes(dispatch_code.as_bytes()))
                                .map_err(|e| format!("触发音源请求失败: {e}"));

                            let final_res = match eval_res {
                                Err(e) => Err(e),
                                Ok(_) => {
                                    let wait_res = pump_sandbox_event_loop(
                                        &mut ctx,
                                        &http_done_rx,
                                        action_deadline,
                                        || {
                                            reply.is_closed()
                                                || SANDBOX_HOST.with(|cell| {
                                                    cell.borrow()
                                                        .as_ref()
                                                        .is_some_and(|st| st.action_result.is_some())
                                                })
                                        },
                                    );
                                    let outcome = SANDBOX_HOST.with(|cell| {
                                        cell.borrow_mut().as_mut().and_then(|st| {
                                            st.abort_all_inflight();
                                            st.action_result.take()
                                        })
                                    });
                                    match outcome {
                                        Some(Ok(val)) => Ok(val),
                                        Some(Err(err)) => Err(sanitize_fallback_safe_error(&err)),
                                        None if reply.is_closed() => Err("请求已取消".into()),
                                        None => match wait_res {
                                            Err(e) => Err(e),
                                            Ok(()) => Err("音源脚本未在超时时间内返回结果".into()),
                                        },
                                    }
                                }
                            };

                            // 清理本次动作关联的未到期超时定时器与残余 HTTP 回调句柄，并驱动微任务队列落定所有 finally 分支
                            let cleanup_code =
                                format!("globalThis.__hm_cleanup_action({action_seq});");
                            let _ = ctx.eval(Source::from_bytes(cleanup_code.as_bytes()));
                            let _ = ctx.run_jobs();
                            while http_done_rx.try_recv().is_ok() {}

                            let _ = reply.send(final_res);
                        }
                    }
                }
            })
            .map_err(|e| format!("创建洛雪沙箱线程失败: {e}"))?;

        let (header, caps, alert) = init_rx
            .await
            .map_err(|_| "洛雪沙箱初始化线程意外终止（可能脚本体积或递归深度超限）".to_string())??;
        Ok((Self { cmd_tx }, header, caps, alert))
    }

    async fn dispatch(
        &self,
        lx_source: String,
        action: String,
        lx_quality: Option<String>,
        music_info: Value,
    ) -> Result<Value, String> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(LxWorkerCommand::Dispatch {
                lx_source,
                action,
                lx_quality,
                music_info,
                reply: reply_tx,
            })
            .map_err(|_| "洛雪沙箱工作线程已退出".to_string())?;
        reply_rx
            .await
            .map_err(|_| "等待洛雪沙箱结果时工作线程异常断开".to_string())?
    }
}

fn format_mm_ss(duration_s: u64) -> String {
    if duration_s == 0 {
        return "00:00".to_string();
    }
    format!("{:02}:{:02}", duration_s / 60, duration_s % 60)
}

fn format_lx_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    format!("{:.2}MB", (bytes as f64) / (1024.0 * 1024.0))
}

/// 构造同时兼容洛雪 v1 与 v2 自定义源脚本的 `info.musicInfo` 结构。
fn build_lx_music_info(target: &ParsedLinkTarget, hint: Option<&OnlineTrackEntry>) -> Value {
    let title = hint.map(|e| e.title.as_str()).unwrap_or("Unknown");
    let artist = hint.map(|e| e.artist.as_str()).unwrap_or("Unknown");
    let album = hint.map(|e| e.album.as_str()).unwrap_or("");
    let cover = hint.map(|e| e.cover_url.as_str()).unwrap_or("");
    let duration_s = hint.map(|e| e.duration_s).unwrap_or(0);
    let song_id_num = hint.map(|e| e.song_id).unwrap_or(0);

    let mut types_arr = Vec::new();
    let mut types_map = serde_json::Map::new();
    if let Some(entry) = hint {
        for q in &entry.qualities {
            let lx_q = match q.quality.as_str() {
                "128kmp3" => "128k",
                "320kmp3" => "320k",
                "flac" => "flac",
                "hires" => "flac24bit",
                "臻品母带" | "超清母带" => "master",
                _ => continue,
            };
            if types_map.contains_key(lx_q) {
                continue;
            }
            let sz = format_lx_size(q.size);
            let item_hash = if target.platform_str == "kugou" {
                q.filename.split('_').next().unwrap_or("").to_string()
            } else {
                String::new()
            };
            let mut item = json!({ "type": lx_q, "size": sz });
            if !item_hash.is_empty() {
                item["hash"] = json!(item_hash);
            }
            types_arr.push(item.clone());
            types_map.insert(lx_q.to_string(), item);
        }
    }

    let primary_songmid = match target.platform_str {
        "kugou" => {
            if !target.kugou_audio_id.is_empty() && target.kugou_audio_id != "0" {
                target.kugou_audio_id.clone()
            } else {
                target.kugou_hash.clone()
            }
        }
        "migu" => target.migu_copyright_id.clone(),
        _ => target.song_mid.clone(),
    };

    let meta_song_id = match target.platform_str {
        "kugou" => primary_songmid.clone(),
        "migu" => {
            if !target.migu_content_id.is_empty() {
                target.migu_content_id.clone()
            } else {
                target.migu_copyright_id.clone()
            }
        }
        _ => target.song_mid.clone(),
    };

    let meta = json!({
        "songId": meta_song_id,
        "albumName": album,
        "picUrl": cover,
        "qualitys": types_arr,
        "_qualitys": types_map,
        "strMediaMid": target.media_mid,
        "albumMid": "",
        "albumId": target.album_id,
        "hash": target.kugou_hash,
        "copyrightId": target.migu_copyright_id,
    });

    let top_song_id = match target.platform_str {
        "qqmusic" => json!(target.song_mid),
        "kugou" | "migu" => json!(meta_song_id),
        _ => {
            if song_id_num > 0 {
                json!(song_id_num)
            } else {
                json!(meta_song_id)
            }
        }
    };

    json!({
        "id": format!("{}_{}", target.lx_source, primary_songmid),
        "songmid": primary_songmid,
        "songId": top_song_id,
        "name": title,
        "singer": artist,
        "source": target.lx_source,
        "interval": format_mm_ss(duration_s),
        "img": cover,
        "albumName": album,
        "albumId": target.album_id,
        "strMediaMid": target.media_mid,
        "media_mid": target.media_mid,
        "hash": target.kugou_hash,
        "audioId": target.kugou_audio_id,
        "copyrightId": target.migu_copyright_id,
        "contentId": target.migu_content_id,
        "types": types_arr,
        "_types": types_map,
        "meta": meta,
    })
}

/// 避免错误描述中包含「登录/凭据/凭证」字样而阻断 `DownloadWorker` 的自动降级逻辑。
pub fn sanitize_fallback_safe_error(raw: &str) -> String {
    raw.replace("登录", "鉴权")
        .replace("凭据", "令牌")
        .replace("凭证", "令牌")
}

fn url_indicates_lossy_audio(parsed: &reqwest::Url) -> bool {
    let lower_path = parsed.path().to_ascii_lowercase();
    if [".mp3", ".m4a", ".aac", ".ogg", ".oga", ".wma"]
        .iter()
        .any(|ext| lower_path.ends_with(ext))
    {
        return true;
    }
    if let Some(q) = parsed.query() {
        let lq = q.to_ascii_lowercase();
        let has_lossless_marker = ["format$flac", "format=flac", ".flac", "ext=flac", ".wav", ".ape"]
            .iter()
            .any(|m| lq.contains(m));
        if !has_lossless_marker
            && [
                "format$mp3",
                "format=mp3",
                "ext=mp3",
                "type=mp3",
                ".mp3",
                "format$m4a",
                "format=m4a",
                "ext=m4a",
                "type=m4a",
                ".m4a",
                "format$aac",
                "format=aac",
                "ext=aac",
                ".aac",
                "format$ogg",
                "format=ogg",
                "ext=ogg",
                ".ogg",
            ]
            .iter()
            .any(|m| lq.contains(m))
        {
            return true;
        }
    }
    false
}

fn validate_resolved_audio_url(raw_url: &str, expected_lossless: bool) -> Result<String, String> {
    let trimmed = raw_url.trim();
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| "自定义音源返回了无效的音频 URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("自定义音源返回了非 HTTP/HTTPS 音频协议".into());
    }
    let lower_full = trimmed.to_ascii_lowercase();
    if lower_full.contains("music.163.com/404") {
        return Err("自定义音源返回了 404 无效跳转链接".into());
    }
    if expected_lossless
        && (lower_full.contains("music.163.com/song/media/outer/url")
            || url_indicates_lossy_audio(&parsed))
    {
        return Err("自定义音源仅返回了有损格式直链，自动切换对应档位".into());
    }
    Ok(trimmed.to_string())
}

// =============================================================================
// 通用第三方 HTTP API 音源模板渲染与 JSON 响应智能提取
// =============================================================================

fn render_template(
    tpl: &str,
    target: &ParsedLinkTarget,
    hint: Option<&OnlineTrackEntry>,
    encode_values: bool,
) -> String {
    let song_id = hint
        .map(|e| e.song_id)
        .filter(|&n| n > 0)
        .map(|n| n.to_string())
        .unwrap_or_else(|| target.song_mid.clone());
    let primary_mid = match target.platform_str {
        "kugou" if !target.kugou_hash.is_empty() => target.kugou_hash.as_str(),
        "migu" => target.migu_copyright_id.as_str(),
        _ => target.song_mid.as_str(),
    };
    let lx_q = hotmusic_quality_to_lx_default(&target.quality);
    let br = hotmusic_quality_to_br(&target.quality);
    let title = hint.map(|e| e.title.as_str()).unwrap_or("");
    let artist = hint.map(|e| e.artist.as_str()).unwrap_or("");

    let pairs = [
        ("{platform}", target.platform_str),
        ("{lx_source}", target.lx_source),
        ("{source}", target.lx_source),
        ("{id}", song_id.as_str()),
        ("{song_id}", song_id.as_str()),
        ("{mid}", primary_mid),
        ("{songmid}", primary_mid),
        ("{media_mid}", target.media_mid.as_str()),
        ("{hash}", target.kugou_hash.as_str()),
        ("{album_id}", target.album_id.as_str()),
        ("{copyright_id}", target.migu_copyright_id.as_str()),
        ("{content_id}", target.migu_content_id.as_str()),
        ("{quality}", target.quality.as_str()),
        ("{lx_quality}", lx_q),
        ("{br}", br),
        ("{title}", title),
        ("{artist}", artist),
    ];

    let mut out = tpl.to_string();
    for (placeholder, raw_val) in pairs {
        if out.contains(placeholder) {
            let val = if encode_values {
                url::form_urlencoded::byte_serialize(raw_val.as_bytes()).collect::<String>()
            } else {
                raw_val.to_string()
            };
            out = out.replace(placeholder, &val);
        }
    }
    out
}

fn extract_json_by_dot_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let clean = path.trim().trim_start_matches('/').trim_start_matches('.');
    if clean.is_empty() {
        return Some(root);
    }
    let mut cur = root;
    for seg in clean.split(['.', '/']) {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        if let Ok(idx) = seg.parse::<usize>() {
            cur = cur.get(idx)?;
        } else {
            cur = cur.get(seg)?;
        }
    }
    Some(cur)
}

fn extract_url_and_ekey_from_json(v: &Value, custom_path: &str) -> Option<(String, String)> {
    let ekey = v
        .get("ekey")
        .and_then(Value::as_str)
        .or_else(|| v.pointer("/data/ekey").and_then(Value::as_str))
        .or_else(|| v.pointer("/data/0/ekey").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_string();

    if !custom_path.trim().is_empty() {
        if let Some(val) = extract_json_by_dot_path(v, custom_path).and_then(Value::as_str) {
            let trimmed = val.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                return Some((trimmed.to_string(), ekey));
            }
        }
    }

    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            return Some((trimmed.to_string(), ekey));
        }
    }

    for ptr in [
        "/url",
        "/data/url",
        "/data/0/url",
        "/data",
        "/play_url",
        "/playUrl",
        "/music_url",
        "/musicUrl",
        "/src",
        "/data/play_url",
        "/data/playUrl",
        "/data/music_url",
        "/data/src",
        "/result/url",
    ] {
        if let Some(s) = v.pointer(ptr).and_then(Value::as_str) {
            let trimmed = s.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                return Some((trimmed.to_string(), ekey));
            }
        }
    }
    None
}

async fn execute_http_api_source(
    client: &reqwest::Client,
    cfg: &HttpApiSourceConfig,
    target: &ParsedLinkTarget,
    hint: Option<&OnlineTrackEntry>,
) -> Result<(String, String), String> {
    let rendered_url = render_template(&cfg.url_template, target, hint, true);
    let parsed_url = reqwest::Url::parse(&rendered_url)
        .map_err(|e| format!("第三方 HTTP 音源 URL 模板无效: {e}"))?;

    let method = reqwest::Method::from_bytes(cfg.method.trim().to_ascii_uppercase().as_bytes())
        .unwrap_or(reqwest::Method::GET);

    // 不自动跟随首次 302，以便直接捕获音频 CDN Location 直链而无需拉取整个音频流！
    let no_redirect_client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| client.clone());

    let mut req = no_redirect_client.request(method.clone(), parsed_url);
    for (k, v) in &cfg.headers {
        let rendered_v = render_template(v, target, hint, false);
        req = req.header(k.as_str(), rendered_v);
    }
    if !cfg.body_template.trim().is_empty() && method != reqwest::Method::GET {
        let body = render_template(&cfg.body_template, target, hint, false);
        if body.trim_start().starts_with('{') && !cfg.headers.keys().any(|k| k.eq_ignore_ascii_case("content-type")) {
            req = req.header("Content-Type", "application/json");
        }
        req = req.body(body);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| format!("第三方 HTTP 音源请求失败: {}", sanitize_fallback_safe_error(&e.to_string())))?;

    if resp.status().is_redirection() {
        if let Some(loc) = resp.headers().get(reqwest::header::LOCATION).and_then(|v| v.to_str().ok()) {
            let valid = validate_resolved_audio_url(loc, target.expected_lossless)?;
            return Ok((valid, String::new()));
        }
    }

    if !resp.status().is_success() {
        return Err(format!("第三方 HTTP 音源响应 HTTP {}", resp.status().as_u16()));
    }

    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ct.starts_with("audio/") {
        let valid = validate_resolved_audio_url(&rendered_url, target.expected_lossless)?;
        return Ok((valid, String::new()));
    }

    let text = resp
        .text()
        .await
        .map_err(|e| format!("读取第三方音源响应失败: {e}"))?;
    let trimmed = text.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let first_line = trimmed.lines().next().unwrap_or(trimmed).trim();
        let valid = validate_resolved_audio_url(first_line, target.expected_lossless)?;
        return Ok((valid, String::new()));
    }

    let parsed_json: Value = serde_json::from_str(trimmed)
        .map_err(|_| "第三方 HTTP 音源未返回有效的 JSON 或音频直链".to_string())?;
    let (raw_url, ekey) = extract_url_and_ekey_from_json(&parsed_json, &cfg.response_url_path)
        .ok_or_else(|| {
            let msg = parsed_json["msg"]
                .as_str()
                .or_else(|| parsed_json["message"].as_str())
                .or_else(|| parsed_json["error"].as_str())
                .unwrap_or("响应中未找到有效音频链接");
            format!("第三方音源未返回可用链接: {}", sanitize_fallback_safe_error(msg))
        })?;
    let valid = validate_resolved_audio_url(&raw_url, target.expected_lossless)?;
    Ok((valid, ekey))
}

// =============================================================================
// 自定义音源持久化仓库与统一调度管理器 (`CustomSourceStore`)
// =============================================================================

pub struct CustomSourceStore {
    scripts_dir: PathBuf,
    manifest_path: PathBuf,
    http_client: reqwest::Client,
    sources: RwLock<Vec<CustomSourceEntry>>,
    scripts_cache: RwLock<HashMap<String, String>>,
    workers: RwLock<HashMap<String, LxWorkerHandle>>,
}

impl CustomSourceStore {
    pub fn load(data_dir: &Path, http_client: reqwest::Client) -> Arc<Self> {
        let scripts_dir = data_dir.join("custom-sources");
        let _ = std::fs::create_dir_all(&scripts_dir);
        let manifest_path = data_dir.join("custom-sources.json");

        let mut loaded_sources = Vec::new();
        let mut loaded_scripts = HashMap::new();

        if let Ok(raw) = std::fs::read_to_string(&manifest_path) {
            if !raw.trim().is_empty() {
                match serde_json::from_str::<CustomSourcesSnapshot>(&raw) {
                    Ok(snap) => {
                        for entry in snap.sources {
                            if entry.kind == CustomSourceKind::LxScript {
                                let script_file = scripts_dir.join(format!("{}.js", entry.id));
                                if let Ok(code) = std::fs::read_to_string(&script_file) {
                                    loaded_scripts.insert(entry.id.clone(), code);
                                    loaded_sources.push(entry);
                                }
                            } else {
                                loaded_sources.push(entry);
                            }
                        }
                    }
                    Err(e) => {
                        let bak = data_dir.join("custom-sources.json.bak");
                        let _ = std::fs::remove_file(&bak);
                        let _ = std::fs::rename(&manifest_path, &bak);
                        log::warn!("自定义音源配置解析异常 ({e})，已备份至 {}", bak.display());
                    }
                }
            }
        }

        let sandbox_http = reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36")
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or(http_client);

        Arc::new(Self {
            scripts_dir,
            manifest_path,
            http_client: sandbox_http,
            sources: RwLock::new(loaded_sources),
            scripts_cache: RwLock::new(loaded_scripts),
            workers: RwLock::new(HashMap::new()),
        })
    }

    async fn get_or_spawn_lx_worker(&self, source_id: &str, source_name: &str) -> Result<LxWorkerHandle, String> {
        if let Some(existing) = self.workers.read().unwrap().get(source_id).cloned() {
            return Ok(existing);
        }
        let script = self
            .scripts_cache
            .read()
            .unwrap()
            .get(source_id)
            .cloned()
            .ok_or_else(|| format!("音源「{source_name}」脚本文件缺失"))?;
        let (worker, _, _, _) = LxWorkerHandle::spawn_and_init(self.http_client.clone(), script).await?;
        self.workers
            .write()
            .unwrap()
            .insert(source_id.to_string(), worker.clone());
        Ok(worker)
    }

    async fn dispatch_lx_action(
        &self,
        source_id: &str,
        source_name: &str,
        lx_source: String,
        action: String,
        lx_quality: Option<String>,
        music_info: Value,
    ) -> Result<Value, String> {
        let worker = self.get_or_spawn_lx_worker(source_id, source_name).await?;
        match worker
            .dispatch(lx_source.clone(), action.clone(), lx_quality.clone(), music_info.clone())
            .await
        {
            Ok(v) => Ok(v),
            Err(e) if e.contains("工作线程已退出") || e.contains("工作线程异常断开") => {
                self.workers.write().unwrap().remove(source_id);
                let fresh = self.get_or_spawn_lx_worker(source_id, source_name).await?;
                fresh.dispatch(lx_source, action, lx_quality, music_info).await
            }
            Err(e) => Err(e),
        }
    }

    pub fn list(&self) -> Vec<CustomSourceEntry> {
        self.sources.read().unwrap().clone()
    }

    pub fn enabled_count(&self) -> usize {
        self.sources
            .read()
            .unwrap()
            .iter()
            .filter(|s| s.enabled)
            .count()
    }

    /// 汇总当前已启用自定义音源覆盖的平台及各自可解析音质集合。
    pub fn supported_platforms_summary(&self) -> HashMap<String, Vec<String>> {
        let guard = self.sources.read().unwrap();
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        for src in guard.iter().filter(|s| s.enabled) {
            for cap in &src.capabilities {
                if !cap.actions.iter().any(|a| a == "musicUrl") {
                    continue;
                }
                let list = out.entry(cap.platform.clone()).or_default();
                for mq in &cap.mapped_qualities {
                    if !list.contains(mq) {
                        list.push(mq.clone());
                    }
                }
            }
        }
        out
    }

    pub fn has_enabled_source_for_platform(&self, platform: &str) -> bool {
        self.sources
            .read()
            .unwrap()
            .iter()
            .filter(|s| s.enabled)
            .any(|s| {
                s.capabilities
                    .iter()
                    .any(|c| c.platform == platform && c.actions.iter().any(|a| a == "musicUrl"))
            })
    }

    pub async fn import_lx_script(
        &self,
        raw_script: String,
        source_url: Option<String>,
        replace_id: Option<&str>,
        override_name: Option<&str>,
    ) -> Result<CustomSourceEntry, String> {
        let cleaned = raw_script.trim_start_matches('\u{feff}').to_string();
        if cleaned.trim().is_empty() {
            return Err("音源脚本内容不能为空".into());
        }
        if cleaned.len() > MAX_SCRIPT_BYTES {
            return Err("音源脚本体积超过 4 MiB 上限".into());
        }
        let lower_head = cleaned.trim_start()[..cleaned.trim_start().len().min(64)].to_ascii_lowercase();
        if lower_head.starts_with("<!doctype html") || lower_head.starts_with("<html") {
            return Err("拉取到的是网页 HTML 而非 .js 脚本，请使用 Raw 原始脚本直链".into());
        }

        let (worker, header, caps, alert) =
            LxWorkerHandle::spawn_and_init(self.http_client.clone(), cleaned.clone()).await?;

        let now = now_secs();
        let id = replace_id
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("lx_{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff));

        let name = override_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| (!header.name.is_empty()).then_some(header.name))
            .unwrap_or_else(|| "洛雪自定义音源".to_string());

        let script_path = self.scripts_dir.join(format!("{id}.js"));
        std::fs::write(&script_path, cleaned.as_bytes())
            .map_err(|e| format!("保存音源脚本文件失败: {e}"))?;

        let mut guard = self.sources.write().unwrap();
        let existing_created = guard
            .iter()
            .find(|s| s.id == id)
            .map(|s| (s.created_at, s.enabled));
        let is_enabled = existing_created.map(|(_, en)| en).unwrap_or(true);
        let entry = CustomSourceEntry {
            id: id.clone(),
            kind: CustomSourceKind::LxScript,
            name,
            version: header.version,
            author: header.author,
            description: header.description,
            homepage: header.homepage,
            source_url: source_url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty()),
            enabled: is_enabled,
            capabilities: caps,
            http_config: None,
            update_alert: alert,
            created_at: existing_created.map(|(c, _)| c).unwrap_or(now),
            updated_at: now,
        };

        if let Some(pos) = guard.iter().position(|s| s.id == id) {
            guard[pos] = entry.clone();
        } else {
            guard.push(entry.clone());
        }
        self.scripts_cache.write().unwrap().insert(id.clone(), cleaned);
        if is_enabled {
            self.workers.write().unwrap().insert(id, worker);
        } else {
            self.workers.write().unwrap().remove(&id);
        }
        self.persist_locked(&guard)?;
        Ok(entry)
    }

    pub async fn import_lx_from_url(
        &self,
        url: &str,
        replace_id: Option<&str>,
    ) -> Result<CustomSourceEntry, String> {
        let trimmed = url.trim();
        let parsed = reqwest::Url::parse(trimmed)
            .map_err(|_| "请输入合法的 http:// 或 https:// 脚本地址".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("仅支持 http:// 或 https:// 协议".into());
        }

        // 针对国内家庭宽带下部分 jsDelivr 节点偶发超时/重置的问题，失败时自动尝试备用 jsDelivr CDN 镜像
        let mut candidate_urls = vec![parsed.clone()];
        if let Some(host) = parsed.host_str() {
            let jsdelivr_hosts = [
                "gcore.jsdelivr.net",
                "testingcf.jsdelivr.net",
                "fastly.jsdelivr.net",
                "cdn.jsdelivr.net",
            ];
            if jsdelivr_hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
                for mirror_host in jsdelivr_hosts {
                    if !mirror_host.eq_ignore_ascii_case(host) {
                        let mut alt = parsed.clone();
                        if alt.set_host(Some(mirror_host)).is_ok() {
                            candidate_urls.push(alt);
                        }
                    }
                }
            }
        }

        let mut last_err = String::new();
        let mut fetched_bytes = None;
        for cand in &candidate_urls {
            let res = self
                .http_client
                .get(cand.clone())
                .header(
                    reqwest::header::USER_AGENT,
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/124.0.0.0 Safari/537.36",
                )
                .timeout(Duration::from_secs(22))
                .send()
                .await;
            match res {
                Ok(resp) => match resp.error_for_status() {
                    Ok(ok_resp) => match ok_resp.bytes().await {
                        Ok(b) => {
                            fetched_bytes = Some(b);
                            break;
                        }
                        Err(e) => last_err = format!("读取音源脚本失败: {e}"),
                    },
                    Err(e) => {
                        // 明确的 404 不再轮询其它镜像
                        if e.status() == Some(reqwest::StatusCode::NOT_FOUND) {
                            return Err("下载音源脚本 HTTP 404（请检查脚本链接路径是否正确）".into());
                        }
                        last_err = format!("下载音源脚本 HTTP 错误: {e}");
                    }
                },
                Err(e) => {
                    last_err = format!("下载音源脚本失败: {e}");
                }
            }
        }

        let bytes = fetched_bytes.ok_or_else(|| {
            if last_err.is_empty() {
                "下载音源脚本失败".to_string()
            } else {
                last_err
            }
        })?;
        if bytes.len() > MAX_SCRIPT_BYTES {
            return Err("远程脚本超过 4 MiB 安全限制".into());
        }
        let text = String::from_utf8(bytes.to_vec())
            .map_err(|_| "音源脚本必须是 UTF-8 编码文本文件".to_string())?;
        // 仅当脚本头部无 @name 时才作为兜底名，优先使用脚本内声明的 @name！
        self.import_lx_script(text, Some(trimmed.to_string()), replace_id, None)
            .await
    }

    pub async fn refresh_lx_source(&self, id: &str) -> Result<CustomSourceEntry, String> {
        let url = self
            .sources
            .read()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .ok_or("未找到该自定义音源")?
            .source_url
            .clone()
            .ok_or("该音源为本地导入，未关联在线更新 URL")?;
        self.import_lx_from_url(&url, Some(id)).await
    }

    pub fn upsert_http_source(
        &self,
        input: UpsertHttpSourceInput,
    ) -> Result<CustomSourceEntry, String> {
        let name = input.name.trim().to_string();
        if name.is_empty() {
            return Err("请输入第三方音源名称".into());
        }
        let url_tpl = input.url_template.trim().to_string();
        if !url_tpl.starts_with("http://") && !url_tpl.starts_with("https://") {
            return Err("接口 URL 模板必须以 http:// 或 https:// 开头".into());
        }
        let method = input.method.trim().to_ascii_uppercase();
        if !matches!(method.as_str(), "GET" | "POST") {
            return Err("请求方法仅支持 GET 或 POST".into());
        }

        let valid_platforms = ["kuwo", "qqmusic", "netease", "kugou", "migu"];
        let mut platforms: Vec<String> = input
            .platforms
            .iter()
            .filter_map(|p| lx_key_to_platform(p))
            .filter(|p| valid_platforms.contains(p))
            .map(str::to_string)
            .collect();
        platforms.dedup();
        if platforms.is_empty() {
            return Err("请至少勾选 1 个适用音乐平台".into());
        }

        let valid_qualities = ["128kmp3", "320kmp3", "flac", "hires", "臻品母带", "超清母带"];
        let mut mapped_qualities: Vec<String> = input
            .qualities
            .iter()
            .filter_map(|q| {
                if valid_qualities.contains(&q.as_str()) {
                    Some(q.as_str())
                } else {
                    lx_quality_to_hotmusic(q)
                }
            })
            .map(str::to_string)
            .collect();
        mapped_qualities.dedup();
        if mapped_qualities.is_empty() {
            mapped_qualities = vec![
                "128kmp3".into(),
                "320kmp3".into(),
                "flac".into(),
                "hires".into(),
            ];
        }
        let lx_qualities: Vec<String> = mapped_qualities
            .iter()
            .map(|q| hotmusic_quality_to_lx_default(q).to_string())
            .collect();

        let capabilities: Vec<LxPlatformCapability> = platforms
            .into_iter()
            .map(|plat| LxPlatformCapability {
                lx_key: platform_to_lx_key(&plat).unwrap_or("kw").to_string(),
                platform: plat,
                actions: vec!["musicUrl".to_string()],
                lx_qualities: lx_qualities.clone(),
                mapped_qualities: mapped_qualities.clone(),
            })
            .collect();

        let now = now_secs();
        let id = input
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("api_{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff));

        let mut clean_headers = HashMap::new();
        for (k, v) in input.headers {
            let kt = k.trim();
            let vt = v.trim();
            if !kt.is_empty() && !vt.is_empty() {
                clean_headers.insert(kt.to_string(), vt.to_string());
            }
        }

        let mut guard = self.sources.write().unwrap();
        let existing = guard
            .iter()
            .find(|s| s.id == id)
            .map(|s| (s.created_at, s.enabled));
        let entry = CustomSourceEntry {
            id: id.clone(),
            kind: CustomSourceKind::HttpApi,
            name,
            version: "HTTP API".to_string(),
            author: String::new(),
            description: input.description.trim().to_string(),
            homepage: String::new(),
            source_url: None,
            enabled: existing.map(|(_, en)| en).unwrap_or(true),
            capabilities,
            http_config: Some(HttpApiSourceConfig {
                url_template: url_tpl,
                method,
                headers: clean_headers,
                body_template: input.body_template,
                response_url_path: input.response_url_path.trim().to_string(),
            }),
            update_alert: None,
            created_at: existing.map(|(c, _)| c).unwrap_or(now),
            updated_at: now,
        };

        if let Some(pos) = guard.iter().position(|s| s.id == id) {
            guard[pos] = entry.clone();
        } else {
            guard.push(entry.clone());
        }
        self.persist_locked(&guard)?;
        Ok(entry)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<CustomSourceEntry, String> {
        let mut guard = self.sources.write().unwrap();
        let pos = guard
            .iter()
            .position(|s| s.id == id)
            .ok_or("未找到该自定义音源")?;
        guard[pos].enabled = enabled;
        guard[pos].updated_at = now_secs();
        let updated = guard[pos].clone();
        if !enabled {
            self.workers.write().unwrap().remove(id);
        }
        self.persist_locked(&guard)?;
        Ok(updated)
    }

    pub fn move_source(&self, id: &str, direction: &str) -> Result<Vec<CustomSourceEntry>, String> {
        let mut guard = self.sources.write().unwrap();
        let pos = guard
            .iter()
            .position(|s| s.id == id)
            .ok_or("未找到该自定义音源")?;
        let target_pos = match direction {
            "up" if pos > 0 => pos - 1,
            "down" if pos + 1 < guard.len() => pos + 1,
            _ => return Ok(guard.clone()),
        };
        guard.swap(pos, target_pos);
        self.persist_locked(&guard)?;
        Ok(guard.clone())
    }

    pub fn remove_source(&self, id: &str) -> Result<bool, String> {
        let mut guard = self.sources.write().unwrap();
        let before = guard.len();
        guard.retain(|s| s.id != id);
        if guard.len() == before {
            return Ok(false);
        }
        self.workers.write().unwrap().remove(id);
        self.scripts_cache.write().unwrap().remove(id);
        let _ = std::fs::remove_file(self.scripts_dir.join(format!("{id}.js")));
        self.persist_locked(&guard)?;
        Ok(true)
    }

    /// 使用指定单个音源（不论其当前全局开关）解析单曲音频直链，供「测速验证」及统一取链调用。
    pub async fn resolve_with_single_source(
        &self,
        source: &CustomSourceEntry,
        platform: Platform,
        song_mid: &str,
        filename: &str,
        hint: Option<&OnlineTrackEntry>,
    ) -> Result<(String, String), String> {
        self.resolve_with_single_source_inner(source, platform, song_mid, filename, hint, true)
            .await
    }

    async fn resolve_with_single_source_inner(
        &self,
        source: &CustomSourceEntry,
        platform: Platform,
        song_mid: &str,
        filename: &str,
        hint: Option<&OnlineTrackEntry>,
        strict_lossless: bool,
    ) -> Result<(String, String), String> {
        let target = parse_link_target(platform, song_mid, filename, hint)?;
        let enforce_lossless = strict_lossless && target.expected_lossless;
        let cap = source
            .capabilities
            .iter()
            .find(|c| c.platform == target.platform_str && c.actions.iter().any(|a| a == "musicUrl"))
            .ok_or_else(|| format!("音源「{}」不支持 {} 平台", source.name, target.platform_str))?;

        match source.kind {
            CustomSourceKind::LxScript => {
                let lx_q = pick_lx_quality_for_hotmusic(&target.quality, &cap.lx_qualities)
                    .ok_or_else(|| {
                        format!(
                            "音源「{}」未声明支持 {} 的 {} 音质",
                            source.name, target.platform_str, target.quality
                        )
                    })?
                    .to_string();
                let music_info = build_lx_music_info(&target, hint);
                let val = self
                    .dispatch_lx_action(
                        &source.id,
                        &source.name,
                        cap.lx_key.clone(),
                        "musicUrl".to_string(),
                        Some(lx_q),
                        music_info,
                    )
                    .await?;
                let url_str = val
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| val["url"].as_str().map(str::to_string))
                    .ok_or_else(|| format!("音源「{}」未返回有效链接字符串", source.name))?;
                let ekey = val["ekey"].as_str().unwrap_or("").to_string();
                let valid_url = validate_resolved_audio_url(&url_str, enforce_lossless)?;
                Ok((valid_url, ekey))
            }
            CustomSourceKind::HttpApi => {
                if !cap.mapped_qualities.iter().any(|q| q == &target.quality) {
                    return Err(format!(
                        "第三方接口「{}」未勾选支持 {} 档位",
                        source.name, target.quality
                    ));
                }
                let cfg = source
                    .http_config
                    .as_ref()
                    .ok_or("第三方接口缺少 HTTP 配置")?;
                let mut relaxed_target = target;
                relaxed_target.expected_lossless = enforce_lossless;
                execute_http_api_source(&self.http_client, cfg, &relaxed_target, hint).await
            }
        }
    }

    /// 供日常在线试听解析明文音频流（不强制要求无损后缀，允许音源自动降级返回 `.m4a`/`.mp3`/`.flac` 任意可播明文流）。
    pub async fn resolve_music_url_for_playback(
        &self,
        platform: Platform,
        song_mid: &str,
        filename: &str,
        hint: Option<&OnlineTrackEntry>,
    ) -> Result<(String, String), String> {
        self.resolve_music_url_inner(platform, song_mid, filename, hint, false)
            .await
    }

    /// 按优先级遍历全部已启用自定义音源获取音频直链。
    pub async fn resolve_music_url(
        &self,
        platform: Platform,
        song_mid: &str,
        filename: &str,
        hint: Option<&OnlineTrackEntry>,
    ) -> Result<(String, String), String> {
        self.resolve_music_url_inner(platform, song_mid, filename, hint, true)
            .await
    }

    async fn resolve_music_url_inner(
        &self,
        platform: Platform,
        song_mid: &str,
        filename: &str,
        hint: Option<&OnlineTrackEntry>,
        strict_lossless: bool,
    ) -> Result<(String, String), String> {
        let target = parse_link_target(platform, song_mid, filename, hint)?;
        let candidates: Vec<CustomSourceEntry> = self
            .sources
            .read()
            .unwrap()
            .iter()
            .filter(|s| {
                s.enabled
                    && s.capabilities.iter().any(|c| {
                        c.platform == target.platform_str
                            && c.actions.iter().any(|a| a == "musicUrl")
                    })
            })
            .cloned()
            .collect();

        if candidates.is_empty() {
            return Err(format!("未配置支持 {} 的自定义音源", target.platform_str));
        }

        let mut errors = Vec::new();
        for src in &candidates {
            match self
                .resolve_with_single_source_inner(
                    src,
                    platform,
                    song_mid,
                    filename,
                    hint,
                    strict_lossless,
                )
                .await
            {
                Ok(res) => {
                    log::info!(
                        "[自定义音源命中] {} -> {} {} ({})",
                        src.name,
                        target.platform_str,
                        target.song_mid,
                        target.quality
                    );
                    return Ok(res);
                }
                Err(e) => {
                    errors.push(format!("{}: {}", src.name, sanitize_fallback_safe_error(&e)));
                }
            }
        }
        Err(sanitize_fallback_safe_error(&errors.join("；")))
    }

    /// 当原生歌词接口未取到歌词时，尝试通过已启用洛雪脚本的 `lyric` 动作兜底。
    pub async fn resolve_lyric_fallback(&self, entry: &OnlineTrackEntry) -> Option<String> {
        let platform: Platform = entry.platform.parse().ok()?;
        let first_file = entry
            .qualities
            .first()
            .map(|q| q.filename.as_str())
            .unwrap_or("320.mp3");
        let target = parse_link_target(platform, &entry.song_mid, first_file, Some(entry)).ok()?;
        let candidates: Vec<CustomSourceEntry> = {
            let srcs = self.sources.read().unwrap();
            srcs.iter()
                .filter(|s| {
                    s.enabled
                        && s.kind == CustomSourceKind::LxScript
                        && s.capabilities.iter().any(|c| {
                            c.platform == target.platform_str
                                && c.actions.iter().any(|a| a == "lyric")
                        })
                })
                .cloned()
                .collect()
        };

        let music_info = build_lx_music_info(&target, Some(entry));
        for src in candidates {
            if let Ok(val) = self
                .dispatch_lx_action(
                    &src.id,
                    &src.name,
                    target.lx_source.to_string(),
                    "lyric".to_string(),
                    None,
                    music_info.clone(),
                )
                .await
            {
                let lrc = val["lyric"]
                    .as_str()
                    .or_else(|| val.as_str())
                    .unwrap_or("")
                    .trim();
                if !lrc.is_empty() {
                    let tlrc = val["tlyric"].as_str().unwrap_or("").trim();
                    if tlrc.is_empty() {
                        return Some(lrc.to_string());
                    } else {
                        return Some(format!("{lrc}\n{tlrc}"));
                    }
                }
            }
        }
        None
    }

    /// 当曲目缺少封面地址时，尝试通过已启用洛雪脚本的 `pic` 动作兜底。
    pub async fn resolve_pic_fallback(&self, entry: &OnlineTrackEntry) -> Option<String> {
        let platform: Platform = entry.platform.parse().ok()?;
        let first_file = entry
            .qualities
            .first()
            .map(|q| q.filename.as_str())
            .unwrap_or("320.mp3");
        let target = parse_link_target(platform, &entry.song_mid, first_file, Some(entry)).ok()?;
        let candidates: Vec<CustomSourceEntry> = {
            let srcs = self.sources.read().unwrap();
            srcs.iter()
                .filter(|s| {
                    s.enabled
                        && s.kind == CustomSourceKind::LxScript
                        && s.capabilities.iter().any(|c| {
                            c.platform == target.platform_str
                                && c.actions.iter().any(|a| a == "pic")
                        })
                })
                .cloned()
                .collect()
        };

        let music_info = build_lx_music_info(&target, Some(entry));
        for src in candidates {
            if let Ok(val) = self
                .dispatch_lx_action(
                    &src.id,
                    &src.name,
                    target.lx_source.to_string(),
                    "pic".to_string(),
                    None,
                    music_info.clone(),
                )
                .await
            {
                if let Some(u) = val.as_str().filter(|s| s.starts_with("http://") || s.starts_with("https://")) {
                    return Some(u.to_string());
                }
            }
        }
        None
    }

    pub fn get_by_id(&self, id: &str) -> Option<CustomSourceEntry> {
        self.sources
            .read()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .cloned()
    }

    fn persist_locked(&self, list: &[CustomSourceEntry]) -> Result<(), String> {
        let snap = CustomSourcesSnapshot {
            sources: list.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&snap)
            .map_err(|e| format!("序列化自定义音源配置失败: {e}"))?;
        let tmp = self.manifest_path.with_extension("json.tmp");
        std::fs::write(&tmp, bytes).map_err(|e| format!("写入自定义音源临时文件失败: {e}"))?;
        #[cfg(windows)]
        if self.manifest_path.exists() {
            std::fs::copy(&tmp, &self.manifest_path)
                .map_err(|e| format!("更新自定义音源配置文件失败: {e}"))?;
            let _ = std::fs::remove_file(&tmp);
            return Ok(());
        }
        std::fs::rename(&tmp, &self.manifest_path)
            .map_err(|e| format!("保存自定义音源配置文件失败: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hotdownloader_core::task::contract::QualityItem;

    #[tokio::test]
    async fn lx_script_sandbox_supports_http_crypto_buffer_zlib_and_music_url() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("accept failed: {e}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            let mut buf = Vec::new();
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut tmp = [0u8; 512];
                let n = stream.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let req_text = String::from_utf8_lossy(&buf);
            assert!(req_text.contains("GET /resolve?src=tx&mid=0039MnYb0qxYhV&q=flac24bit"));
            let body = r#"{"code":0,"data":{"url":"https://cdn.example.org/lossless/sunny_24bit.flac"}}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let script = format!(
            r#"/**
 * @name 测试全功能洛雪源
 * @description 验证 crypto / buffer / zlib / request / rawScript 完整性
 * @version 2.1.0
 * @author HotMusicTest
 */
const {{ EVENT_NAMES, request, on, send, utils, currentScriptInfo }} = globalThis.lx;

if (!currentScriptInfo.rawScript.includes("@name 测试全功能洛雪源")) {{
  throw new Error("rawScript mismatch");
}}

const md5Val = utils.crypto.md5("abc");
if (md5Val !== "900150983cd24fb0d6963f7d28e17f72") {{
  throw new Error("md5 mismatch: " + md5Val);
}}

const aesOut = utils.crypto.aesEncrypt(
  utils.buffer.from(new Uint8Array(16)),
  "aes-128-ecb",
  utils.buffer.from(new Uint8Array(16)),
  ""
);
if (!utils.buffer.bufToString(aesOut, "hex").startsWith("66e94bd4ef8a2c3b884cfa59ca342b2e")) {{
  throw new Error("aes mismatch");
}}

on(EVENT_NAMES.request, async ({{ source, action, info }}) => {{
  if (action !== "musicUrl") throw new Error("unsupported action");
  const compressed = await utils.zlib.deflate(utils.buffer.from(info.musicInfo.songmid));
  const inflated = utils.buffer.bufToString(await utils.zlib.inflate(compressed), "utf8");
  return new Promise((resolve, reject) => {{
    request(
      `http://{addr}/resolve?src=${{source}}&mid=${{inflated}}&q=${{info.type}}`,
      {{ method: "GET", headers: {{ "X-Test": md5Val }} }},
      (err, resp) => {{
        if (err) return reject(err);
        // 同时测试 JSON.parse(resp.body) 与直接读取对象属性两种主流脚本写法
        const parsed = JSON.parse(resp.body);
        if (parsed.code === 0 && resp.body.data.url) {{
          resolve(resp.body.data.url);
        }} else {{
          reject(new Error("no url"));
        }}
      }}
    );
  }});
}});

send(EVENT_NAMES.inited, {{
  status: true,
  sources: {{
    tx: {{ name: "QQ音乐", type: "music", actions: ["musicUrl"], qualitys: ["128k", "320k", "flac", "flac24bit"] }},
    wy: {{ name: "网易云", type: "music", actions: ["musicUrl"], qualitys: ["128k", "320k", "flac"] }},
    mg: {{ name: "咪咕", type: "music", actions: ["musicUrl"], qualitys: ["128k", "320k", "flac", "flac24bit"] }}
  }}
}});
"#
        );

        let dir = std::env::temp_dir().join(format!("hm-lx-test-{:x}", rand::random::<u64>()));
        let store = CustomSourceStore::load(&dir, reqwest::Client::new());
        let entry = store
            .import_lx_script(script, None, None, None)
            .await
            .unwrap();
        assert_eq!(entry.name, "测试全功能洛雪源");
        assert_eq!(entry.version, "2.1.0");
        assert!(store.has_enabled_source_for_platform("qqmusic"));
        assert!(store.has_enabled_source_for_platform("netease"));
        assert!(store.has_enabled_source_for_platform("migu"));

        let track = OnlineTrackEntry {
            guid: "f07d0000000000000000000000000001".into(),
            platform: "qqmusic".into(),
            song_id: 102065756,
            song_mid: "0039MnYb0qxYhV".into(),
            media_mid: "0039MnYb0qxYhV".into(),
            title: "晴天".into(),
            artist: "周杰伦".into(),
            artists: vec![],
            album: "叶惠美".into(),
            duration_s: 269,
            cover_url: String::new(),
            qualities: vec![QualityItem {
                quality: "hires".into(),
                filename: "RSM10039MnYb0qxYhV.mflac".into(),
                size: 55_000_000,
            }],
            top_quality: "hires".into(),
            is_favorite: false,
            saved_path: None,
            updated_at: 0,
        };

        let (url, ekey) = store
            .resolve_music_url(
                Platform::QqMusic,
                "0039MnYb0qxYhV",
                "RSM10039MnYb0qxYhV.mflac",
                Some(&track),
            )
            .await
            .unwrap();
        assert_eq!(url, "https://cdn.example.org/lossless/sunny_24bit.flac");
        assert!(ekey.is_empty());

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn lx_sandbox_supports_concurrent_multi_source_race_and_due_time_timers() {
        // 慢速上游：睡眠 3 秒（若串行阻塞则会拖慢快源，若 25s 超时定时器先触发则会误报错）
        let slow_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        slow_listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Ok((mut s, _)) = slow_listener.accept() {
                    std::thread::sleep(Duration::from_secs(3));
                    let _ = s.write_all(b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\n\r\n");
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        // 快速上游：立即返回无损直链
        let fast_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let fast_addr = fast_listener.local_addr().unwrap();
        fast_listener.set_nonblocking(true).unwrap();
        let fast_srv = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut s = loop {
                match fast_listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            s.set_nonblocking(false).unwrap();
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            let body = r#"{"url":"https://cdn.example.org/fast_winner.flac"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        });

        // 模拟 juhe.js 聚合源模式：先注册 25000ms 超时定时器，再并发发起慢源+快源竞速，且初始化时注册 600s 后台轮询定时器
        let script = format!(
            r#"/**
 * @name 多源并发竞速测试源
 * @version 2.0.0
 */
const {{ EVENT_NAMES, request, on, send }} = globalThis.lx;
setTimeout(() => {{ request("http://{slow_addr}/poll", () => {{}}); }}, 600000);

on(EVENT_NAMES.request, ({{ source, action }}) => {{
  return new Promise((resolve, reject) => {{
    let settled = false;
    const timer = setTimeout(() => {{
      if (!settled) {{ settled = true; reject(new Error("聚合取链超时(25s)")); }}
    }}, 25000);

    const endpoints = ["http://{slow_addr}/slow", "http://{fast_addr}/fast"];
    let failures = 0;
    for (const ep of endpoints) {{
      request(ep, {{ timeout: 8000 }}, (err, resp) => {{
        if (!err && resp && resp.body && resp.body.url) {{
          if (!settled) {{
            settled = true;
            clearTimeout(timer);
            resolve(resp.body.url);
          }}
        }} else {{
          failures++;
          if (failures >= endpoints.length && !settled) {{
            settled = true;
            clearTimeout(timer);
            reject(new Error("all failed"));
          }}
        }}
      }});
    }}
  }});
}});

send(EVENT_NAMES.inited, {{
  status: true,
  sources: {{ kw: {{ name: "酷我", type: "music", actions: ["musicUrl"], qualitys: ["flac"] }} }}
}});
"#
        );

        let dir = std::env::temp_dir().join(format!("hm-lx-race-{:x}", rand::random::<u64>()));
        let store = CustomSourceStore::load(&dir, reqwest::Client::new());
        let entry = store.import_lx_script(script, None, None, None).await.unwrap();
        let t0 = Instant::now();
        let (url, _) = store
            .resolve_with_single_source(&entry, Platform::Kuwo, "228908", "2000.flac", None)
            .await
            .unwrap();
        assert_eq!(url, "https://cdn.example.org/fast_winner.flac");
        assert!(t0.elapsed() < Duration::from_secs(2), "竞速耗时过长: {:?}", t0.elapsed());

        fast_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn lx_sandbox_settles_inflight_init_version_check_without_deadlocking_actions() {
        // 模拟 fish_music 初始化期间同步触发 inited 的同时发起后台 version.json 请求并保存在全局 updateTask 锁中：
        // 若初始化结束中止 HTTP 时未调用 JS 回调，后续所有 musicUrl await updateTask 将永久死锁。
        let version_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let version_addr = version_listener.local_addr().unwrap();
        version_listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Ok((_s, _)) = version_listener.accept() {
                    std::thread::sleep(Duration::from_secs(2));
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let api_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        api_listener.set_nonblocking(true).unwrap();
        let api_srv = std::thread::spawn(move || {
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
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            let body = r#"{"url":"https://isure6.stream.qqmusic.qq.com/C6000039MnYb0qxYhV.m4a"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        });

        let script = format!(
            r#"/**
 * @name 初始化后台锁防死锁测试源
 * @version 1.9.0
 */
const {{ EVENT_NAMES, request, on, send }} = globalThis.lx;
let updateTask = new Promise((resolve) => {{
  request("http://{version_addr}/version.json", {{ timeout: 8000 }}, () => {{
    updateTask = null;
    resolve();
  }});
}});

on(EVENT_NAMES.request, async ({{ source, action }}) => {{
  if (updateTask) await updateTask;
  return new Promise((resolve, reject) => {{
    request("http://{api_addr}/resolve", {{ timeout: 5000 }}, (err, resp) => {{
      if (err) return reject(err);
      resolve(resp.body.url);
    }});
  }});
}});

send(EVENT_NAMES.inited, {{
  status: true,
  sources: {{ tx: {{ name: "QQ音乐", type: "music", actions: ["musicUrl"], qualitys: ["128k", "320k", "flac"] }} }}
}});
"#
        );

        let dir = std::env::temp_dir().join(format!("hm-lx-initlock-{:x}", rand::random::<u64>()));
        let store = CustomSourceStore::load(&dir, reqwest::Client::new());
        let _entry = store.import_lx_script(script, None, None, None).await.unwrap();

        // 在线试听模式允许 flac 请求回退返回 .m4a 明文流
        let (url, key) = store
            .resolve_music_url_for_playback(
                Platform::QqMusic,
                "0039MnYb0qxYhV",
                "F0M00039MnYb0qxYhV.mflac",
                None,
            )
            .await
            .unwrap();
        assert!(key.is_empty());
        assert_eq!(url, "https://isure6.stream.qqmusic.qq.com/C6000039MnYb0qxYhV.m4a");

        api_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
