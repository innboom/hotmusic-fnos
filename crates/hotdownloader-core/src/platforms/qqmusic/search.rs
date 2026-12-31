//! QQ 音乐搜索模块。
//!
//! 通过 QQ 音乐搜索接口查询歌曲、歌手和专辑，返回解析后的列表和分页信息。
//! 歌曲解析复用 [`super::parser::parse_song`] 函数。
//!
//! # 接口版本与回退策略
//!
//! - **Desktop**（`DoSearchForQQMusicDesktop`）用于桌面端和网页端，结果分别取自
//!   `body.song.list`、`body.singer.list` 和 `body.album.list`。
//! - **Lite**（`DoSearchForQQMusicLite`）用于旧版移动端，结果分别取自
//!   `body.item_song`、`body.singer` 和 `body.item_album`。
//! - **Mobile**（`DoSearchForQQMusicMobile`）用于 Android 单曲搜索，结果取自 `body.item_song`。
//!
//! 歌手和专辑搜索按 Desktop → Lite 回退。单曲搜索按 Desktop → Lite → Mobile 回退。
//! 合法空结果会直接返回。单曲接口均触发风控时，错误信息中提示可在 10 秒后重搜。

mod songs;
pub use songs::search_songs;

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rand::Rng;
use serde_json::{json, Value};

use crate::platforms::{get_guid, CLIENT};

/// 纯 Rust 标准 SHA-1 摘要（用于生成 QQ 音乐 `musics.fcg?sign=zzc...` 请求签名，免引入额外依赖）。
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(((data.len() + 9 + 63) / 64) * 64);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

/// 生成 QQ 音乐 `musics.fcg` 请求所需的 `zzc` 签名，避免免登录状态下访问无签名 `musicu.fcg` 触发 `req.code=2001` 风控。
pub(crate) fn zzc_sign(text: &str) -> String {
    const PART_1_INDEXES: [usize; 8] = [23, 14, 6, 36, 16, 40, 7, 19];
    const PART_2_INDEXES: [usize; 8] = [16, 1, 32, 12, 19, 27, 8, 5];
    const SCRAMBLE_VALUES: [u8; 20] = [
        89, 39, 179, 150, 218, 82, 58, 252, 177, 52, 186, 123, 120, 64, 242, 133, 143, 161, 121,
        179,
    ];

    let digest = sha1_digest(text.as_bytes());
    let mut hex = String::with_capacity(40);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    let hex_bytes = hex.as_bytes();

    let mut part1 = String::with_capacity(8);
    for &idx in &PART_1_INDEXES {
        if idx < hex_bytes.len() {
            part1.push(hex_bytes[idx] as char);
        }
    }
    let mut part2 = String::with_capacity(8);
    for &idx in &PART_2_INDEXES {
        if idx < hex_bytes.len() {
            part2.push(hex_bytes[idx] as char);
        }
    }

    let mut scrambled = [0u8; 20];
    for i in 0..20 {
        scrambled[i] = SCRAMBLE_VALUES[i] ^ digest[i];
    }
    let b64_part: String = B64
        .encode(scrambled)
        .chars()
        .filter(|c| !matches!(c, '\\' | '/' | '+' | '='))
        .collect();

    format!("zzc{part1}{b64_part}{part2}").to_ascii_lowercase()
}

