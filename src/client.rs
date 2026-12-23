//! 所有 HTTP 都经宿主发出（插件无网络能力）；只访问白名单里的 https://api.1min.ai。

use agent2api_wasm_sdk::{http, json, Error, Result, Value};

use super::errors;

pub const BASE: &str = "https://api.1min.ai";

pub struct Client {
    pub token: String,
}

impl Client {
    pub fn new(token: String) -> Self {
        Self { token }
    }

    pub fn auth_headers(&self) -> Result<Value> {
        if self.token.trim().is_empty() {
            return Err(Error::http(401, "1min.AI 账号缺少登录令牌"));
        }
        Ok(json!({
            "X-Auth-Token": format!("Bearer {}", self.token),
            "Accept": "application/json",
            "Origin": "https://app.1min.ai",
            "Referer": "https://app.1min.ai/"
        }))
    }

    pub fn get_json(&self, path: &str, operation: &str) -> Result<Value> {
        let response = http::open_timeout(
            "GET",
            &format!("{BASE}{path}"),
            self.auth_headers()?,
            None,
            20_000,
        )?;
        read_json(response, operation, 4 * 1024 * 1024)
    }

    pub fn post_json(&self, path: &str, body: &Value, operation: &str) -> Result<Value> {
        let mut headers = self.auth_headers()?;
        headers["Content-Type"] = json!("application/json");
        let response = http::open_timeout(
            "POST",
            &format!("{BASE}{path}"),
            headers,
            Some(body),
            30_000,
        )?;
        read_json(response, operation, 4 * 1024 * 1024)
    }
}

pub fn read_json(response: http::Response, operation: &str, limit: usize) -> Result<Value> {
    let status = response.status;
    let bytes = response.bytes(limit)?;
    let payload: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        json!({ "message": String::from_utf8_lossy(&bytes).to_string() })
    });
    if !(200..300).contains(&status) {
        let mut error = errors::http_error(status, &payload);
        error.message = format!("{operation}失败：{}", error.message);
        return Err(error);
    }
    Ok(payload)
}
