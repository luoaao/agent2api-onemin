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
        if openai_forward(&secret, &body, &model)?.is_some() {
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
/// message 层同样严格：assistant 的 reasoning/reasoning_content/name、tool 的 name、tool_calls 的 index
/// 都会 400；developer 角色与图片 content 数组也会被拒。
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
                    // 实测 2026-12-31：minimal 在 gpt-5.5 / gpt-6.1 上游返回 400 provider rejected，
                    // low/medium/high/xhigh 均 200。
                    if !matches!(level, "low" | "medium" | "high" | "xhigh") {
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
    } else {
        // 1min 的 OpenAI 端点不支持 parallel_tool_calls（带 tools 也报 400）
        out.remove("parallel_tool_calls");
    }
    if let Some(tools) = out.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools.iter_mut() {
            if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut) {
                // strict 只对部分模型可用，统一去掉避免 400。
                function.remove("strict");
            }
        }
    }
    if let Some(object) = out.get_mut("messages").and_then(Value::as_array_mut) {
        sanitize_messages(object, model);
    }
    if out.contains_key("max_tokens") && out.contains_key("max_completion_tokens") {
        out.remove("max_tokens");
    }
    clamp_max_tokens(&mut out);
    enforce_limits(&mut out);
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

/// 1min 网关对所有模型硬性限制 max_tokens/max_completion_tokens <= 32768（模型元数据里的 MAX_OUTPUT_TOKEN 更大但接口校验更小）。
fn clamp_max_tokens(out: &mut serde_json::Map<String, Value>) {
    const LIMIT: u64 = 32768;
    for key in ["max_tokens", "max_completion_tokens"] {
        if let Some(value) = out.get_mut(key) {
            let number = value
                .as_u64()
                .or_else(|| value.as_i64().filter(|n| *n > 0).map(|n| n as u64));
            if let Some(number) = number {
                if number > LIMIT {
                    *value = json!(LIMIT);
                }
            } else {
                out.remove(key);
            }
        }
    }
}

fn sanitize_messages(messages: &mut [Value], model: &str) {
    let openai = model.to_ascii_lowercase().starts_with("gpt-");
    for message in messages.iter_mut() {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        let role = object
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if role == "developer" {
            object.insert("role".to_string(), json!("system"));
        } else if role == "function" {
            object.insert("role".to_string(), json!("tool"));
        }
        match object.get("role").and_then(Value::as_str).unwrap_or("") {
            "system" | "user" => {
                // 只保留 role 与 content（1min 不接受 system/user 上的 name 等扩展键）
                let content = object.get("content").cloned().unwrap_or(Value::Null);
                let content = simplify_content(content, false);
                object.clear();
                object.insert("role".to_string(), json!(role));
                object.insert("content".to_string(), content);
            }
            "assistant" => {
                let content = object.get("content").cloned().unwrap_or(Value::Null);
                let content = simplify_content(content, true);
                let tool_calls = object.get("tool_calls").cloned();
                object.clear();
                object.insert("role".to_string(), json!("assistant"));
                object.insert("content".to_string(), content);
                if let Some(calls) = tool_calls {
                    object.insert("tool_calls".to_string(), sanitize_tool_calls(calls));
                }
            }
            "tool" => {
                let content = object.get("content").cloned().unwrap_or(Value::Null);
                let content = simplify_content(content, true);
                let call_id = object.get("tool_call_id").cloned().unwrap_or(Value::Null);
                object.clear();
                object.insert("role".to_string(), json!("tool"));
                object.insert("content".to_string(), content);
                if !call_id.is_null() {
                    object.insert("tool_call_id".to_string(), call_id);
                }
            }
            _ => {}
        }
        let _ = openai;
    }
}

/// content 若是数组：文本片段合并为字符串，图片片段替换为「[图片]」占位。
/// 1min 的 OpenAI 兼容端点不接受 content 数组（即便模型支持图片也返回 400 Invalid input），
/// 且 deepseek-flash 本身是纯文本模型，因此统一拍平成字符串。
fn simplify_content(content: Value, _allow_array: bool) -> Value {
    let Value::Array(parts) = &content else {
        return content;
    };
    let mut chunks: Vec<String> = Vec::new();
    for part in parts {
        let kind = part["type"].as_str().unwrap_or("");
        if kind == "text" || kind == "input_text" {
            if let Some(text) = part["text"].as_str() {
                chunks.push(text.to_string());
            }
        } else if matches!(kind, "image_url" | "image" | "input_image") {
            chunks.push("[图片]".to_string());
        }
    }
    Value::String(chunks.join("\n"))
}