/// 供登录、凭据续期、无损取链与每日推荐复用的带 `zzc` 签名高可用请求封装：
/// 优先走 `u.y.qq.com/cgi-bin/musics.fcg?sign=zzc...` 与备用网关 `u6.y.qq.com`，
/// 遇到网络抖动或 `2001` / `429` 未签名网关风控时自动切换节点，最后兜底 `musicu.fcg`。
pub(crate) async fn post_musicu_signed(
    client: &reqwest::Client,
    body: &Value,
    sub_key: Option<&str>,
) -> Result<Value, String> {
    let body_str =
        serde_json::to_string(body).map_err(|e| format!("序列化 QQ 音乐请求失败: {e}"))?;
    let sign = zzc_sign(&body_str);
    let endpoints = [
        format!("https://u.y.qq.com/cgi-bin/musics.fcg?sign={sign}"),
        format!("https://u6.y.qq.com/cgi-bin/musics.fcg?sign={sign}"),
        "https://u.y.qq.com/cgi-bin/musicu.fcg".to_string(),
    ];

    let mut last_err = String::new();
    let mut rate_limited_code: Option<i64> = None;

    for url in endpoints {
        let resp = match client
            .post(&url)
            .header("Referer", "https://y.qq.com/")
            .header("Origin", "https://y.qq.com")
            .header("Content-Type", "application/json")
            .body(body_str.clone())
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("网络错误: {e}");
                continue;
            }
        };

        if !resp.status().is_success() {
            last_err = format!("HTTP 状态异常: {}", resp.status());
            continue;
        }

        let text = match resp.text().await {
            Ok(t) => t,
            Err(e) => {
                last_err = format!("读取响应失败: {e}");
                continue;
            }
        };

        let data: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                last_err = format!("解析响应失败: {e}");
                continue;
            }
        };

        let top_code = data["code"].as_i64();
        let sub_code = sub_key.and_then(|k| data.get(k)).and_then(|n| n["code"].as_i64());
        if matches!(top_code, Some(2001 | 429)) || matches!(sub_code, Some(2001 | 429)) {
            let c = sub_code.or(top_code).unwrap_or(2001);
            rate_limited_code = Some(c);
            last_err = format!("接口错误: code={c}");
            continue;
        }

        return Ok(data);
    }

    if let Some(code) = rate_limited_code {
        Err(format!(
            "接口错误: code={code}（QQ 音乐接口触发风控限制，请稍后重试或切到「手动填入凭据」登录）"
        ))
    } else if last_err.is_empty() {
        Err("网络错误: QQ 音乐网关不可达".into())
    } else {
        Err(last_err)
    }
}

/// 生成单次搜索请求使用的 `searchid`。
///
/// 格式为 `guid + 5 位随机数字后缀`，用于模拟客户端每次搜索生成的唯一标识，
/// 降低被服务端识别为固定请求模式的风险。
pub(crate) fn get_search_id() -> String {
    let mut rng = rand::rng();
    let suffix: u32 = rng.random_range(0..100_000);
    format!("{}{:05}", get_guid(), suffix)
}

/// QQ 音乐搜索接口版本。
///
/// 不同版本不仅 `method` 不同，`comm` 公共参数和响应字段路径也不同，
/// 因此把「method + comm + 字段路径 + 展示名」聚合在一起，避免在调用处散落分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchApiVersion {
    /// 新版 Desktop 接口 `DoSearchForQQMusicDesktop`。
    ///
    /// 响应字段：
    /// - 歌曲：`req.data.body.song.list`
    /// - 歌手：`req.data.body.singer.list`
    /// - 专辑：`req.data.body.album.list`
    ///
    /// 专辑字段名：`albumMID` / `albumName` / `albumPic` / `publicTime` / `song_count`。
    Desktop,

    /// 旧版移动端 Lite 接口 `DoSearchForQQMusicLite`。
    ///
    /// 响应字段：
    /// - 歌曲：`req.data.body.item_song`
    /// - 歌手：`req.data.body.singer`
    /// - 专辑：`req.data.body.item_album`
    ///
    /// 专辑字段名：`albummid` / `name` / `pic` / `description` / `song_num`。
    Lite,
    /// Android 按类型搜索，单曲列表同样位于 `body.item_song`。
    Mobile,
}

impl SearchApiVersion {
    /// 歌手和专辑搜索的接口顺序，前面的先尝试，失败后依次回退。
    ///
    /// 当前顺序：Desktop → Lite。若将来需要调整主备关系，只需改这里。
    const ALL: [Self; 2] = [Self::Desktop, Self::Lite];

    /// 返回该版本对应的服务端 method 名。
    fn method(self) -> &'static str {
        match self {
            Self::Desktop => "DoSearchForQQMusicDesktop",
            Self::Lite => "DoSearchForQQMusicLite",
            Self::Mobile => "DoSearchForQQMusicMobile",
        }
    }

    /// 返回该版本对应的 `comm` 公共参数。
    ///
    /// Desktop 使用桌面端标识（`ct=19`、`cv=2151`）。Lite 和 Mobile 共用移动端设备参数
    /// （`ct=11`、`cv=14090508`、机型、ROM 等）。
    fn comm(self) -> Value {
        match self {
            Self::Desktop => desktop_comm(),
            Self::Lite | Self::Mobile => mobile_comm(),
        }
    }

    /// 版本展示名，用于拼接错误信息，方便定位是哪个接口失败。
    fn name(self) -> &'static str {
        match self {
            Self::Desktop => "Desktop",
            Self::Lite => "Lite",
            Self::Mobile => "Mobile",
        }
    }
}

