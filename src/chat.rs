//! 1min.AI 对话转发：
//! - 模型在 OpenAI 兼容名单里时，直接转发 `/openai/v1/chat/completions`（标准 SSE、支持 tools）。
//! - 其余「网页专属」模型（claude/gemini/grok 等）走网页通道
//!   `/teams/{team}/features/v2/unified-chat?isStreaming=true`，把 reasoning/content/result/done
//!   事件翻译成 OpenAI chat.completion.chunk SSE（网页通道不支持 function tools）。

use agent2api_wasm_sdk::{self as sdk, http, json, sse::SseDecoder, Error, Result, Value};

use super::{account, errors, util};

const OPENAI_URL: &str = "https://api.1min.ai/openai/v1/chat/completions";

pub fn forward(mut params: Value) -> Result<()> {
    let record = sdk::account()?;
    let secret = record["secret"].clone();
    let body = sdk::take_body(&mut params).unwrap_or(Value::Null);
    drop(params);
    if !body.is_object() {
        return Err(Error::http(400, "请求体必须是 JSON 对象"));
    }
    let model = body["model"]
        .as_str()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if model.is_empty() {
        return Err(Error::http(400, "请求缺少 model"));
    }
    let api_key = account::api_key(&secret);
    if !api_key.is_empty() {
        if openai_forward(&api_key, &body, &model)?.is_some() {
            return Ok(());
        }
    }
    web_forward(&secret, &body, &model)
}

fn is_openai_reasoning_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.starts_with("gpt-5")
        || lower.starts_with("gpt-6")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
}

const ALLOWED_FIELDS: &[&str] = &[
    "model",
    "messages",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "temperature",
    "top_p",
    "max_tokens",
    "max_completion_tokens",
    "stop",
    "presence_penalty",
    "frequency_penalty",
    "n",
    "response_format",
    "reasoning_effort",
    "store",
];

/// 1min.AI 的 OpenAI 兼容端点严格校验字段：未知键直接 400（reasoning/thinking/enable_thinking/seed 等），
/// 也会拒绝不适用模型的 reasoning_effort。这里按白名单清洗请求体，避免透传客户端扩展字段触发 400。
fn sanitize_openai_body(body: &Value, model: &str) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(object) = body.as_object() {
        for (key, value) in object {
            if value.is_null() || !ALLOWED_FIELDS.contains(&key.as_str()) {
                continue;
            }
            match key.as_str() {
                "reasoning_effort" => {
                    if !is_openai_reasoning_model(model) {
                        continue;
                    }
                    let level = value.as_str().unwrap_or("");
                    if !matches!(level, "minimal" | "low" | "medium" | "high" | "xhigh") {
                        continue;
                    }
                }
                "response_format" => {
                    let kind = value["type"].as_str().unwrap_or("");
                    let openai = model.to_ascii_lowercase().starts_with("gpt-");
                    if kind != "text" && !(kind == "json_object" && openai) {
                        continue;
                    }
                }
                _ => {}
            }
            out.insert(key.clone(), value.clone());
        }
    }
    let has_tools = out
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty());
    if !has_tools {
        out.remove("tools");
        out.remove("tool_choice");
        out.remove("parallel_tool_calls");
    }
    if out.contains_key("max_tokens") && out.contains_key("max_completion_tokens") {
        out.remove("max_tokens");
    }
    out.insert("stream".to_string(), json!(true));
    let mut options = out
        .get("stream_options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    options.insert("include_usage".to_string(), json!(true));
    out.insert("stream_options".to_string(), Value::Object(options));
    Value::Object(out)
}

