//! 1min.AI 错误分类：401/无效 Key 视为令牌失效，额度相关视为 quota_limited，其余 fatal。

use agent2api_wasm_sdk::{self as sdk, json, Error, Value};

use super::util;

pub fn message(body: &Value) -> String {
    for value in [body.get("error"), Some(body)].into_iter().flatten() {
        if let Some(raw) = value
            .as_str()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        {
            return raw.chars().take(3000).collect();
        }
        for key in ["message", "Message", "msg", "errorCode"] {
            if let Some(raw) = value[key]
                .as_str()
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
            {
                return raw.chars().take(3000).collect();
            }
        }
    }
    "上游错误".to_string()
}

fn upstream_code(body: &Value) -> Option<i64> {
    [body.get("error"), Some(body)]
        .into_iter()
        .flatten()
        .find_map(|value| {
            value
                .get("code")
                .or_else(|| value.get("Code"))
                .and_then(|code| {
                    code.as_i64()
                        .or_else(|| code.as_str().and_then(|text| text.trim().parse().ok()))
                })
        })
}

pub fn classify(status: u16, body: &Value) -> Value {
    let raw = message(body);
    let lower = raw.to_ascii_lowercase();
    let code = upstream_code(body);
    let message = format!("上游返回 {status}: {raw}");
    let (kind, message, reset_at) = if status == 401
        || lower.contains("invalid or inactive api key")
        || lower.contains("invalid api key")
        || lower.contains("invalid authentication token")
        || lower.contains("missing api key")
    {
        ("token_expired", message, None)
    } else if lower.contains("insufficient") && lower.contains("credit")
        || lower.contains("credit") && (lower.contains("exhaust") || lower.contains("not enough"))
        || lower.contains("quota")
    {
        (
            "quota_limited",
            format!("{message}；1min.AI 积分可能已用完，等待每日发放或充值后恢复"),
            Some(util::next_day_boundary(sdk::now())),
        )
    } else if ["content policy", "content filter", "content blocked", "safety", "violat"]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        (
            "content_blocked",
            format!("{message}；内容被上游策略拒绝，不是账号问题"),
            None,
        )
    } else if status == 429 {
        ("quota_limited", message, None)
    } else {
        ("fatal", message, None)
    };
    json!({ "kind": kind, "status": status, "message": message,
        "upstream_code": code, "reset_at": reset_at })
}

pub fn http_error(status: u16, body: &Value) -> Error {
    let status = if (400..600).contains(&status) {
        status
    } else {
        502
    };
    let class = classify(status, body);
    Error::http(
        status,
        class["message"].as_str().unwrap_or("1min.AI 上游错误"),
    )
    .with_code("onemin_upstream")
    .with_reset(class["reset_at"].as_i64())
}

pub fn from_bytes(status: u16, bytes: &[u8]) -> Error {
    let body = serde_json::from_slice(bytes)
        .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(bytes) }));
    http_error(status, &body)
}

pub fn event(error: &Error) -> Value {
    json!({ "error": { "message": error.message, "status": error.status.unwrap_or(502),
        "type": "upstream_error", "code": error.code, "reset_at": error.reset_at } })
}
