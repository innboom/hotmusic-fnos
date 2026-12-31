//! Credentials stay in a runtime-owned file, never in settings/task records or API responses.
use super::client::{
    anonymous_cookie, api, cookie_value, generate_pc_device_id, now_millis, pc_eapi_request,
    register_pc_anonymous_device, request,
};
use crate::platforms::qqmusic::login::{FileLoginStore, LoginCredentialStore};
use base64::{engine::general_purpose::STANDARD, Engine};
use once_cell::sync::Lazy;
use rand::Rng;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub struct Store {
    path: PathBuf,
    file: FileLoginStore,
}
impl Store {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            file: FileLoginStore::new(&path),
            path,
        }
    }
    fn load(&self) -> Result<Value, String> {
        self.file.load().map_err(|e| e.replace("QQ", "网易云"))
    }
    fn save(&self, value: &Value) -> Result<(), String> {
        self.file.save(value).map_err(|e| e.replace("QQ", "网易云"))
    }
    pub fn cookie(&self) -> Result<String, String> {
        let value = self.load()?;
        let cookie = value["cookie"].as_str().unwrap_or("");
        if !cookie.is_empty() {
            validate_cookie(cookie)?;
        }
        Ok(cookie.to_string())
    }
}

#[derive(Deserialize)]
pub struct ManualCredentials {
    pub cookie: String,
}
#[derive(Clone)]
struct Session {
    path: PathBuf,
    generation: u64,
    key: String,
    device_id: String,
    buildver: String,
    wnmcid: String,
    ntes_nuid: String,
    music_a: String,
    nmtid: String,
    csrf: String,
    cookie: String,
    created: Instant,
}
#[derive(Default)]
struct LoginState {
    generations: HashMap<PathBuf, u64>,
    sessions: HashMap<String, Session>,
}
static STATE: Lazy<Mutex<LoginState>> = Lazy::new(|| Mutex::new(LoginState::default()));

fn generation(state: &mut LoginState, path: &PathBuf) -> u64 {
    state
        .sessions
        .retain(|_, s| s.path != *path && s.created.elapsed() < Duration::from_secs(180));
    let value = state.generations.entry(path.clone()).or_default();
    *value += 1;
    *value
}
fn validate_cookie(cookie: &str) -> Result<(), String> {
    if cookie.len() > 16384
        || cookie_value(cookie, "MUSIC_U").trim().is_empty()
        || cookie.bytes().any(|b| !(32..127).contains(&b))
    {
        return Err("请输入包含 MUSIC_U 的有效网易云 Cookie".into());
    }
    Ok(())
}
fn imported_cookie(input: &str) -> Result<String, String> {
    let input = input.trim();
    let raw = match input.split_once(':') {
        Some((name, value)) if name.eq_ignore_ascii_case("cookie") => value.trim_start_matches(' '),
        _ => input,
    };
    let trimmed = raw.trim();
    // 兼容用户直接粘贴浏览器 F12 中复制的纯 MUSIC_U 值（不含 `MUSIC_U=` 前缀与分号）
    let normalized = if !trimmed.contains('=')
        && !trimmed.contains(';')
        && trimmed.len() >= 32
        && trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        format!("MUSIC_U={trimmed}")
    } else {
        trimmed.to_string()
    };
    validate_cookie(&normalized)?;
    Ok(normalized)
}

fn is_cookie_attribute_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "path"
            | "domain"
            | "expires"
            | "max-age"
            | "httponly"
            | "secure"
            | "samesite"
            | "comment"
            | "version"
            | "priority"
    )
}

