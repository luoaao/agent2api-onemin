//! 1min.AI 账号：网页登录令牌（JWT）导入、身份读取、自动续期。
//! 网页令牌来自浏览器 IndexedDB（库 `ai`、key `persist:root` 的 authentication.token），
//! 请求头 `X-Auth-Token: Bearer <jwt>`；有效期 7 天，可用 `POST /auth/refresh` 续期。

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};
use base64::Engine;

use super::client::Client;

pub fn text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            value
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .unwrap_or("")
        .to_string()
}

fn token_from_payload(payload: &Value) -> String {
    let mut token = text(
        payload,
        &[
            "accessToken",
            "access_token",
            "token",
            "webToken",
            "web_token",
            "session",
            "cookie",
        ],
    );
    while token
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
    {
        token = token[7..].trim().to_string();
    }
    token
}

pub fn token(secret: &Value) -> Result<String> {
    let token = token_from_payload(secret);
    if token.is_empty() {
        return Err(Error::http(401, "1min.AI 账号缺少登录令牌，请重新导入"));
    }
    if token.len() > 8192
        || !token.is_ascii()
        || token
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(Error::http(
            400,
            "1min.AI 登录令牌格式无效，请只粘贴 eyJ 开头的网页令牌",
        ));
    }
    Ok(token)
}

pub fn team(secret: &Value) -> Result<String> {
    let team = text(secret, &["teamId", "team_id"]);
    if team.is_empty() {
        return Err(Error::http(401, "1min.AI 账号缺少团队 ID，请重新导入登录令牌"));
    }
    Ok(team)
}

pub fn api_key(secret: &Value) -> String {
    text(secret, &["apiKey", "api_key"])
}

pub fn user_id(secret: &Value) -> String {
    text(secret, &["userId", "user_id", "uid"])
}

fn token_tail(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    chars[chars.len().saturating_sub(6)..].iter().collect()
}

pub fn jwt_exp_ms(token: &str) -> Option<i64> {
    let payload = token.split('.').nth(1)?;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let data = engine
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    let value: Value = serde_json::from_slice(&data).ok()?;
    value["exp"].as_i64().map(|exp| exp * 1000)
}

pub fn expiring(params: &Value) -> Result<bool> {
    let secret = sdk::account()?["secret"].clone();
    let token = token(&secret)?;
    let lead = sdk::expiring_lead(params, 0);
    Ok(jwt_exp_ms(&token).is_some_and(|exp| exp.saturating_sub(sdk::now()) <= lead))
}

pub fn ensure() -> Result<String> {
    token(&sdk::account()?["secret"])
}