fn sanitize_tool_calls(calls: Value) -> Value {
    let Some(array) = calls.as_array() else {
        return calls;
    };
    let cleaned: Vec<Value> = array
        .iter()
        .map(|call| {
            let id = call.get("id").cloned().unwrap_or(Value::Null);
            let kind = call
                .get("type")
                .cloned()
                .unwrap_or_else(|| json!("function"));
            let function = call.get("function").cloned().unwrap_or(Value::Null);
            let mut out = serde_json::Map::new();
            if !id.is_null() {
                out.insert("id".to_string(), id);
            }
            out.insert("type".to_string(), kind);
            if function.is_object() {
                out.insert("function".to_string(), function);
            }
            Value::Object(out)
        })
        .collect();
    Value::Array(cleaned)
}


/// 1min OpenAI 兼容接口的硬上限：messages ≤ 200 条、tools ≤ 128 个、
/// messages + tools + response_format 序列化后 ≤ 100000 字符、单条字符串 ≤ 100000 字符。
const MAX_MESSAGES: usize = 200;
const MAX_TOOLS: usize = 128;
const MAX_TOTAL_CHARS: usize = 95_000;

fn json_len(value: &Value) -> usize {
    serde_json::to_string(value).map(|s| s.chars().count()).unwrap_or(usize::MAX)
}

fn total_size(out: &serde_json::Map<String, Value>) -> usize {
    let mut total = 0;
    for key in ["messages", "tools", "response_format"] {
        if let Some(value) = out.get(key) {
            total += json_len(value);
        }
    }
    total
}

/// 压缩过长的工具定义：去掉参数里的 description/title/examples，必要时再缩短顶层 description。
fn compact_tools(tools: &mut Vec<Value>) {
    if tools.len() > MAX_TOOLS {
        tools.truncate(MAX_TOOLS);
    }
    for tool in tools.iter_mut() {
        if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut) {
            if let Some(params) = function.get_mut("parameters") {
                strip_schema_text(params);
            }
        }
    }
}

fn strip_schema_text(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in ["description", "title", "examples"] {
                map.remove(key);
            }
            for (_, child) in map.iter_mut() {
                strip_schema_text(child);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                strip_schema_text(item);
            }
        }
        _ => {}
    }
}

fn truncate_content(message: &mut Value) {
    let Some(object) = message.as_object_mut() else {
        return;
    };
    if let Some(Value::String(text)) = object.get_mut("content") {
        if text.chars().count() > MAX_TOTAL_CHARS {
            let cut: String = text.chars().take(MAX_TOTAL_CHARS).collect();
            *text = cut;
        }
    }
}

/// 把消息切成「单元」下标区间：带 tool_calls 的 assistant 连同紧随其后的 tool 结果视为一个单元。
/// 只记录下标，不复制消息，避免大请求下复制带来的算力消耗。
fn unit_ranges(messages: &[Value]) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        let has_calls = message["role"].as_str() == Some("assistant")
            && message["tool_calls"]
                .as_array()
                .is_some_and(|calls| !calls.is_empty());
        if has_calls {
            let mut next = index + 1;
            while next < messages.len() && messages[next]["role"].as_str() == Some("tool") {
                next += 1;
            }
            ranges.push((index, next));
            index = next;
        } else if message["role"].as_str() == Some("tool") {
            // 孤立的 tool 结果：单独成组，稍后整组丢弃
            ranges.push((index, index + 1));
            index += 1;
        } else {
            ranges.push((index, index + 1));
            index += 1;
        }
    }
    ranges
}