fn openai_forward(api_key: &str, body: &Value, model: &str) -> Result<Option<()>> {
    let request = sanitize_openai_body(body, model);
    let response = http::open_timeout(
        "POST",
        OPENAI_URL,
        json!({
            "Authorization": format!("Bearer {api_key}"),
            "Content-Type": "application/json",
            "Accept": "text/event-stream"
        }),
        Some(&request),
        300_000,
    )?;
    if !(200..300).contains(&response.status) {
        let status = response.status;
        let bytes = response.bytes(1024 * 1024)?;
        let payload: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(&bytes).to_string() }));
        let code = payload["error"]["code"].as_str().unwrap_or("");
        let text = payload["error"]["message"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase();
        if status == 404 && (code == "model_not_found" || text.contains("model not found")) {
            return Ok(None);
        }
        return Err(errors::http_error(status, &payload));
    }
    let mut started = false;
    let mut finished = false;
    let result: Result<()> = (|| {
        let mut response = response;
        let mut decoder = SseDecoder::default();
        while let Some(chunk) = response.read()? {
            for data in decoder.push(&chunk)? {
                let trimmed = data.trim();
                if trimmed == "[DONE]" {
                    if !started {
                        return Err(Error::http(502, "1min.AI 未返回任何有效内容"));
                    }
                    sdk::stream_bytes(b"data: [DONE]\n\n")?;
                    finished = true;
                    return Ok(());
                }
                let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                    return Err(Error::http(502, "1min.AI 流式事件不是有效 JSON"));
                };
                if value["error"].is_object() {
                    return Err(errors::http_error(502, &value));
                }
                if !started {
                    sdk::stream_head(200)?;
                    started = true;
                }
                sdk::stream_bytes(format!("data: {trimmed}\n\n").as_bytes())?;
            }
        }
        Err(Error::http(502, "1min.AI 上游流提前中断，未收到结束标记"))
    })();
    match result {
        Ok(()) => Ok(Some(())),
        Err(error) => {
            if started && !finished {
                let _ = sdk::stream_event(&errors::event(&error));
            }
            Err(error)
        }
    }
}

fn text_of(message: &Value) -> String {
    let mut text = match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        part.get("type").and_then(Value::as_str).and_then(|kind| {
                            matches!(kind, "image_url" | "input_image")
                                .then(|| "[图片]".to_string())
                        })
                    })
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let name = call["function"]["name"].as_str().unwrap_or("tool");
            let arguments = call["function"]["arguments"].as_str().unwrap_or("{}");
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!("（调用工具 {name}：{arguments}）"));
        }
    }
    text
}

fn compose(messages: &[Value]) -> String {
    if messages.len() == 1 {
        if let Some(message) = messages.first() {
            if message["role"].as_str().unwrap_or("user") == "user" {
                return text_of(message);
            }
        }
    }
    let mut out = String::new();
    for message in messages {
        let role = message["role"].as_str().unwrap_or("user");
        let text = text_of(message);
        if text.trim().is_empty() {
            continue;
        }
        let label = match role {
            "system" | "developer" => "System",
            "assistant" => "Assistant",
            "tool" | "function" => "Tool",
            _ => "User",
        };
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(label);
        out.push_str(": ");
        out.push_str(&text);
    }
    out
}

fn web_forward(secret: &Value, body: &Value, model: &str) -> Result<()> {
    let token = account::token(secret)?;
    let team = account::team(secret)?;
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    if messages.is_empty() {
        return Err(Error::http(400, "请求缺少 messages"));
    }
    if body["tools"].as_array().is_some_and(|tools| !tools.is_empty())
        || body["functions"].as_array().is_some_and(|tools| !tools.is_empty())
    {
        return Err(Error::http(
            400,
            "该模型走 1min.AI 网页通道，不支持 function tools；请改选支持工具调用的模型（OpenAI 兼容通道）或关闭工具后重试",
        )
        .with_code("tools_unsupported"));
    }
    let prompt = compose(&messages);
    if prompt.trim().is_empty() {
        return Err(Error::http(400, "请求内容为空"));
    }
    if prompt.chars().count() > 480_000 {
        return Err(Error::http(400, "1min.AI 单条提问最长 500000 字符，当前对话过长"));
    }
    let request = json!({
        "type": "UNIFY_CHAT_WITH_AI",
        "model": model,
        "promptObject": { "prompt": prompt }
    });
    let url = format!("https://api.1min.ai/teams/{team}/features/v2/unified-chat?isStreaming=true");
    let response = http::open_timeout(
        "POST",
        &url,
        json!({
            "X-Auth-Token": format!("Bearer {token}"),
            "Content-Type": "application/json",
            "Accept": "text/event-stream",
            "Origin": "https://app.1min.ai",
            "Referer": "https://app.1min.ai/"
        }),
        Some(&request),
        300_000,
    )?;
    if !(200..300).contains(&response.status) {
        let status = response.status;
        let bytes = response.bytes(1024 * 1024)?;
        return Err(errors::from_bytes(status, &bytes));
    }
    stream_web(response, model)
}