#[derive(Debug)]
enum SearchError {
    RateLimited(String),
    Failed(String),
}

impl From<SearchError> for String {
    fn from(error: SearchError) -> Self {
        match error {
            SearchError::RateLimited(message) => format!("当前搜索被风控（{message}），请稍后再试"),
            SearchError::Failed(message) => message,
        }
    }
}

/// 共用搜索请求，向 `musicu.fcg` 发送 POST，校验状态后返回 `req.data`。
///
/// # 参数
///
/// - `keyword` 为搜索关键字。
/// - `page` 为页码，从 1 开始。
/// - `limit` 为每页数量。
/// - `search_type` 为搜索类型，`0` 表示歌曲，`1` 表示歌手，`2` 表示专辑。
///   各类型对应不同的响应列表字段。
/// - `api` 为接口版本，决定请求的 `method` 和 `comm`。
///
/// # 校验
///
/// 顶层 `code` 和业务层 `req.code` 都必须为 `0`。业务码 `2001`、`429` 和 HTTP 429
/// 归为风控错误，供单曲搜索汇总各接口的失败原因。
async fn search_request(
    keyword: &str,
    page: u32,
    limit: u32,
    search_type: u32,
    api: SearchApiVersion,
) -> Result<Value, SearchError> {
    // `comm` 和 `req.method` 随接口版本变化，`req.param` 采用共用结构。
    let request_body = json!({
        "comm": api.comm(),
        "req": {
            "module": "music.search.SearchCgiService",
            "method": api.method(),
            "param": {
                // 0 搜索歌曲，1 搜索歌手，2 搜索专辑
                "search_type": search_type,
                "query": keyword,
                "page_num": page,
                "num_per_page": limit,
                // 每次搜索动态生成，模拟客户端行为
                "searchid": get_search_id(),
                "remoteplace": "txt.newclient.top",
                // 以下为客户端固定参数，含义与搜索过滤/高亮/分组有关
                "highlight": 0,
                "nqc_flag": 0,
                "multi_zhida": 0,
                "cat": 2,
                "grp": 1,
                "sin": 0,
                "sem": 0
            }
        }
    });

    let mut response = musicu_request(&request_body).await?;
    // 共用入口先检查顶层状态，这里再检查当前搜索子请求。
    check_code(&response["req"]["code"], "req.code")?;
    Ok(response["req"]["data"].take())
}

async fn musicu_request(body: &Value) -> Result<Value, SearchError> {
    let body_str = serde_json::to_string(body)
        .map_err(|e| SearchError::Failed(format!("序列化搜索请求失败: {e}")))?;
    let sign = zzc_sign(&body_str);

    // 优先走带 zzc 签名的 musics.fcg 主备高可用网关（解决未签名 musicu.fcg 免登录报 req.code=2001 风控）
    let endpoints = [
        format!("https://u.y.qq.com/cgi-bin/musics.fcg?sign={sign}"),
        format!("https://u6.y.qq.com/cgi-bin/musics.fcg?sign={sign}"),
    ];

    let mut last_err = None;
    for url in endpoints {
        let res = request_json(
            CLIENT
                .post(&url)
                .header("User-Agent", "QQMusic 14090508(android 12)")
                .header("Referer", "https://y.qq.com")
                .header("Content-Type", "application/json")
                .body(body_str.clone()),
        )
        .await;

        match res {
            Ok(data) => {
                check_code(&data["code"], "code")?;
                // 若主节点子请求仍返回风控码，继续尝试备用网关 u6.y.qq.com
                if matches!(
                    data["req"]["code"].as_i64(),
                    Some(2001 | 429)
                ) {
                    last_err = Some(SearchError::RateLimited(format!(
                        "req.code={}",
                        data["req"]["code"]
                    )));
                    continue;
                }
                return Ok(data);
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| SearchError::Failed("QQ 音乐搜索网关不可达".into())))
}

async fn request_json(request: reqwest::RequestBuilder) -> Result<Value, SearchError> {
    let response = request
        .send()
        .await
        .map_err(|error| SearchError::Failed(format!("网络错误: {error}")))?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(SearchError::RateLimited("HTTP 429".into()));
    }
    if !status.is_success() {
        return Err(SearchError::Failed(format!("HTTP {status}")));
    }
    response
        .json()
        .await
        .map_err(|error| SearchError::Failed(format!("读取或解析响应失败: {error}")))
}