/// 判断一组 assistant tool_calls + 其后的 tool 结果是否严格配对（每个调用恰好一个结果）。
fn group_valid(messages: &[Value], range: (usize, usize)) -> bool {
    let (start, end) = range;
    let first = &messages[start];
    if first["role"].as_str() == Some("tool") {
        return false; // 孤立 tool 结果
    }
    let is_assistant_calls = first["role"].as_str() == Some("assistant")
        && first["tool_calls"]
            .as_array()
            .is_some_and(|calls| !calls.is_empty());
    if !is_assistant_calls {
        return end == start + 1;
    }
    let calls = first["tool_calls"]
        .as_array()
        .map(|calls| calls.len())
        .unwrap_or(0);
    let results = end.saturating_sub(start + 1);
    if results != calls {
        return false;
    }
    // 每个 tool_call_id 恰好出现一次
    let mut ids: Vec<&str> = first["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|call| call["id"].as_str())
        .collect();
    let mut result_ids: Vec<&str> = messages[start + 1..end]
        .iter()
        .filter_map(|m| m["tool_call_id"].as_str())
        .collect();
    ids.sort_unstable();
    result_ids.sort_unstable();
    ids == result_ids
}

/// 消息裁剪：保留开头的 system 消息，按单元从最旧开始丢弃，直到条数与字符预算都满足限制。
/// 全程只做下标运算与轻量长度估算，不复制整棵消息树。
fn trim_messages(messages: Vec<Value>, budget: usize) -> Vec<Value> {
    let mut system: Vec<Value> = Vec::new();
    let mut rest: Vec<Value> = Vec::new();
    for message in messages {
        if message["role"].as_str() == Some("system") {
            system.push(message);
        } else {
            rest.push(message);
        }
    }
    if system.len() > 4 {
        system.truncate(4);
    }
    let system_chars: usize = system.iter().map(json_len).sum::<usize>() + 2;
    let ranges = unit_ranges(&rest);
    // 预先算每组字符数
    let sizes: Vec<usize> = ranges
        .iter()
        .map(|(start, end)| {
            rest[*start..*end]
                .iter()
                .map(json_len)
                .sum::<usize>()
                + (*end - *start)
        })
        .collect();
    let mut total_chars: usize = system_chars + sizes.iter().sum::<usize>();
    let mut total_count: usize = system.len() + rest.len();
    let max_rest = MAX_MESSAGES.saturating_sub(system.len()).max(2);
    let mut keep_from = 0usize;
    // 从最旧的有效单元开始丢弃
    while keep_from < ranges.len() {
        let (start, end) = ranges[keep_from];
        if total_chars <= budget && total_count <= max_rest {
            break;
        }
        total_chars = total_chars.saturating_sub(sizes[keep_from]);
        total_count = total_count.saturating_sub(end - start);
        keep_from += 1;
    }
    let mut result = system;
    for (index, (start, end)) in ranges.iter().enumerate() {
        if index < keep_from {
            continue;
        }
        if !group_valid(&rest, (*start, *end)) {
            continue;
        }
        result.extend(rest[*start..*end].iter().cloned());
    }
    result
}

fn enforce_limits(out: &mut serde_json::Map<String, Value>) {
    if let Some(tools) = out.get_mut("tools").and_then(Value::as_array_mut) {
        compact_tools(tools);
    }
    if let Some(messages) = out.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages.iter_mut() {
            truncate_content(message);
        }
    }
    // tools + response_format 先算进去，剩余预算留给 messages
    let mut fixed = 0;
    if let Some(tools) = out.get("tools") {
        fixed += json_len(tools);
    }
    if let Some(format) = out.get("response_format") {
        fixed += json_len(format);
    }
    if fixed > MAX_TOTAL_CHARS / 2 {
        // tools 过大时先去掉顶层 description，只留名字与参数结构
        if let Some(tools) = out.get_mut("tools").and_then(Value::as_array_mut) {
            for tool in tools.iter_mut() {
                if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut) {
                    function.remove("description");
                }
            }
        }
        fixed = out.get("tools").map(json_len).unwrap_or(0)
            + out.get("response_format").map(json_len).unwrap_or(0);
    }
    if fixed > MAX_TOTAL_CHARS / 2 {
        out.remove("response_format");
        fixed = out.get("tools").map(json_len).unwrap_or(0);
    }
    let budget = MAX_TOTAL_CHARS.saturating_sub(fixed);
    if let Some(messages) = out.get_mut("messages").and_then(Value::as_array_mut) {
        let trimmed = trim_messages(std::mem::take(messages), budget);
        *messages = trimmed;
    }
}

fn err_field<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload["error"][key].as_str().unwrap_or("")
}

fn is_api_key_rejected(status: u16, payload: &Value) -> bool {
    if status != 401 && status != 403 {
        return false;
    }
    let text = err_field(payload, "message").to_ascii_lowercase();
    let code = err_field(payload, "code");
    code == "invalid_api_key"
        || code == "missing_api_key"
        || text.contains("invalid or inactive api key")
        || text.contains("invalid api key")
}

fn should_drop_tool_choice(status: u16, payload: &Value, request: &Value) -> bool {
    status == 400
        && request.get("tool_choice").is_some_and(|v| !v.is_null())
        && (err_field(payload, "param") == "tool_choice"
            || err_field(payload, "message").to_ascii_lowercase().contains("tool_choice"))
}

fn should_drop_reasoning(status: u16, payload: &Value, request: &Value) -> bool {
    status == 400
        && request.get("reasoning_effort").is_some_and(|v| !v.is_null())
        && (err_field(payload, "param") == "reasoning_effort"
            || {
                let msg = err_field(payload, "message").to_ascii_lowercase();
                msg.contains("reasoning_effort")
                    || msg.contains("provider rejected these request parameters")
            })
}

