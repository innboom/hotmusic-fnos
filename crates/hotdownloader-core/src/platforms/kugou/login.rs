//! 酷狗登录与设备信息。凭据只保存在运行时的独立文件，不返回浏览器或任务记录。
use super::client::{calculate_mid, md5, number, register_dfid, request_with, text};
use crate::platforms::{
    qqmusic::login::{FileLoginStore, LoginCredentialStore},
    CLIENT,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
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
        self.file.load().map_err(|e| e.replace("QQ", "酷狗"))
    }
    fn save(&self, value: &Value) -> Result<(), String> {
        self.file.save(value).map_err(|e| e.replace("QQ", "酷狗"))
    }
    /// 每次取链接读取最新登录态，退出后不再使用旧令牌。
    pub fn request_params(&self) -> Result<Value, String> {
        let state = self.load()?;
        let mut params = state.get("device").cloned().unwrap_or(json!({}));
        if let Some(auth) = state["auth"].as_object() {
            params
                .as_object_mut()
                .ok_or("酷狗设备信息损坏")?
                .extend(auth.clone());
        }
        Ok(params)
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualCredentials {
    pub userid: String,
    pub token: String,
    #[serde(default)]
    pub mid: String,
    #[serde(default)]
    pub dfid: String,
}

struct Session {
    key: String,
    path: PathBuf,
    generation: u64,
    device: Value,
    created: Instant,
}
// 同时保护会话、设备初始化和凭据变更；网络请求期间释放锁。
static SESSIONS: Lazy<Mutex<HashMap<String, Session>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// 通过账号歌单接口验证当前令牌，只请求一条；不将保存文件的存在当作在线登录成功。
pub async fn check_account(store: &Store) -> Result<(), String> {
    let mut params = store.request_params()?;
    let body = json!({"userid":number(&params["userid"]),"token":params["token"],"total_ver":979,"type":2,"page":1,"pagesize":1});
    params["plat"] = json!(1);
    let result = super::client::request(
        "/v7/get_all_list",
        "cloudlist.service.kugou.com",
        params,
        Some(body),
    )
    .await?;
    if !result["data"]["info"].is_array() {
        return Err("酷狗账号校验响应缺少列表".into());
    }
    Ok(())
}

fn random_dev_id() -> String {
    const CHARSET: &[u8] = b"1234567890ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    use rand::Rng;
    let mut rng = rand::rng();
    (0..10)
        .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
        .collect()
}

fn device(state: &mut Value) -> Result<Value, String> {
    if state.get("device").is_none() {
        let guid = md5(&crate::platforms::get_guid());
        let mid = calculate_mid(&guid);
        state["device"] = json!({
            "guid": guid,
            "mid": mid,
            "dfid": "-",
            "dev": random_dev_id(),
        });
    }
    let obj = state["device"].as_object_mut().ok_or("酷狗设备信息损坏")?;
    if obj.get("guid").and_then(Value::as_str).unwrap_or("").is_empty() {
        obj.insert("guid".into(), json!(md5(&crate::platforms::get_guid())));
    }
    if obj.get("dev").and_then(Value::as_str).unwrap_or("").is_empty() {
        obj.insert("dev".into(), json!(random_dev_id()));
    }
    if obj.get("mid").and_then(Value::as_str).unwrap_or("").is_empty() {
        let g = obj["guid"].as_str().unwrap_or("0");
        obj.insert("mid".into(), json!(calculate_mid(g)));
    }
    Ok(state["device"].clone())
}

/// 确保设备具备真实注册的 `dfid`（首次或 `force_refresh=true` 时向酷狗风控服务换取并持久化）。
async fn ensure_registered_device(store: &Store, force_refresh: bool) -> Result<(Value, u64), String> {
    let (mut dev, generation, need_register) = {
        let _lock = SESSIONS.lock().await;
        let mut state = store.load()?;
        let dev = device(&mut state)?;
        store.save(&state)?;
        let cur_dfid = dev["dfid"].as_str().unwrap_or("-");
        let need = force_refresh || cur_dfid.is_empty() || cur_dfid == "-";
        (dev, number(&state["generation"]), need)
    };

    if need_register {
        let mid = dev["mid"].as_str().unwrap_or("").to_string();
        let guid = dev["guid"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| md5(&mid));
        if let Some(new_dfid) = register_dfid(&mid, &guid).await {
            let _lock = SESSIONS.lock().await;
            let mut state = store.load()?;
            let _ = device(&mut state)?;
            state["device"]["dfid"] = json!(new_dfid);
            store.save(&state)?;
            dev = state["device"].clone();
            return Ok((dev, number(&state["generation"])));
        }
    }
    Ok((dev, generation))
}

/// 解析手动填入的酷狗凭据：既支持分别填写数字 `userid` 与 `token`，也支持直接粘贴完整浏览器 Cookie
/// （自动提取 `userid`/`KugouID`、`token`/`t` 以及可选的 `dfid`/`kg_dfid`、`mid`/`kg_mid`）。
pub fn parse_manual_input(input: &ManualCredentials) -> Result<ManualCredentials, String> {
    let mut pairs: HashMap<String, String> = HashMap::new();
    for raw in [&input.userid, &input.token] {
        if raw.contains(';') || raw.contains('=') {
            let trimmed = raw
                .trim()
                .strip_prefix("Cookie:")
                .or_else(|| raw.trim().strip_prefix("cookie:"))
                .unwrap_or(raw.trim());
            for part in trimmed.split([';', '&']) {
                if let Some((k, v)) = part.trim().split_once('=') {
                    let k = k.trim();
                    let v = v.trim().trim_matches('"');
                    if !k.is_empty() && !v.is_empty() {
                        pairs.insert(k.to_string(), v.to_string());
                    }
                }
            }
        }
    }

    let userid = if !input.userid.trim().is_empty()
        && !input.userid.contains(';')
        && !input.userid.contains('=')
    {
        input.userid.trim().to_string()
    } else {
        ["userid", "KugouID", "kugouid", "uid"]
            .iter()
            .find_map(|k| pairs.get(*k).cloned())
            .unwrap_or_else(|| input.userid.trim().to_string())
    };

    let token = if !input.token.trim().is_empty()
        && !input.token.contains(';')
        && !input.token.contains('=')
    {
        input.token.trim().to_string()
    } else {
        ["token", "t", "KugouToken"]
            .iter()
            .find_map(|k| pairs.get(*k).cloned())
            .unwrap_or_else(|| input.token.trim().to_string())
    };

    let mid = if !input.mid.trim().is_empty() {
        input.mid.trim().to_string()
    } else {
        ["mid", "kg_mid", "KUGOU_API_MID"]
            .iter()
            .find_map(|k| pairs.get(*k).cloned())
            .unwrap_or_default()
    };

    let dfid = if !input.dfid.trim().is_empty() {
        input.dfid.trim().to_string()
    } else {
        ["dfid", "kg_dfid"]
            .iter()
            .find_map(|k| pairs.get(*k).cloned())
            .unwrap_or_default()
    };

    if userid.parse::<u64>().ok().filter(|v| *v > 0).is_none()
        || token.is_empty()
        || token.len() > 4096
        || token.chars().any(char::is_control)
        || token.contains(';')
    {
        return Err("请填写有效的酷狗 UserID 和 Token（或粘贴包含 userid 与 token 的完整 Cookie）".into());
    }
    for value in [&mid, &dfid] {
        if value.len() > 128
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("设备信息只能包含字母、数字、下划线或短横线".into());
        }
    }

    Ok(ManualCredentials {
        userid,
        token,
        mid,
        dfid,
    })
}