fn check_code(code: &Value, field: &str) -> Result<(), SearchError> {
    match code.as_i64().or_else(|| code.as_str()?.parse().ok()) {
        Some(0) => Ok(()),
        Some(2001 | 429) => Err(SearchError::RateLimited(format!("{field}={code}"))),
        _ => Err(SearchError::Failed(format!("接口错误: {field}={code}"))),
    }
}

/// 新版 Desktop 接口使用的 `comm` 公共参数。
///
/// 参考实现：<https://github.com/lyswhut/lx-music-desktop/blob/323e4bac505da428adae8db6b58039fb2b36b86d/src/renderer/utils/musicSdk/tx/musicSearch.js#L14>
pub(super) fn desktop_comm() -> Value {
    json!({
        "_channelid": "0",
        "_os_version": "6.2.9200-2",
        "ct": "19",
        "cv": "2151",
        "guid": get_guid(),
        "patch": "118",
        "psrf_access_token_expiresAt": 0,
        "psrf_qqaccess_token": "",
        "psrf_qqopenid": "",
        "psrf_qqunionid": "",
        "tmeAppID": "qqmusic",
        "tmeLoginType": 0,
        "uin": "0",
        "wid": "7223299733393904640",
    })
}

/// 旧版移动端 Lite 接口使用的 `comm` 公共参数。
///
/// 参考实现：<https://github.com/lyswhut/lx-music-desktop/blob/9c364b482e5621a1d38b50e8610d2fb974457e6e/src/renderer/utils/musicSdk/tx/musicSearch.js#L14>
pub(super) fn mobile_comm() -> Value {
    json!({
        "ct": "11",
        "cv": "14090508",
        "v": "14090508",
        "tmeAppID": "qqmusic",
        "guid": get_guid(),
        "phonetype": "EBG-AN10",
        "deviceScore": "553.47",
        "devicelevel": "50",
        "newdevicelevel": "20",
        "rom": "HuaWei/EMOTION/EmotionUI_14.2.0",
        "os_ver": "12",
        "OpenUDID": "0",
        "OpenUDID2": "0",
        "QIMEI36": "0",
        "udid": "0",
        "chid": "0",
        "aid": "0",
        "oaid": "0",
        "taid": "0",
        "tid": "0",
        "wid": "0",
        "uid": "0",
        "sid": "0",
        "modeSwitch": "6",
        "teenMode": "0",
        "ui_mode": "2",
        "nettype": "1020",
        "v4ip": ""
    })
}

/// 搜索歌手，返回 JSON 字符串，包含 `artists` 和 `has_more`。
///
/// 先请求 Desktop，失败时回退 Lite。
pub async fn search_artists(keyword: String, page: u32, limit: u32) -> Result<String, String> {
    let mut errors: Vec<String> = Vec::new();
    for api in SearchApiVersion::ALL {
        match search_artists_with(api, &keyword, page, limit).await {
            Ok(result) => return Ok(result),
            Err(e) => errors.push(format!("{} 接口: {}", api.name(), e)),
        }
    }
    Err(format!(
        "搜索歌手失败，所有接口均不可用: {}",
        errors.join("; ")
    ))
}