fn openai_forward(secret: &Value, body: &Value, model: &str) -> Result<Option<()>> {
    let mut api_key = account::api_key(secret);
    if api_key.is_empty() {
        return Ok(None);
    }
    let mut request = sanitize_openai_body(body, model);
    let mut dropped_tool_choice = false;
    let mut dropped_reasoning = false;
    let mut rotated_key = false;

    // 流尚未开始前若上游拒绝 tool_choice / reasoning_effort / API Key，做有界降级重试（最多 3 次额外请求）。
    let response = loop {
        let resp = http::open_timeout(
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
        if (200..300).contains(&resp.status) {
            break resp;
        }
        let status = resp.status;
        let bytes = resp.bytes(1024 * 1024)?;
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
        // 部分模型（如 qwen3.7/3.8-flash、glm-5.3-flash）不支持 tool_choice="required" 或指定函数（400）。
        // 去掉强制 tool_choice 保留 tools（退化为 auto），避免直接失败。
        if !dropped_tool_choice && should_drop_tool_choice(status, &payload, &request) {
            if let Some(map) = request.as_object_mut() {
                map.remove("tool_choice");
            }
            dropped_tool_choice = true;
            continue;
        }
        // 某些模型经上游 provider 转发时拒绝 reasoning_effort（400 provider rejected），去掉后重试。
        if !dropped_reasoning && should_drop_reasoning(status, &payload, &request) {
            if let Some(map) = request.as_object_mut() {
                map.remove("reasoning_effort");
            }
            dropped_reasoning = true;
            continue;
        }
        // API Key 失效（401/403）不是网页 JWT 失效：自动换 ACTIVE API Key 重试一次；
        // 仍失败时无 tools 回退网页通道，有 tools 返回 API Key 专用错误，不误报 token_expired 踢掉账号。
        if !rotated_key && is_api_key_rejected(status, &payload) {
            rotated_key = true;
            if let Ok(next_key) = account::refresh_api_key_after_reject(&api_key) {
                if !next_key.is_empty() && next_key != api_key {
                    api_key = next_key;
                    continue;
                }
            }
            let has_tools = request
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|tools| !tools.is_empty());
            if !has_tools {
                return Ok(None);
            }
            return Err(Error::http(
                503,
                "1min.AI API Key 已失效且自动更换失败，请稍后重试或在平台重新创建 API Key",
            )
            .with_code("onemin_api_key_unavailable"));
        }
        return Err(errors::http_error(status, &payload));
    };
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
                    let status = value["error"]["status"]
                        .as_u64()
                        .or_else(|| value["error"]["status_code"].as_u64())
                        .or_else(|| value["error"]["code"].as_u64())
                        .and_then(|status| u16::try_from(status).ok())
                        .filter(|status| (400..600).contains(status))
                        .unwrap_or(502);
                    return Err(errors::http_error(status, &value));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_minimal_reasoning_effort_but_keeps_supported_levels() {
        let body = json!({
            "model": "gpt-6.1-sol",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "minimal"
        });
        assert!(sanitize_openai_body(&body, "gpt-6.1-sol").get("reasoning_effort").is_none());
        for lv in ["low", "medium", "high", "xhigh"] {
            let mut b = body.clone();
            b["reasoning_effort"] = json!(lv);
            assert_eq!(sanitize_openai_body(&b, "gpt-6.1-sol")["reasoning_effort"], lv);
        }
    }

    #[test]
    fn detects_tool_choice_rejection_only_when_present() {
        let req = json!({"model":"glm-5.3-flash","tool_choice":"required","tools":[{"type":"function"}]});
        let err = json!({"error":{"message":"This tool_choice is not supported for this model.","param":"tool_choice","code":"invalid_request_error"}});
        assert!(should_drop_tool_choice(400, &err, &req));
        let no_tc = json!({"model":"glm-5.3-flash","tools":[{"type":"function"}]});
        assert!(!should_drop_tool_choice(400, &err, &no_tc));
        assert!(!should_drop_tool_choice(500, &err, &req));
    }

    #[test]
    fn detects_provider_rejected_reasoning_effort() {
        let req = json!({"model":"gpt-5.5","reasoning_effort":"low"});
        let err = json!({"error":{"message":"The provider rejected these request parameters.","type":"invalid_request_error","code":"invalid_request_error"}});
        assert!(should_drop_reasoning(400, &err, &req));
        assert!(!should_drop_reasoning(401, &err, &req));
    }

    #[test]
    fn api_key_rejection_not_confused_with_other_401() {
        let api_err = json!({"error":{"message":"Invalid or inactive API key.","type":"authentication_error","code":"missing_api_key"}});
        assert!(is_api_key_rejected(401, &api_err));
        let jwt_err = json!({"error":{"message":"Invalid authentication token"}});
        assert!(!is_api_key_rejected(401, &jwt_err));
    }
}
