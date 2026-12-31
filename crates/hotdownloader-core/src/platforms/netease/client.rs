//! 网易云 HTTP 请求、分页校验及游客会话管理。
use super::crypto::{decode, eapi, weapi};
use base64::{engine::general_purpose::STANDARD, Engine};
use md5::{Digest, Md5};
use serde_json::{json, Value};

const PC_DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; WOW64) AppleWebKit/537.36 (KHTML, like Gecko) Safari/537.36 Chrome/91.0.4472.164 NeteaseMusicDesktop/3.1.29.205117";

pub(super) fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
pub(super) fn validate_id(value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0 && value.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| "无效的网易云 ID".into())
}

pub(super) fn page_offset(page: u32, limit: u32) -> Result<u64, String> {
    if page == 0 || limit == 0 || limit > 100 {
        return Err("无效的分页参数".into());
    }
    let offset = u64::from(page - 1) * u64::from(limit);
    if offset > u64::from(u32::MAX) {
        return Err("分页偏移过大".into());
    }
    Ok(offset)
}

pub(super) fn cookie_value<'a>(cookie: &'a str, name: &str) -> &'a str {
    cookie
        .split(';')
        .filter_map(|p| p.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
        .unwrap_or("")
}

pub(super) async fn request(
    path: &str,
    mut data: Value,
    cookie: &str,
    encrypted_api: bool,
) -> Result<(Value, String), String> {
    let mut cookies = cookie.to_string();
    let (form, url) = if encrypted_api {
        let mut header = json!({
            "os": "android",
            "appver": "8.10.05",
            "osver": "12",
            "versioncode": "140",
            "resolution": "1920x1080",
            "__csrf": cookie_value(cookie,"__csrf"),
            "requestId": format!("{}_{}", now_millis(), rand::random::<u16>())
        });
        let music_u = cookie_value(cookie, "MUSIC_U");
        if !music_u.is_empty() {
            header["MUSIC_U"] = json!(music_u);
        } else {
            let music_a = cookie_value(cookie, "MUSIC_A");
            if !music_a.is_empty() {
                header["MUSIC_A"] = json!(music_a);
            }
        }
        for key in ["deviceId", "NMTID"] {
            let value = cookie_value(cookie, key);
            if !value.is_empty() {
                header[key] = json!(value);
            }
        }
        cookies = header
            .as_object()
            .unwrap()
            .iter()
            .filter_map(|(k, v)| {
                let s = v.as_str().unwrap_or("");
                (!s.is_empty()).then(|| format!("{k}={s}"))
            })
            .collect::<Vec<_>>()
            .join("; ");
        data["header"] = header;
        (
            vec![("params", eapi(path, &data))],
            format!(
                "https://interface.music.163.com/eapi{}",
                path.strip_prefix("/api").ok_or("网易云接口路径无效")?
            ),
        )
    } else {
        if cookie_value(&cookies, "os").is_empty() {
            if cookies.trim().is_empty() {
                cookies = "os=pc; WEVNSM=1.0.0; __remember_me=true".to_string();
            } else {
                cookies = format!("os=pc; WEVNSM=1.0.0; __remember_me=true; {cookies}");
            }
        }
        data["csrf_token"] = json!(cookie_value(&cookies, "__csrf"));
        (
            weapi(&data),
            format!(
                "https://music.163.com/weapi{}",
                path.strip_prefix("/api").ok_or("网易云接口路径无效")?
            ),
        )
    };
    let response = super::super::CLIENT
        .post(url)
        .header("Referer", "https://music.163.com/")
        .header("Cookie", cookies)
        .form(&form)
        .send()
        .await
        .map_err(|e| format!("网易云网络请求失败: {e}"))?
        .error_for_status()
        .map_err(|e| format!("网易云 HTTP 请求失败: {e}"))?;
    let set_cookie = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .collect::<Vec<_>>()
        .join("; ");
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("读取网易云响应失败: {e}"))?;
    let value = decode(&bytes)?;
    let code = value["code"].as_i64().unwrap_or(200);
    if code != 200 && ![800, 801, 802, 803].contains(&code) {
        let message = value["message"]
            .as_str()
            .or(value["msg"].as_str())
            .unwrap_or("平台拒绝请求");
        return Err(format!("网易云请求失败 ({code}): {message}"));
    }
    Ok((value, set_cookie))
}

pub(super) async fn api(path: &str, data: Value, cookie: &str) -> Result<Value, String> {
    request(path, data, cookie, false).await.map(|(v, _)| v)
}

fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 桌面客户端 `eapi` 专用通道（`interfacepc.music.163.com/eapi/...`，网络异常时自动回退 `interface.music.163.com`）。
/// 用于扫码登录（`type=3`）、账号状态校验与 Token 刷新，避免网页端 `weapi` 因缺少浏览器 Watchman JS 指纹触发 `-462` / `8821` 风控。
pub(super) async fn pc_eapi_request(
    path: &str,
    mut data: Value,
    header_obj: Value,
    extra_cookies: &[(&str, &str)],
) -> Result<(Value, String), String> {
    let suffix = path.strip_prefix("/api").ok_or("网易云接口路径无效")?;
    let mut cookie_parts = Vec::new();
    if let Some(obj) = header_obj.as_object() {
        for (k, v) in obj {
            let s = v.as_str().unwrap_or("");
            if !s.is_empty() {
                cookie_parts.push(format!("{}={}", encode_uri_component(k), encode_uri_component(s)));
            }
        }
    }
    for (ek, ev) in extra_cookies {
        if !ev.is_empty()
            && header_obj
                .get(*ek)
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
        {
            cookie_parts.push(format!("{}={}", encode_uri_component(ek), encode_uri_component(ev)));
        }
    }
    let cookie_header = cookie_parts.join("; ");

    data["e_r"] = json!(false);
    data["header"] = header_obj;
    let encrypted_params = eapi(path, &data);
    let form = [("params", encrypted_params.as_str())];

    let domains = [
        "https://interfacepc.music.163.com",
        "https://interface.music.163.com",
    ];
    let mut last_net_err = String::new();
    let mut resp_opt = None;
    for domain in domains {
        let url = format!("{domain}/eapi{suffix}");
        match super::super::CLIENT
            .post(&url)
            .header(reqwest::header::USER_AGENT, PC_DESKTOP_UA)
            .header(reqwest::header::COOKIE, &cookie_header)
            .form(&form)
            .send()
            .await
        {
            Ok(r) => match r.error_for_status() {
                Ok(ok_r) => {
                    resp_opt = Some(ok_r);
                    break;
                }
                Err(e) => last_net_err = format!("网易云 HTTP 请求失败: {e}"),
            },
            Err(e) => last_net_err = format!("网易云网络请求失败: {e}"),
        }
    }

    let response = resp_opt.ok_or_else(|| {
        if last_net_err.is_empty() {
            "网易云网络请求失败".to_string()
        } else {
            last_net_err
        }
    })?;

    let set_cookie = response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .collect::<Vec<_>>()
        .join("; ");
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("读取网易云响应失败: {e}"))?;
    let value = decode(&bytes)?;
    let code = value["code"].as_i64().unwrap_or(200);
    if code != 200 && ![800, 801, 802, 803].contains(&code) {
        let message = value["message"]
            .as_str()
            .or(value["msg"].as_str())
            .unwrap_or("平台拒绝请求");
        return Err(format!("网易云请求失败 ({code}): {message}"));
    }
    Ok((value, set_cookie))
}

pub(super) fn generate_pc_device_id() -> String {
    use rand::Rng;
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut rng = rand::rng();
    (0..52)
        .map(|_| HEX[rng.random_range(0..HEX.len())] as char)
        .collect()
}

pub(super) fn encode_pc_anonymous_username(device_id: &str) -> String {
    const SALT: &[u8] = b"3go8&$8*3*3h0k(2)2";
    let xored: Vec<u8> = device_id
        .as_bytes()
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ SALT[i % SALT.len()])
        .collect();
    // 网易云服务端强校验 URL-Safe Base64 且必须保留尾部 `==` 填充
    let digest_url_safe = STANDARD
        .encode(Md5::digest(&xored))
        .replace('+', "-")
        .replace('/', "_");
    STANDARD.encode(format!("{device_id} {digest_url_safe}").as_bytes())
}

/// 为指定 52 位十六进制 `device_id` 通过桌面端 `eapi` 注册绑定同一设备指纹的游客会话（返回含 `MUSIC_A`、`NMTID`、`__csrf` 的 Set-Cookie 串）。
pub(super) async fn register_pc_anonymous_device(device_id: &str, buildver: &str) -> Result<String, String> {
    let header = json!({
        "osver": "Microsoft-Windows-10-Professional-build-19045-64bit",
        "deviceId": device_id,
        "os": "pc",
        "appver": "3.1.17.204416",
        "versioncode": "140",
        "mobilename": "",
        "buildver": buildver,
        "resolution": "1920x1080",
        "__csrf": "",
        "channel": "netease",
        "requestId": format!("{}_{:04}", now_millis(), rand::random::<u16>() % 1000),
    });
    let username = encode_pc_anonymous_username(device_id);
    let (_, set_cookie) = pc_eapi_request(
        "/api/register/anonimous",
        json!({ "username": username }),
        header,
        &[("WEVNSM", "1.0.0"), ("__remember_me", "true")],
    )
    .await?;
    if cookie_value(&set_cookie, "MUSIC_A").is_empty() {
        return Err("网易云未返回桌面游客会话".into());
    }
    Ok(set_cookie)
}

/// The reference client supplies MUSIC_A for guest audio requests. Keep this
/// anonymous session in memory, separately from the user's persisted MUSIC_U.
pub(super) async fn anonymous_cookie() -> Result<String, String> {
    static COOKIE: once_cell::sync::Lazy<tokio::sync::Mutex<Option<(String, std::time::Instant)>>> =
        once_cell::sync::Lazy::new(|| tokio::sync::Mutex::new(None));
    let mut cached = COOKIE.lock().await;
    if let Some((cookie, created)) = cached.as_ref() {
        if created.elapsed() < std::time::Duration::from_secs(3600) {
            return Ok(cookie.clone());
        }
    }
    let dev_id = generate_pc_device_id();
    let buildver = (now_millis() / 1000).to_string();
    if let Ok(pc_cookie) = register_pc_anonymous_device(&dev_id, &buildver).await {
        let full = format!("deviceId={dev_id}; {pc_cookie}");
        *cached = Some((full.clone(), std::time::Instant::now()));
        return Ok(full);
    }

    let device = b"NMUSIC";
    let salt = b"3go8&$833h0k(2)2";
    let xor: Vec<_> = device
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ salt[i % salt.len()])
        .collect();
    let digest = STANDARD.encode(Md5::digest(xor));
    let username = STANDARD.encode(format!("NMUSIC {digest}"));
    let (_, cookie) = request(
        "/api/register/anonimous",
        json!({
            "username": username
        }),
        "os=iOS",
        false,
    )
    .await?;
    if cookie_value(&cookie, "MUSIC_A").is_empty() {
        return Err("网易云未返回游客会话，请登录后重试".into());
    }
    *cached = Some((cookie.clone(), std::time::Instant::now()));
    Ok(cookie)
}