/// 使用指定接口版本执行一次歌手搜索。
async fn search_artists_with(
    api: SearchApiVersion,
    keyword: &str,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    let data = search_request(keyword, page, limit, 1, api).await?;

    // 歌手列表路径：Desktop 为 body.singer.list，Lite 为 body.singer
    let items = match api {
        SearchApiVersion::Desktop => data["body"]["singer"]["list"].as_array(),
        SearchApiVersion::Lite | SearchApiVersion::Mobile => data["body"]["singer"].as_array(),
    }
    .ok_or("未找到歌手列表")?;

    let artists: Vec<Value> = items
        .iter()
        .filter_map(super::artist::parse_artist)
        .collect();

    Ok(json!({
        "artists": artists,
        // 列表为空时也视为无更多结果；否则读取 meta.nextpage
        "has_more": !items.is_empty() && data["meta"]["nextpage"].as_i64().unwrap_or(-1) != -1
    })
    .to_string())
}

/// 搜索专辑，返回 JSON 字符串，包含 `albums` 和 `has_more`。
///
/// 先请求 Desktop，失败时回退 Lite。
/// 两个版本不仅列表路径不同，专辑字段名也不同，具体映射见
/// [`search_albums_with`] 内部说明。
pub async fn search_albums(
    separator: &str,
    keyword: String,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    let mut errors: Vec<String> = Vec::new();
    for api in SearchApiVersion::ALL {
        match search_albums_with(api, separator, &keyword, page, limit).await {
            Ok(result) => return Ok(result),
            Err(e) => errors.push(format!("{} 接口: {}", api.name(), e)),
        }
    }
    Err(format!(
        "搜索专辑失败，所有接口均不可用: {}",
        errors.join("; ")
    ))
}

/// 使用指定接口版本执行一次专辑搜索。
///
/// # 新旧字段映射
///
/// | 语义       | Desktop 字段   | Lite 字段      |
/// |------------|----------------|----------------|
/// | 专辑 MID   | `albumMID`     | `albummid`     |
/// | 专辑名     | `albumName`    | `name`         |
/// | 封面       | `albumPic`     | `pic`          |
/// | 发行时间   | `publicTime`   | `description`  |
/// | 歌曲数     | `song_count`   | `song_num`     |
///
/// 列表路径：Desktop 为 `body.album.list`，Lite 为 `body.item_album`。
async fn search_albums_with(
    api: SearchApiVersion,
    separator: &str,
    keyword: &str,
    page: u32,
    limit: u32,
) -> Result<String, String> {
    let data = search_request(keyword, page, limit, 2, api).await?;

    // 专辑列表路径随版本变化
    let items = match api {
        SearchApiVersion::Desktop => data["body"]["album"]["list"].as_array(),
        SearchApiVersion::Lite | SearchApiVersion::Mobile => data["body"]["item_album"].as_array(),
    }
    .ok_or("未找到专辑列表")?;

    // 按版本选择字段名，避免在每个字段上写 match
    let (mid_key, name_key, pic_key, date_key, count_key) = match api {
        SearchApiVersion::Desktop => (
            "albumMID",
            "albumName",
            "albumPic",
            "publicTime",
            "song_count",
        ),
        SearchApiVersion::Lite | SearchApiVersion::Mobile => {
            ("albummid", "name", "pic", "description", "song_num")
        }
    };

    let albums: Vec<Value> = items
        .iter()
        .filter_map(|item| {
            // 没有有效 mid 的专辑直接丢弃
            let mid = item[mid_key].as_str().filter(|s| !s.is_empty())?;
            let artists = super::parser::parse_artists(&item["singer_list"]);
            let artist = artists
                .iter()
                .filter_map(|artist| artist["name"].as_str())
                .collect::<Vec<_>>()
                .join(separator);
            Some(json!({
                "id": mid,
                "name": item[name_key].as_str().unwrap_or(""),
                "artist": artist,
                "artists": artists,
                // 封面统一升级为 https
                "coverUrl": item[pic_key].as_str().unwrap_or("").replace("http://", "https://"),
                "publishDate": item[date_key].as_str().unwrap_or(""),
                // 歌曲数兼容数字和字符串两种返回形式
                "songCount": item[count_key]
                    .as_u64()
                    .or_else(|| item[count_key].as_str().and_then(|s| s.parse().ok()))
                    .unwrap_or(0)
            }))
        })
        .collect();

    Ok(json!({
        "albums": albums,
        "has_more": data["meta"]["nextpage"].as_i64().unwrap_or(-1) != -1
    })
    .to_string())
}
