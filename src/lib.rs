//! 1min.AI（app.1min.ai）提供商插件。
//!
//! 凭证是网页登录令牌（JWT，`X-Auth-Token: Bearer <jwt>`），7 天有效，`/auth/refresh` 自动续期。
//! 对话：能在 OpenAI 兼容名单里的模型走 `/openai/v1/chat/completions`（标准 SSE + tools），
//! 其余网页专属模型走 `/teams/{team}/features/v2/unified-chat`（自定义 SSE 事件翻译成 OpenAI 格式）。
//! 余额/签到用网页令牌读 `/teams/{team}/credits` 与 `/teams/{team}/topups`。

mod account;
mod balance;
mod chat;
mod checkin;
mod client;
mod errors;
mod login;
mod models;
mod util;

use agent2api_wasm_sdk::{self as sdk, json, Error, Result, Value};

sdk::export_provider!(handle);

fn metadata() -> Value {
    use sdk::error_rules::attach;
    let meta = json!({
        "id": "onemin",
        "label": "1min.AI",
        "order": 230,
        "capabilities": {
            "chat": true,
            "stateful": false,
            "refresh": true,
            "model_refresh": true,
            "usage": true,
            "checkin": true,
            "claims": false,
            "web_login": false,
            "sse_model_rewrite": false,
            "sse_strip_newline_chunks": false,
            "anonymous_default_session": false,
            "system_proxy_when_unset": false,
            "refresh_uses_account": true,
            "supports_default_model": false,
            "env_credentials": false
        },
        "login_methods": [
            {
                "kind": "token",
                "label": "网页登录令牌",
                "placeholder": "粘贴 eyJ 开头的网页登录令牌",
                "extra_fields": []
            }
        ],
        "account_features": {
            "usage": true,
            "credit_detail": true,
            "identifier": ["userId"]
        },
        "checkin": {
            "description": "每日首次带登录态访问自动发放 15000 积分（太平洋时间 0 点重置）；触发后以当日 DAILY_FREE_CREDIT 流水确认",
            "modes": ["checkin"],
            "daily": true
        }
    });
    attach(meta, vec![], vec![])
}

fn handle(method: &str, params: Value) -> Result<Value> {
    match method {
        "init" => Ok(json!([metadata()])),
        "ping" => Ok(json!(true)),
        "provider.info" => Ok(metadata()),
        "settings.schema" => Ok(Value::Null),
        "admin.action" if params["action"] == "auth.methods" => Ok(login::methods(
            params["payload"]["locale"].as_str().unwrap_or("zh-CN"),
        )),
        "account.normalize" => account::normalize(&params),
        "account.view" => Ok(account::view(&params["secret"])),
        "account.identity" => Ok(json!(account::identity(&params["secret"])?)),
        "token.ensure" => Ok(json!(account::ensure()?)),
        "token.refresh" => Ok(json!(account::refresh()?)),
        "token.expiring" => Ok(json!(account::expiring(&params)?)),
        "models.list" => models::list(&params),
        "models.refresh" => models::refresh(&params),
        "usage.query" => balance::query(),
        "checkin.claim" => checkin::claim(),
        "conversation" => {
            chat::forward(params)?;
            Ok(Value::Null)
        }
        "images.capabilities" => Ok(json!({ "generation": false, "editing": false })),
        "classify" => Ok(errors::classify(
            params["status"]
                .as_u64()
                .and_then(|value| u16::try_from(value).ok())
                .unwrap_or(502),
            &params["body"],
        )),
        "is_error_response" => Ok(json!(
            params["status"].as_u64().unwrap_or(502) >= 400
                || params["body"]
                    .get("error")
                    .is_some_and(|value| !value.is_null())
        )),
        "error.policy" => Ok(Value::Null),
        "retry.decision" => Ok(json!({ "action": "default" })),
        "retry_advice" => Ok(Value::Null),
        "cooldown_models" => Ok(json!({ "models": [] })),
        "refusal_markers" => Ok(json!({ "finishes": [], "markers": [] })),
        "reasoning_patch" => Ok(json!({
            "action": "skip",
            "reason": "1min.AI 上游按模型自选思考，原样透传请求"
        })),
        _ => Err(Error::unsupported()),
    }
}