/// 在线校验候选酷狗凭据（不污染已保存的凭据文件），无效令牌立即给出明确提示。
pub async fn verify_manual_credentials(
    store: &Store,
    raw_input: &ManualCredentials,
) -> Result<ManualCredentials, String> {
    let parsed = parse_manual_input(raw_input)?;
    let (mut params, _) = ensure_registered_device(store, false).await?;
    if !parsed.mid.is_empty() {
        params["mid"] = json!(parsed.mid);
    }
    if !parsed.dfid.is_empty() {
        params["dfid"] = json!(parsed.dfid);
    }
    params["userid"] = json!(parsed.userid);
    params["token"] = json!(parsed.token);
    params["plat"] = json!(1);
    let body = json!({
        "userid": number(&params["userid"]),
        "token": parsed.token,
        "total_ver": 979,
        "type": 2,
        "page": 1,
        "pagesize": 1
    });
    match super::client::request(
        "/v7/get_all_list",
        "cloudlist.service.kugou.com",
        params,
        Some(body),
    )
    .await
    {
        Ok(result) if result["data"]["info"].is_array() => Ok(parsed),
        Ok(_) => Err("酷狗账号校验响应异常，请确认 UserID 与 Token 是否正确".into()),
        Err(e) => {
            if crate::platforms::login_status::is_auth_error(
                crate::platforms::Platform::Kugou,
                &e,
            ) {
                Err("酷狗凭据无效或已过期，请确认填写了最新登录态的 UserID 与 Token".into())
            } else if e.contains("(20028)") {
                Err("当前网络触发酷狗安全验证限制 (20028)，请稍后重试".into())
            } else {
                Err(e)
            }
        }
    }
}

