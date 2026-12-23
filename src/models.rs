//! 1min.AI 模型目录：公开 `/models?feature=ALL`，筛出支持 UNIFY_CHAT_WITH_AI 的聊天模型。
//! 另取 OpenAI 兼容端点 `/openai/v1/models` 判断该模型能否走标准 Chat Completions（支持 tools）。

use agent2api_wasm_sdk::{self as sdk, http, json, Error, Result, Value};

use super::account;

const TTL_MS: i64 = 10 * 60 * 1000;
const CATALOG_URL: &str = "https://api.1min.ai/models?feature=ALL";
const OPENAI_MODELS_URL: &str = "https://api.1min.ai/openai/v1/models";

fn empty() -> Value {
    json!({ "models": [], "meta": { "remote": false, "refreshed_at": 0 } })
}

fn cached() -> Result<Value> {
    let value = sdk::catalog::cached()?;
    Ok(if value["models"].is_array() && value["meta"].is_object() {
        value
    } else {
        empty()
    })
}

pub fn list(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        return Ok(empty());
    }
    cached()
}

fn outcome(mut list: Value, refreshed: bool, message: Option<String>) -> Value {
    list["refreshed"] = json!(refreshed);
    list["count"] = json!(list["models"].as_array().map(Vec::len).unwrap_or(0));
    if let Some(message) = message {
        list["message"] = json!(message);
    }
    list
}

fn fetch_catalog() -> Result<Vec<Value>> {
    let response = http::open_timeout(
        "GET",
        CATALOG_URL,
        json!({ "Accept": "application/json" }),
        None,
        20_000,
    )?;
    let status = response.status;
    let bytes = response.bytes(8 * 1024 * 1024)?;
    if !(200..300).contains(&status) {
        return Err(Error::http(
            if status >= 400 { status } else { 502 },
            format!("1min.AI 模型目录查询失败（HTTP {status}）"),
        ));
    }
    let payload: Value = serde_json::from_slice(&bytes)
        .map_err(|_| Error::http(502, "1min.AI 模型目录未返回有效 JSON"))?;
    payload["models"]
        .as_array()
        .cloned()
        .ok_or_else(|| Error::http(502, "1min.AI 模型目录缺少 models"))
}

fn compat_ids(secret: &Value) -> Vec<String> {
    let key = account::api_key(secret);
    if key.is_empty() {
        return Vec::new();
    }
    let Ok(response) = http::open_timeout(
        "GET",
        OPENAI_MODELS_URL,
        json!({ "Authorization": format!("Bearer {key}"), "Accept": "application/json" }),
        None,
        10_000,
    ) else {
        return Vec::new();
    };
    if !(200..300).contains(&response.status) {
        return Vec::new();
    }
    let Ok(bytes) = response.bytes(2 * 1024 * 1024) else {
        return Vec::new();
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| {
            value["data"].as_array().map(|rows| {
                rows.iter()
                    .filter_map(|row| row["id"].as_str().map(str::to_string))
                    .collect()
            })
        })
        .unwrap_or_default()
}

pub fn refresh(params: &Value) -> Result<Value> {
    if params["account"].as_str().unwrap_or("").is_empty() {
        return Ok(outcome(empty(), false, None));
    }
    let previous = cached()?;
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    account::token(&secret)?;
    if params["force"].as_bool() != Some(true) {
        let age = sdk::now().saturating_sub(
            previous["meta"]["refreshed_at"].as_i64().unwrap_or(0),
        );
        if previous["meta"]["remote"] == true && (0..TTL_MS).contains(&age) {
            return Ok(outcome(previous, false, None));
        }
    }
    let rows = match fetch_catalog() {
        Ok(rows) => rows,
        Err(error) => return Ok(outcome(previous, false, Some(error.message))),
    };
    let compat = compat_ids(&secret);
    let mut models: Vec<Value> = Vec::new();
    for row in rows {
        let Some(id) = row["modelId"].as_str().map(str::trim).filter(|id| !id.is_empty()) else {
            continue;
        };
        let chat = row["features"]
            .as_array()
            .is_some_and(|features| {
                features
                    .iter()
                    .any(|feature| feature.as_str() == Some("UNIFY_CHAT_WITH_AI"))
            });
        if !chat {
            continue;
        }
        // 只收状态 ACTIVE 的模型：DISABLED 或上游已下架的不进目录（实测 meta/llama-4-scout-instruct 就是 DISABLED，调用 502）
        if row["status"].as_str().map(str::trim).unwrap_or("").to_ascii_uppercase() != "ACTIVE" {
            continue;
        }
        if models
            .iter()
            .any(|model: &Value| model["id"].as_str() == Some(id))
        {
            continue;
        }
        let name = row["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(id);
        let deprecated = row["deprecationDate"]
            .as_str()
            .map(str::trim)
            .is_some_and(|date| !date.is_empty());
        models.push(json!({
            "id": id,
            "name": name,
            "kind": "chat",
            "supportsToolCall": compat.iter().any(|entry| entry == id),
            "supportsReasoning": true,
            "supportsImages": false,
            "deprecated": deprecated
        }));
    }
    if models.is_empty() {
        return Ok(outcome(
            previous,
            false,
            Some("1min.AI 模型目录为空，保留现有清单".to_string()),
        ));
    }
    let refreshed = sdk::catalog::refreshed(models);
    if refreshed.to_string().len() > 256 * 1024 {
        return Ok(outcome(
            previous,
            false,
            Some("1min.AI 模型目录超过宿主限额，保留现有清单".to_string()),
        ));
    }
    Ok(refreshed)
}