fn map_finish(reason: &str) -> String {
    match reason.trim().to_ascii_lowercase().as_str() {
        "" | "stop" => "stop".to_string(),
        "length" | "max_tokens" => "length".to_string(),
        "tool_calls" | "tool-calls" => "tool_calls".to_string(),
        other => other.to_string(),
    }
}

fn emit(
    id: &str,
    created: i64,
    model: &str,
    delta: Value,
    finish: Value,
    usage: Option<&Value>,
) -> Result<()> {
    let mut chunk = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
    });
    if let Some(usage) = usage {
        chunk["usage"] = usage.clone();
    }
    sdk::stream_event(&chunk)
}

fn stream_web(mut response: http::Response, model: &str) -> Result<()> {
    let id = format!("chatcmpl-{}", util::random_hex(16)?);
    let created = sdk::now() / 1000;
    sdk::stream_head(200)?;
    emit(
        &id,
        created,
        model,
        json!({ "role": "assistant", "content": "" }),
        Value::Null,
        None,
    )?;
    let mut buffer: Vec<u8> = Vec::new();
    let mut current_event = String::new();
    let mut finished = false;
    let mut usage: Option<Value> = None;
    let mut finish_reason = "stop".to_string();
    let mut saw_any = false;
    while let Some(chunk) = response.read()? {
        buffer.extend_from_slice(&chunk);
        if buffer.len() > 8 * 1024 * 1024 {
            return Err(Error::http(502, "1min.AI 流式行过长"));
        }
        loop {
            let Some(pos) = buffer.iter().position(|byte| *byte == b'\n') else {
                break;
            };
            let raw: Vec<u8> = buffer.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            if let Some(rest) = line.strip_prefix("event:") {
                current_event = rest.trim().to_string();
                continue;
            }
            let Some(rest) = line.strip_prefix("data:") else {
                continue;
            };
            let data = rest.trim();
            if data.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            match current_event.as_str() {
                "reasoning" => {
                    if let Some(text) = value["content"].as_str().filter(|text| !text.is_empty()) {
                        saw_any = true;
                        emit(
                            &id,
                            created,
                            model,
                            json!({ "reasoning_content": text }),
                            Value::Null,
                            None,
                        )?;
                    }
                }
                "content" => {
                    if let Some(text) = value["content"].as_str().filter(|text| !text.is_empty()) {
                        saw_any = true;
                        emit(
                            &id,
                            created,
                            model,
                            json!({ "content": text }),
                            Value::Null,
                            None,
                        )?;
                    }
                }
                "result" => {
                    let meta = &value["aiRecord"]["metadata"];
                    if meta.is_object() {
                        let input = meta["inputToken"].as_i64().unwrap_or(0).max(0);
                        let output = meta["outputToken"].as_i64().unwrap_or(0).max(0);
                        let total = meta["totalToken"]
                            .as_i64()
                            .unwrap_or(input.saturating_add(output))
                            .max(0);
                        usage = Some(json!({
                            "prompt_tokens": input,
                            "completion_tokens": output,
                            "total_tokens": total
                        }));
                        if let Some(reason) =
                            meta["finishReason"].as_str().filter(|reason| !reason.is_empty())
                        {
                            finish_reason = map_finish(reason);
                        }
                    }
                    saw_any = true;
                }
                "done" => {
                    finished = true;
                    break;
                }
                "error" => {
                    let message = value["message"]
                        .as_str()
                        .or_else(|| value["content"].as_str())
                        .unwrap_or("1min.AI 上游返回错误");
                    return Err(Error::http(502, message).with_code("onemin_upstream"));
                }
                _ => {
                    if current_event.is_empty() {
                        if let Some(text) =
                            value["content"].as_str().filter(|text| !text.is_empty())
                        {
                            saw_any = true;
                            emit(
                                &id,
                                created,
                                model,
                                json!({ "content": text }),
                                Value::Null,
                                None,
                            )?;
                        }
                    }
                }
            }
        }
        if finished {
            break;
        }
    }
    if !finished && !saw_any {
        return Err(Error::http(502, "1min.AI 流中未出现有效内容"));
    }
    emit(
        &id,
        created,
        model,
        json!({}),
        json!(finish_reason),
        usage.as_ref(),
    )?;
    sdk::stream_bytes(b"data: [DONE]\n\n")?;
    Ok(())
}