fn team_of(user: &Value) -> String {
    user["teams"]
        .as_array()
        .and_then(|list| list.first())
        .map(|entry| {
            entry["team"]["uuid"]
                .as_str()
                .or_else(|| entry["teamId"].as_str())
                .or_else(|| entry["team"]["teamId"].as_str())
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default()
}

fn call_refresh(token: &str) -> Result<(Value, String)> {
    let client = Client::new(token.to_string());
    let payload = client.post_json(
        "/auth/refresh",
        &json!({ "expiredToken": token }),
        "刷新登录令牌",
    )?;
    let user = payload
        .get("user")
        .cloned()
        .filter(|value| value.is_object())
        .ok_or_else(|| Error::http(502, "1min.AI 刷新响应缺少 user"))?;
    let fresh = user["token"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| token.to_string());
    Ok((user, fresh))
}

fn create_api_key(team: &str, token: &str) -> Result<String> {
    let client = Client::new(token.to_string());
    let created = client.post_json(&format!("/api/teams/{team}/keys"), &json!({}), "创建 API Key")?;
    created["apiKey"]["key"]
        .as_str()
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .ok_or_else(|| Error::http(502, "1min.AI 创建 API Key 响应缺少 key"))
}

fn ensure_api_key(team: &str, token: &str) -> Result<String> {
    let client = Client::new(token.to_string());
    let payload = client.get_json(&format!("/api/teams/{team}/keys"), "读取 API Key")?;
    if let Some(key) = payload["apiKeyList"]
        .as_array()
        .and_then(|list| {
            // 只复用 ACTIVE 状态的 Key；拿到 INACTIVE Key 会触发上游 401 invalid api key。
            list.iter()
                .find(|item| item["status"].as_str() == Some("ACTIVE"))
        })
        .and_then(|item| item["key"].as_str())
        .filter(|key| !key.is_empty())
    {
        return Ok(key.to_string());
    }
    create_api_key(team, token)
}

/// OpenAI 兼容通道报告 API Key 失效时：在账号锁内换一把 ACTIVE Key 并 CAS 写回 secret。
/// 若并发请求已换过新 Key（与 rejected_key 不同），直接复用新 Key，不重复建 Key。
pub fn refresh_api_key_after_reject(rejected_key: &str) -> Result<String> {
    let lock = sdk::AccountLock::acquire()?;
    let secret = sdk::account()?["secret"].clone();
    let existing = api_key(&secret);
    if !existing.is_empty() && existing != rejected_key {
        drop(lock);
        return Ok(existing);
    }
    let team = team(&secret)?;
    let token = token(&secret)?;
    let mut key = ensure_api_key(&team, &token)?;
    if key == rejected_key {
        // 列表里仍标 ACTIVE 但上游已拒绝（如后端缓存未同步），强制新建一把。
        key = create_api_key(&team, &token)?;
    }
    let mut next = secret.clone();
    next["apiKey"] = json!(key);
    let _ = sdk::host(
        "account.update",
        json!({ "expect": secret, "secret": next, "public": view(&next) }),
    )?;
    drop(lock);
    Ok(key)
}

pub fn view(secret: &Value) -> Value {
    let token = token_from_payload(secret);
    let user_id = user_id(secret);
    let name = text(secret, &["name"]);
    let tail = token_tail(&token);
    let name = if name.is_empty() || name.contains(&token) {
        format!("1min.AI {tail}")
    } else {
        name
    };
    json!({
        "name": name,
        "uid": user_id,
        "userId": user_id,
        "tokenTail": tail,
        "hasAccessToken": !token.is_empty(),
        "hasSession": !token.is_empty(),
        "hasApiKey": !api_key(secret).is_empty(),
        "canRefresh": true
    })
}

pub fn identity(secret: &Value) -> Result<String> {
    let id = {
        let user_id = user_id(secret);
        if user_id.is_empty() {
            token_tail(&token(secret)?)
        } else {
            user_id
        }
    };
    Ok(format!("onemin-{id}"))
}

pub fn normalize(params: &Value) -> Result<Value> {
    let source = &params["source"];
    let payload = match source["kind"].as_str() {
        Some("manual") => {
            let payload = &source["payload"];
            if let Some(index) = payload.get("methodIndex") {
                if !index.as_u64().is_some_and(|index| index <= 1) {
                    return Err(Error::http(400, "1min.AI 登录方式已变化，请重新选择"));
                }
            }
            payload
                .get("inputs")
                .filter(|value| value.is_object())
                .unwrap_or(payload)
                .clone()
        }
        Some("file_text") => {
            let raw = source["content"].as_str().unwrap_or("").trim();
            serde_json::from_str(raw).unwrap_or_else(|_| json!({ "accessToken": raw }))
        }
        Some("file_base64") => {
            return Err(Error::http(
                400,
                "1min.AI 不支持二进制文件导入，请粘贴网页登录令牌",
            ))
        }
        Some("desktop") => {
            return Err(Error::http(
                400,
                "1min.AI 不支持导入桌面端登录态，请粘贴网页登录令牌",
            ))
        }
        _ => return Err(Error::http(400, "1min.AI 请粘贴网页登录令牌或导入文本凭证")),
    };
    let mut payload = match payload
        .get("credentialText")
        .or_else(|| payload.get("credentialJson"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        Some(raw) => serde_json::from_str(raw).unwrap_or_else(|_| json!({ "accessToken": raw })),
        None => payload,
    };
    for _ in 0..4 {
        let nested = ["secret", "pluginSecret", "auth", "authentication"]
            .iter()
            .find_map(|key| payload.get(*key).filter(|value| value.is_object()).cloned());
        if token_from_payload(&payload).is_empty() {
            if let Some(nested) = nested {
                payload = nested;
                continue;
            }
        }
        break;
    }
    // 兼容把 authentication 字符串直接粘进来的情况（里面仍是 JSON 字符串）
    if let Some(raw) = payload.as_str() {
        let raw = raw.trim();
        if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
            if token_from_payload(&parsed).is_empty() {
                payload = json!({ "accessToken": raw });
            } else {
                payload = parsed;
            }
        } else {
            payload = json!({ "accessToken": raw });
        }
    }
    let raw_token = token(&json!({ "accessToken": token_from_payload(&payload) }))?;
    let (user, fresh_token) = call_refresh(&raw_token).map_err(|mut error| {
        if error.status == Some(401) {
            error.message = "1min.AI 登录令牌无效或已过期，请重新从网页登录态获取".to_string();
        }
        error
    })?;
    let team_id = team_of(&user);
    if team_id.is_empty() {
        return Err(Error::http(
            502,
            "1min.AI 令牌校验通过但读不到团队 ID（teams），可能上游改了响应形态",
        ));
    }
    let user_id = user["uuid"].as_str().unwrap_or("").to_string();
    let email = user["email"].as_str().unwrap_or("").to_string();
    let api_key = ensure_api_key(&team_id, &fresh_token).unwrap_or_default();
    let mut name = text(params, &["name"]);
    if name.is_empty() && !email.is_empty() {
        name = email.clone();
    }
    if name.contains(&fresh_token) {
        name.clear();
    }
    if name.is_empty() {
        name = format!("1min.AI {}", token_tail(&fresh_token));
    }
    let secret = json!({
        "token": fresh_token,
        "apiKey": api_key,
        "teamId": team_id,
        "userId": user_id,
        "email": email,
        "name": name
    });
    Ok(json!({
        "identity": identity(&secret)?,
        "public": view(&secret),
        "secret": secret,
        "desktop": false
    }))
}

/// 用当前网页令牌向 /auth/refresh 换新令牌并 CAS 写回账号。
pub fn refresh() -> Result<String> {
    let lock = sdk::AccountLock::acquire()?;
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let current = token(&secret)?;
    let (user, fresh) = call_refresh(&current)?;
    let fresh_uid = user["uuid"].as_str().unwrap_or("").to_string();
    let old_uid = user_id(&secret);
    if !fresh_uid.is_empty() && !old_uid.is_empty() && fresh_uid != old_uid {
        return Err(Error::http(409, "1min.AI 账号在续期期间发生变化，已中止"));
    }
    if fresh == current {
        drop(lock);
        return Ok(current);
    }
    let mut next = secret.clone();
    next["token"] = json!(fresh);
    let team_id = team_of(&user);
    if !team_id.is_empty() {
        next["teamId"] = json!(team_id);
    }
    let result = sdk::host(
        "account.update",
        json!({ "expect": secret, "secret": next, "public": view(&next) }),
    )?;
    drop(lock);
    if result["updated"] == true {
        Ok(fresh)
    } else {
        // 并发刷新时以最新落盘的凭据为准，不再重复续期。
        let latest = sdk::account()?;
        token(&latest["secret"])
    }
}