fn merge_cookie(left: &str, right: &str) -> String {
    let mut map = BTreeMap::new();
    for pair in left.split(';').chain(right.split(';')) {
        if let Some((key, value)) = pair.trim().split_once('=') {
            let k = key.trim();
            let v = value.trim();
            if !k.is_empty() && !is_cookie_attribute_name(k) {
                map.insert(k.to_string(), v.to_string());
            }
        }
    }
    map.into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn strip_guest_cookies_when_authenticated(cookie: &str) -> String {
    if cookie_value(cookie, "MUSIC_U").trim().is_empty() {
        return cookie.to_string();
    }
    cookie
        .split(';')
        .filter_map(|pair| {
            let (k, v) = pair.trim().split_once('=')?;
            let kt = k.trim();
            if kt.is_empty()
                || is_cookie_attribute_name(kt)
                || matches!(kt, "MUSIC_A" | "MUSIC_A_T")
            {
                None
            } else {
                Some(format!("{kt}={}", v.trim()))
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn generate_lowercase_hex(len: usize) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| HEX[rng.random_range(0..HEX.len())] as char)
        .collect()
}

fn generate_wnmcid() -> String {
    const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
    let mut rng = rand::rng();
    let prefix: String = (0..6)
        .map(|_| ALPHA[rng.random_range(0..ALPHA.len())] as char)
        .collect();
    format!("{prefix}.{}.01.0", now_millis())
}

fn build_pc_eapi_header_from_cookie(cookie: &str, fallback_device_id: &str) -> Value {
    let dev = {
        let d = cookie_value(cookie, "deviceId");
        if d.is_empty() {
            fallback_device_id.to_string()
        } else {
            d.to_string()
        }
    };
    let buildver = (now_millis() / 1000).to_string();
    let mut header = json!({
        "osver": "Microsoft-Windows-10-Professional-build-19045-64bit",
        "deviceId": dev,
        "os": "pc",
        "appver": "3.1.17.204416",
        "versioncode": "140",
        "mobilename": "",
        "buildver": buildver,
        "resolution": "1920x1080",
        "__csrf": cookie_value(cookie, "__csrf"),
        "channel": "netease",
        "requestId": format!("{}_{:04}", now_millis(), rand::random::<u16>() % 1000),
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
    let nmtid = cookie_value(cookie, "NMTID");
    if !nmtid.is_empty() {
        header["NMTID"] = json!(nmtid);
    }
    header
}
fn account_status(data: &Value) -> Result<Option<Value>, String> {
    let profile = &data["profile"];
    let account = &data["account"];
    let anonymous = account["anonimousUser"].as_bool();
    if anonymous == Some(true) || (data.get("profile") == Some(&Value::Null) && account.is_null()) {
        return Ok(None);
    }
    let uid = profile["userId"]
        .as_u64()
        .or_else(|| {
            if anonymous == Some(false) {
                account["id"].as_u64()
            } else {
                None
            }
        })
        .filter(|v| *v > 0)
        .ok_or("网易云账号接口未返回有效的用户 ID")?;
    Ok(Some(json!({
        "logged_in": true,
        "userid": uid.to_string(),
        "nickname": profile["nickname"].as_str().unwrap_or("")
    })))
}

async fn account(cookie: &str) -> Result<Value, String> {
    let dev = generate_pc_device_id();
    let pc_hdr = build_pc_eapi_header_from_cookie(cookie, &dev);
    if let Ok((data, _)) = pc_eapi_request(
        "/api/w/nuser/account/get",
        json!({}),
        pc_hdr,
        &[("WEVNSM", "1.0.0"), ("__remember_me", "true")],
    )
    .await
    {
        if let Some(status) = account_status(&data)? {
            return Ok(status);
        }
    }
    let data = api("/api/nuser/account/get", json!({}), cookie).await?;
    if let Some(status) = account_status(&data)? {
        return Ok(status);
    }
    let data = api("/api/w/nuser/account/get", json!({}), cookie).await?;
    account_status(&data)?.ok_or_else(|| "网易云登录已失效，请重新登录".into())
}

async fn refresh_cookie(cookie: String) -> Result<(String, Value), String> {
    validate_cookie(&cookie)?;
    let dev = generate_pc_device_id();
    let pc_hdr = build_pc_eapi_header_from_cookie(&cookie, &dev);
    if let Ok((body, set)) = pc_eapi_request(
        "/api/login/token/refresh",
        json!({}),
        pc_hdr,
        &[("WEVNSM", "1.0.0"), ("__remember_me", "true")],
    )
    .await
    {
        let body_cookie = body["cookie"].as_str().unwrap_or("");
        let merged_set = merge_cookie(&set, body_cookie);
        if !merged_set.is_empty() {
            let renewed = strip_guest_cookies_when_authenticated(&merge_cookie(&cookie, &merged_set));
            if validate_cookie(&renewed).is_ok() {
                if let Ok(status) = account(&renewed).await {
                    return Ok((renewed, status));
                }
            }
        }
    }
    if let Ok((_, set)) = request("/api/login/token/refresh", json!({}), &cookie, false).await {
        if !set.is_empty() {
            let renewed = strip_guest_cookies_when_authenticated(&merge_cookie(&cookie, &set));
            if validate_cookie(&renewed).is_ok() {
                if let Ok(status) = account(&renewed).await {
                    return Ok((renewed, status));
                }
            }
        }
    }
    let status = account(&cookie).await?;
    Ok((cookie, status))
}

async fn qr_eapi_request(
    path: &str,
    mut data: Value,
    session: &Session,
) -> Result<(Value, String), String> {
    data["type"] = json!(3);
    let mut header = json!({
        "osver": "Microsoft-Windows-10-Professional-build-19045-64bit",
        "deviceId": session.device_id,
        "os": "pc",
        "appver": "3.1.17.204416",
        "versioncode": "140",
        "mobilename": "",
        "buildver": session.buildver,
        "resolution": "1920x1080",
        "__csrf": session.csrf,
        "channel": "netease",
        "requestId": format!("{}_{:04}", now_millis(), rand::random::<u16>() % 1000),
    });
    if !session.music_a.is_empty() {
        header["MUSIC_A"] = json!(session.music_a);
    }
    if !session.nmtid.is_empty() {
        header["NMTID"] = json!(session.nmtid);
    }
    let nnid = format!("{},{}", session.ntes_nuid, now_millis());
    let extra = [
        ("WEVNSM", "1.0.0"),
        ("__remember_me", "true"),
        ("ntes_kaola_ad", "1"),
        ("WNMCID", session.wnmcid.as_str()),
        ("_ntes_nuid", session.ntes_nuid.as_str()),
        ("_ntes_nnid", nnid.as_str()),
    ];
    pc_eapi_request(path, data, header, &extra)
        .await
        .map_err(|error| {
            if error.starts_with("网易云请求失败 (8821)") || error.starts_with("网易云请求失败 (-462)") {
                "当前网络或账号触发网易云安全验证限制，请切换手机流量重新扫码，或切到「手动填入凭据」粘贴 MUSIC_U Cookie。".into()
            } else {
                error
            }
        })
}
fn qr_image(url: &str) -> Result<String, String> {
    let code = qrcode::QrCode::new(url.as_bytes()).map_err(|e| e.to_string())?;
    let width = code.width();
    let mut svg = format!("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {} {}\" shape-rendering=\"crispEdges\"><rect width=\"100%\" height=\"100%\" fill=\"white\"/><g fill=\"black\">",width+8,width+8);
    for (index, color) in code.to_colors().iter().enumerate() {
        if *color == qrcode::Color::Dark {
            svg.push_str(&format!(
                "<rect x=\"{}\" y=\"{}\" width=\"1\" height=\"1\"/>",
                index % width + 4,
                index / width + 4
            ));
        }
    }
    svg.push_str("</g></svg>");
    Ok(format!(
        "data:image/svg+xml;base64,{}",
        STANDARD.encode(svg)
    ))
}

pub async fn execute(
    store: &Store,
    action: &str,
    session_id: &str,
    credentials: Option<ManualCredentials>,
) -> Result<Value, String> {
    match action {
        "status" => {
            let cookie = store.cookie()?;
            if cookie.is_empty() {
                return Ok(json!({
                    "logged_in": false,
                    "userid": "",
                    "nickname": ""
                }));
            }
            account(&cookie).await
        }
        "logout" => {
            let mut state = STATE.lock().await;
            generation(&mut state, &store.path);
            store.save(&json!({}))?;
            Ok(json!({
                "logged_in": false,
                "userid": ""
            }))
        }
        "manual" | "refresh" => {
            let current = {
                let mut state = STATE.lock().await;
                generation(&mut state, &store.path)
            };
            let (cookie, status) = if action == "manual" {
                let credentials = credentials.ok_or("请填写网易云 Cookie")?;
                let cookie = imported_cookie(&credentials.cookie)?;
                let status = account(&cookie).await?;
                (cookie, status)
            } else {
                refresh_cookie(store.cookie()?).await?
            };
            let state = STATE.lock().await;
            if state.generations.get(&store.path) != Some(&current) {
                return Err("网易云登录操作已被新的操作替代".into());
            }
            store.save(&json!({
                "cookie": cookie,
                "userid": status["userid"],
                "nickname": status["nickname"]
            }))?;
            Ok(status)
        }
        "qr" => {
            let current = {
                let mut state = STATE.lock().await;
                generation(&mut state, &store.path)
            };
            let device_id = generate_pc_device_id();
            let buildver = (now_millis() / 1000).to_string();
            // 为本次扫码会话专门注册一对一绑定的桌面端 deviceId + MUSIC_A + NMTID + __csrf，避免共用固定设备指纹触发 8821 风控
            let anon = match register_pc_anonymous_device(&device_id, &buildver).await {
                Ok(c) => c,
                Err(_) => anonymous_cookie().await.unwrap_or_default(),
            };
            let music_a = cookie_value(&anon, "MUSIC_A").to_string();
            let anon_nmtid = cookie_value(&anon, "NMTID").to_string();
            let anon_csrf = cookie_value(&anon, "__csrf").to_string();

            let mut draft_session = Session {
                path: store.path.clone(),
                generation: current,
                key: String::new(),
                device_id,
                buildver,
                wnmcid: generate_wnmcid(),
                ntes_nuid: generate_lowercase_hex(32),
                music_a,
                nmtid: anon_nmtid.clone(),
                csrf: anon_csrf,
                cookie: String::new(),
                created: Instant::now(),
            };

            let (data, set_cookie) =
                qr_eapi_request("/api/login/qrcode/unikey", json!({}), &draft_session).await?;
            let key = data["unikey"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("网易云未返回二维码 key")?;

            let issued_nmtid = cookie_value(&set_cookie, "NMTID");
            draft_session.nmtid = if !issued_nmtid.is_empty() {
                issued_nmtid.to_string()
            } else {
                anon_nmtid
            };
            let issued_csrf = cookie_value(&set_cookie, "__csrf");
            if !issued_csrf.is_empty() {
                draft_session.csrf = issued_csrf.to_string();
            }
            draft_session.key = key.to_string();
            draft_session.cookie = merge_cookie(
                &format!(
                    "os=pc; appver=3.1.17.204416; deviceId={}",
                    draft_session.device_id
                ),
                &set_cookie,
            );

            let url = format!("https://music.163.com/login?codekey={key}");
            let image = qr_image(&url)?;
            let session_id = super::super::get_guid();
            let mut state = STATE.lock().await;
            if state.generations.get(&store.path) != Some(&current) {
                return Err("网易云二维码已被新的操作替代".into());
            }
            state.sessions.insert(session_id.clone(), draft_session);
            Ok(json!({
                "qrcode_id": session_id,
                "qr_image": image
            }))
        }
        "check" => {
            let session = {
                let state = STATE.lock().await;
                state
                    .sessions
                    .get(session_id)
                    .filter(|s| {
                        s.path == store.path && s.created.elapsed() < Duration::from_secs(180)
                    })
                    .cloned()
            };
            let Some(session) = session else {
                return Ok(json!({
                    "status": "expired"
                }));
            };
            let (data, set) = qr_eapi_request(
                "/api/login/qrcode/client/login",
                json!({ "key": session.key }),
                &session,
            )
            .await?;
            let code = data["code"].as_u64().unwrap_or(0);
            let body_cookie = data["cookie"].as_str().unwrap_or("");
            let incoming_cookies = merge_cookie(&set, body_cookie);
            let merged = merge_cookie(&session.cookie, &incoming_cookies);
            let cookie = strip_guest_cookies_when_authenticated(&merged);
            let status = if code == 803 {
                validate_cookie(&cookie)?;
                Some(account(&cookie).await?)
            } else {
                None
            };
            let mut state = STATE.lock().await;
            if state.generations.get(&store.path) != Some(&session.generation) {
                return Ok(json!({ "status": "expired" }));
            }
            let Some(active) = state.sessions.get_mut(session_id) else {
                return Ok(json!({
                    "status": "expired"
                }));
            };
            match code {
                803 => {
                    let mut status = status.unwrap();
                    store.save(&json!({
                        "cookie": cookie,
                        "userid": status["userid"],
                        "nickname": status["nickname"]
                    }))?;
                    generation(&mut state, &store.path);
                    status["status"] = json!("confirmed");
                    Ok(status)
                }
                800 => {
                    state.sessions.remove(session_id);
                    Ok(json!({
                        "status": "expired"
                    }))
                }
                801 | 802 => {
                    if !incoming_cookies.is_empty() {
                        active.cookie = merge_cookie(&active.cookie, &incoming_cookies);
                        let new_nmtid = cookie_value(&incoming_cookies, "NMTID");
                        if !new_nmtid.is_empty() {
                            active.nmtid = new_nmtid.to_string();
                        }
                        let new_csrf = cookie_value(&incoming_cookies, "__csrf");
                        if !new_csrf.is_empty() {
                            active.csrf = new_csrf.to_string();
                        }
                    }
                    Ok(json!({ "status": if code == 802 { "scanned" } else { "waiting" } }))
                }
                _ => Err("网易云返回未知扫码状态".into()),
            }
        }
        _ => Err("未知网易云登录操作".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn logout_invalidates_sessions_and_persisted_credentials() {
        let path =
            std::env::temp_dir().join(format!("netease-test-{}.json", rand::random::<u64>()));
        let store = Store::new(&path);
        store
            .save(&json!({
                "cookie": "MUSIC_U=test"
            }))
            .unwrap();
        let mut state = STATE.lock().await;
        let current = generation(&mut state, &path);
        state.sessions.insert(
            "test-session".into(),
            Session {
                path: path.clone(),
                generation: current,
                key: "key".into(),
                device_id: generate_pc_device_id(),
                buildver: "1700000000".into(),
                wnmcid: "abcdef.1700000000000.01.0".into(),
                ntes_nuid: generate_lowercase_hex(32),
                music_a: String::new(),
                nmtid: String::new(),
                csrf: String::new(),
                cookie: String::new(),
                created: Instant::now(),
            },
        );
        drop(state);
        let result = execute(&store, "logout", "", None).await.unwrap();
        assert_eq!(result["logged_in"], false);
        assert_eq!(store.cookie().unwrap(), "");
        assert_eq!(
            execute(&store, "check", "test-session", None)
                .await
                .unwrap()["status"],
            "expired"
        );
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn cookies_preserve_equals_and_reject_header_injection() {
        assert_eq!(
            merge_cookie("MUSIC_U=old; __csrf=x", "MUSIC_U=new=="),
            "MUSIC_U=new==; __csrf=x"
        );
        assert!(validate_cookie("MUSIC_U=abc\r\nHeader: x").is_err());
        assert!(validate_cookie("__csrf=x").is_err());
        assert_eq!(
            imported_cookie("cookie: MUSIC_U=new==; __csrf=x").unwrap(),
            "MUSIC_U=new==; __csrf=x"
        );
        assert_eq!(
            imported_cookie("0123456789abcdef0123456789abcdef01234567").unwrap(),
            "MUSIC_U=0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(
            strip_guest_cookies_when_authenticated(
                "MUSIC_A=guest; MUSIC_U=vip123; Path=/; Max-Age=3600; __csrf=tok"
            ),
            "MUSIC_U=vip123; __csrf=tok"
        );
        assert!(imported_cookie("Cookie:\r\nMUSIC_U=abc").is_err());
    }

    #[test]
    fn account_verification_distinguishes_signed_in_users_from_guests() {
        for data in [
            json!({ "profile": { "userId": 123, "nickname": "测试用户" } }),
            json!({ "profile": null, "account": { "id": 123, "anonimousUser": false } }),
        ] {
            let status = account_status(&data).unwrap().unwrap();
            assert_eq!(status["userid"], "123");
            assert_eq!(status["logged_in"], true);
        }
        for data in [
            json!({ "profile": null, "account": null }),
            json!({ "profile": null, "account": { "id": 123, "anonimousUser": true } }),
        ] {
            assert!(account_status(&data).unwrap().is_none());
        }
        assert!(account_status(&json!({"code": 200})).is_err());
    }
}