fn public_status(state: &Value) -> Value {
    let userid = text(&state["auth"]["userid"]);
    json!({"logged_in":!userid.is_empty() && state["auth"]["token"].as_str().is_some_and(|s|!s.is_empty()),"userid":userid})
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
    id: &str,
    input: Option<ManualCredentials>,
) -> Result<Value, String> {
    match action {
        "status" => Ok(public_status(&store.load()?)),
        "manual" => {
            let input = input.ok_or("缺少酷狗凭据")?;
            let parsed = parse_manual_input(&input)?;
            let mut sessions = SESSIONS.lock().await;
            let mut state = store.load()?;
            device(&mut state)?;
            if !parsed.mid.is_empty() {
                state["device"]["mid"] = json!(parsed.mid);
            }
            if !parsed.dfid.is_empty() {
                state["device"]["dfid"] = json!(parsed.dfid);
            }
            state["auth"] = json!({"userid":parsed.userid,"token":parsed.token});
            state["generation"] = json!(number(&state["generation"]) + 1);
            store.save(&state)?;
            sessions.retain(|_, s| s.path != store.path);
            Ok(public_status(&state))
        }
        "logout" => {
            let mut sessions = SESSIONS.lock().await;
            let mut state = store.load()?;
            state.as_object_mut().ok_or("酷狗凭据损坏")?.remove("auth");
            state["generation"] = json!(number(&state["generation"]) + 1);
            store.save(&state)?;
            sessions.retain(|_, s| s.path != store.path);
            Ok(public_status(&state))
        }
        "qr" => {
            let (mut dev_params, mut generation) = ensure_registered_device(store, false).await?;
            let qr_extra = json!({
                "appid": 1001,
                "type": 1,
                "plat": 4,
                "qrcode_txt": "https://h5.kugou.com/apps/loginQRCode/html/index.html?appid=1005&",
                "srcappid": 2919
            });
            let mut req_params = dev_params.clone();
            req_params
                .as_object_mut()
                .unwrap()
                .extend(qr_extra.as_object().unwrap().clone());

            let result = match request_with(
                &CLIENT,
                "https://login-user.kugou.com",
                "/v2/qrcode",
                "",
                req_params,
                None,
            )
            .await
            {
                Ok(v) => v,
                Err(e) if e.contains("(20028)") => {
                    // 若旧 dfid 触发 20028 风控，自动重新注册 dfid 并重试一次
                    let (refreshed_dev, refreshed_gen) =
                        ensure_registered_device(store, true).await?;
                    dev_params = refreshed_dev;
                    generation = refreshed_gen;
                    let mut retry_params = dev_params.clone();
                    retry_params
                        .as_object_mut()
                        .unwrap()
                        .extend(qr_extra.as_object().unwrap().clone());
                    request_with(
                        &CLIENT,
                        "https://login-user.kugou.com",
                        "/v2/qrcode",
                        "",
                        retry_params,
                        None,
                    )
                    .await
                    .map_err(|err| {
                        if err.contains("(20028)") {
                            "当前网络触发酷狗安全验证限制 (20028)，请稍后重试或切到「手动填入凭据」登录".into()
                        } else {
                            err
                        }
                    })?
                }
                Err(e) => return Err(e),
            };
            let key = text(&result["data"]["qrcode"]);
            if key.is_empty() {
                return Err("酷狗未返回二维码标识".into());
            }
            let session_id = crate::platforms::get_guid();
            let mut url =
                reqwest::Url::parse("https://h5.kugou.com/apps/loginQRCode/html/index.html")
                    .unwrap();
            url.query_pairs_mut().append_pair("qrcode", &key);
            let image = qr_image(url.as_str())?;
            let mut sessions = SESSIONS.lock().await;
            sessions.retain(|_, s| {
                s.created.elapsed() < Duration::from_secs(300) && s.path != store.path
            });
            sessions.insert(
                session_id.clone(),
                Session {
                    key,
                    path: store.path.clone(),
                    generation,
                    device: dev_params,
                    created: Instant::now(),
                },
            );
            Ok(json!({"qrcode_id":session_id,"qr_image":image}))
        }
        "check" => {
            let (key, generation, mut params) = {
                let sessions = SESSIONS.lock().await;
                let Some(session) = sessions.get(id).filter(|s| {
                    s.path == store.path && s.created.elapsed() < Duration::from_secs(300)
                }) else {
                    return Ok(json!({"status":"expired"}));
                };
                (
                    session.key.clone(),
                    session.generation,
                    session.device.clone(),
                )
            };
            params.as_object_mut().unwrap().extend(
                json!({"appid":1005,"srcappid":2919,"plat":4,"qrcode":key})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            let result = request_with(
                &CLIENT,
                "https://login-user.kugou.com",
                "/v2/get_userinfo_qrcode",
                "",
                params,
                None,
            )
            .await
            .map_err(|err| {
                if err.contains("(20028)") {
                    "当前网络触发酷狗安全验证限制 (20028)，请稍后刷新二维码或使用「手动填入凭据」登录".into()
                } else {
                    err
                }
            })?;
            let status = match number(&result["data"]["status"]) {
                1 => "waiting",
                2 => "scanned",
                4 => "confirmed",
                _ => "expired",
            };
            let mut sessions = SESSIONS.lock().await;
            if !sessions.contains_key(id) {
                return Ok(json!({"status":"expired"}));
            }
            if status == "confirmed" {
                let userid = text(&result["data"]["userid"]);
                let token = text(&result["data"]["token"]);
                if userid.parse::<u64>().unwrap_or(0) == 0 || token.is_empty() {
                    return Err("酷狗登录响应缺少凭据".into());
                }
                let mut state = store.load()?;
                if number(&state["generation"]) != generation {
                    sessions.remove(id);
                    return Ok(json!({"status":"expired"}));
                }
                state["auth"] = json!({"userid":userid,"token":token});
                state["generation"] = json!(generation + 1);
                store.save(&state)?;
                sessions.remove(id);
                return Ok(json!({"status":status,"userid":userid}));
            }
            if status == "expired" {
                sessions.remove(id);
            }
            Ok(json!({"status":status}))
        }
        _ => Err("未知酷狗登录操作".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn credentials_are_private_and_logout_preserves_device() {
        let path = std::env::temp_dir().join(format!(
            "hotdownloader-kugou-{}.json",
            crate::platforms::get_guid()
        ));
        let store = Store::new(&path);
        let result = execute(
            &store,
            "manual",
            "",
            Some(ManualCredentials {
                userid: "123".into(),
                token: "test-private-token".into(),
                mid: "same-device".into(),
                dfid: "test-dfid".into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(result["logged_in"], true);
        assert!(!result.to_string().contains("test-private-token"));
        let params = store.request_params().unwrap();
        assert_eq!(params["mid"], "same-device");
        assert_eq!(params["userid"], "123");
        assert_eq!(params["token"], "test-private-token");
        let result = execute(&store, "logout", "", None).await.unwrap();
        assert_eq!(result["logged_in"], false);
        let params = store.request_params().unwrap();
        assert_eq!(params["mid"], "same-device");
        assert!(params.get("token").is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    #[ignore = "手动验证真实酷狗二维码创建和待扫码状态"]
    async fn live_qr_login() {
        let path = std::env::temp_dir().join(format!(
            "hotdownloader-kugou-qr-{}.json",
            crate::platforms::get_guid()
        ));
        let store = Store::new(&path);
        let result = execute(&store, "qr", "", None).await;
        let check = match &result {
            Ok(value) => execute(&store, "check", value["qrcode_id"].as_str().unwrap(), None).await,
            Err(error) => Err(error.clone()),
        };
        let _ = execute(&store, "logout", "", None).await;
        let _ = std::fs::remove_file(path);
        assert!(result.unwrap()["qr_image"]
            .as_str()
            .unwrap()
            .starts_with("data:image/svg+xml;base64,"));
        assert_eq!(check.unwrap()["status"], "waiting");
    }
}
