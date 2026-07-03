//! Codex `/v1/responses` ⇄ OpenAI `/chat/completions` translator.
//!
//! Used when a Relay account is flagged with `relay_protocol = "chat_completions"`,
//! e.g. GLM Coding Plan. Codex CLI talks the new `/v1/responses` wire format,
//! but GLM (and many "OpenAI-compatible" relays) only speak `/chat/completions`.
//! This module translates requests outbound and SSE / sync responses inbound,
//! all in-process — no separate daemon.
//!
//! GLM emits `delta.reasoning_content` chunks for thinking. We surface those as
//! `response.reasoning_summary_text.delta` so Codex CLI shows reasoning in real time.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::relay_tools::{self, RelayToolContext};

#[derive(Debug)]
pub enum TranslateError {
    InvalidJson(String),
    Serialize(String),
}

impl std::fmt::Display for TranslateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidJson(e) => write!(f, "invalid JSON in request body: {}", e),
            Self::Serialize(e) => write!(f, "serialization failed: {}", e),
        }
    }
}

impl std::error::Error for TranslateError {}

/// State threaded between the request translation and SSE / sync response
/// translation. Owned by the per-request task on proxy.rs.
#[derive(Debug, Clone)]
pub struct TranslatorState {
    pub response_id: String,
    pub model: String,
    pub created_at: u64,
    #[allow(dead_code)]
    pub stream_requested: bool,
    pub request_metadata: Value,

    // Streaming state (mutated by handle_chunk):
    seq_num: u64,
    full_content: String,
    full_reasoning_content: String,
    message_idx: Option<usize>,
    item_id: Option<String>,
    next_idx: usize,
    tool_calls: BTreeMap<usize, ToolCallInProgress>,
    namespace_map: BTreeMap<String, String>,
    reasoning_idx: Option<usize>,
    reasoning_item_id: Option<String>,
    finalized: bool,
}

#[derive(Debug, Clone)]
struct ToolCallInProgress {
    output_index: usize,
    call_id: String,
    name: String,
    arguments: String,
    item_added: bool,
    emitted_arguments_len: usize,
}

impl TranslatorState {
    fn new(
        model: String,
        stream_requested: bool,
        request_metadata: Value,
        namespace_map: BTreeMap<String, String>,
    ) -> Self {
        let now = unix_secs();
        Self {
            response_id: format!("resp_{}", now),
            model,
            created_at: now,
            stream_requested,
            request_metadata,
            seq_num: 0,
            full_content: String::new(),
            full_reasoning_content: String::new(),
            message_idx: None,
            item_id: None,
            next_idx: 0,
            tool_calls: BTreeMap::new(),
            namespace_map,
            reasoning_idx: None,
            reasoning_item_id: None,
            finalized: false,
        }
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

// ────────────────────────────────────────────────────────────────
// Request translation: codex /v1/responses → /chat/completions
// ────────────────────────────────────────────────────────────────

/// Translate a codex CLI `/v1/responses` request body into an OpenAI Chat
/// Completions body. The returned `TranslatorState` is consumed when the
/// upstream response comes back.
///
/// `model_after_rewrite` is the model the *upstream* sees — already passed
/// through `relay_model_map` / `relay_model_fallback` by `proxy.rs`.
pub fn translate_request(
    codex_body: &[u8],
    model_after_rewrite: &str,
) -> Result<(Vec<u8>, TranslatorState), TranslateError> {
    let mut data: Value = serde_json::from_slice(codex_body)
        .map_err(|e| TranslateError::InvalidJson(e.to_string()))?;

    // `previous_response_id` 在 chat_completions stateless 上游(MiMo/GLM/DeepSeek)
    // 下没有意义；我们靠 `emit_completed` 里 response.id="" 让 codex 自动回退
    // 到"每轮发完整 input"，所以即便 codex 带了这个字段也只需丢弃，不需要再 chain。
    // 见 emit_completed 内的详细说明。

    add_tool_search_output_tools(&mut data);

    // Extract metadata we need to surface in the synthesized streaming
    // `response.created` event later.
    let stream_requested = data.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut request_metadata = Map::new();
    for k in [
        "temperature",
        "top_p",
        "tool_choice",
        "tools",
        "store",
        "metadata",
    ] {
        if let Some(v) = data.get(k).cloned() {
            request_metadata.insert(k.to_string(), v);
        }
    }
    let namespace_map = build_namespace_map(&data);

    // Step 1: normalize → messages array (port of normalizer.py)
    normalize_request(&mut data);

    // Step 2: prepare /chat/completions payload (port of zai_provider._prepare_payload)
    let mut payload = prepare_payload(&data, model_after_rewrite);

    // Step 3: transform payload (developer→system, strip strict, web_search shape)
    transform_payload(&mut payload, model_after_rewrite);

    let bytes =
        serde_json::to_vec(&payload).map_err(|e| TranslateError::Serialize(e.to_string()))?;

    let model_for_state = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(model_after_rewrite)
        .to_string();
    let state = TranslatorState::new(
        model_for_state,
        stream_requested,
        Value::Object(request_metadata),
        namespace_map,
    );
    Ok((bytes, state))
}

fn build_namespace_map(data: &Value) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(tools) = data.get("tools").and_then(Value::as_array) else {
        return map;
    };
    for tool in tools {
        collect_namespace_tools(tool, None, &mut map);
    }
    map
}

fn collect_namespace_tools(
    tool: &Value,
    namespace: Option<&str>,
    map: &mut BTreeMap<String, String>,
) {
    let ttype = tool.get("type").and_then(Value::as_str).unwrap_or("");
    if ttype == "namespace" {
        let ns = tool.get("name").and_then(Value::as_str).or(namespace);
        if let Some(inner) = tool.get("tools").and_then(Value::as_array) {
            for nested in inner {
                collect_namespace_tools(nested, ns, map);
            }
        }
        return;
    }

    let Some(ns) = namespace else {
        return;
    };
    let name = tool
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| tool.pointer("/function/name").and_then(Value::as_str));
    if let Some(name) = name {
        if !name.is_empty() {
            map.insert(name.to_string(), ns.to_string());
        }
    }
}

fn attach_namespace(item: &mut Value, state: &TranslatorState, name: &str) {
    let Some(namespace) = state.namespace_map.get(name) else {
        return;
    };
    if let Some(obj) = item.as_object_mut() {
        obj.insert("namespace".to_string(), Value::String(namespace.clone()));
    }
}

fn add_tool_search_output_tools(data: &mut Value) {
    let discovered_tools = tool_search_output_tools(data.get("input"));
    if discovered_tools.is_empty() {
        return;
    }

    let Some(obj) = data.as_object_mut() else {
        return;
    };
    let tools = obj
        .entry("tools".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if !tools.is_array() {
        *tools = Value::Array(Vec::new());
    }
    let Some(tools_array) = tools.as_array_mut() else {
        return;
    };

    let mut known_names = BTreeSet::new();
    for tool in tools_array.iter() {
        collect_tool_names(tool, &mut known_names);
    }
    for tool in discovered_tools {
        let names = tool_names(&tool);
        let has_known_name = names.iter().any(|name| known_names.contains(name));
        if has_known_name {
            continue;
        }
        known_names.extend(names);
        tools_array.push(tool);
    }
}

fn tool_search_output_tools(input: Option<&Value>) -> Vec<Value> {
    let Some(Value::Array(items)) = input else {
        return Vec::new();
    };

    let mut valid_call_ids = BTreeSet::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) == Some("tool_search_call") {
            if let Some(call_id) = response_item_call_id(item) {
                valid_call_ids.insert(call_id.to_string());
            }
        }
    }
    if valid_call_ids.is_empty() {
        return Vec::new();
    }

    items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("tool_search_output"))
        .filter(|item| {
            response_item_call_id(item).is_some_and(|call_id| valid_call_ids.contains(call_id))
        })
        .filter_map(|item| item.get("tools").and_then(Value::as_array))
        .flat_map(|tools| tools.iter().cloned())
        .collect()
}

fn response_item_call_id(item: &Value) -> Option<&str> {
    item.get("call_id")
        .or_else(|| item.get("tool_call_id"))
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn tool_names(tool: &Value) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    collect_tool_names(tool, &mut names);
    names
}

fn collect_tool_names(tool: &Value, names: &mut BTreeSet<String>) {
    if let Some(name) = tool
        .get("name")
        .and_then(Value::as_str)
        .or_else(|| tool.pointer("/function/name").and_then(Value::as_str))
        .filter(|name| !name.trim().is_empty())
    {
        names.insert(name.to_string());
    }
    if let Some(nested) = tool.get("tools").and_then(Value::as_array) {
        for item in nested {
            collect_tool_names(item, names);
        }
    }
}

// ──── Normalizer (port of normalizer.py) ────

fn normalize_request(data: &mut Value) {
    let mut messages: Vec<Value> = Vec::new();

    // 1. instructions → system message
    if let Some(inst) = data.get("instructions") {
        let mut content = String::new();
        match inst {
            Value::String(s) => content.push_str(s),
            Value::Array(arr) => {
                for block in arr {
                    match block {
                        Value::String(s) => content.push_str(s),
                        Value::Object(obj) => {
                            if let Some(Value::String(t)) = obj.get("text") {
                                content.push_str(t);
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if !content.is_empty() {
            messages.push(json!({"role": "system", "content": content}));
        }
    }

    // 2. input → messages
    if let Some(input) = data.get("input").cloned() {
        let items: Vec<Value> = match input {
            Value::String(s) => vec![Value::String(s)],
            Value::Array(arr) => arr,
            _ => Vec::new(),
        };
        for item in items {
            match item {
                Value::String(s) => {
                    messages.push(json!({"role": "user", "content": s}));
                }
                Value::Object(_) => {
                    process_input_item(&item, &mut messages);
                }
                _ => {}
            }
        }
    }

    repair_tool_message_links(&mut messages);
    sanitize_assistant_messages(&mut messages);

    let obj = match data.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    obj.insert("messages".to_string(), Value::Array(messages));
    obj.entry("previous_response_id".to_string())
        .or_insert(Value::Null);
    obj.entry("store".to_string()).or_insert(Value::Bool(false));
    obj.entry("metadata".to_string())
        .or_insert(Value::Object(Map::new()));

    if let Some(tools) = obj.get("tools").cloned() {
        if let Some(arr) = tools.as_array() {
            obj.insert("tools".to_string(), Value::Array(normalize_tools(arr)));
        }
    }
}

fn process_input_item(item: &Value, messages: &mut Vec<Value>) {
    let item_type = item
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message");

    match item_type {
        "message" | "agentMessage" => process_message_item(item, messages),
        "reasoning" => process_reasoning_item(item, messages),
        "function_call" | "commandExecution" | "local_shell_call" | "fileChange"
        | "custom_tool_call" | "web_search_call" | "tool_search_call" => {
            process_tool_call(item, messages)
        }
        "function_call_output"
        | "commandExecutionOutput"
        | "fileChangeOutput"
        | "custom_tool_call_output"
        | "tool_search_output" => process_tool_output(item, messages),
        _ => {}
    }
}

fn ensure_last_assistant(messages: &mut Vec<Value>) -> &mut Value {
    let need_push = !matches!(messages.last(), Some(m) if m.get("role").and_then(Value::as_str) == Some("assistant"));
    if need_push {
        messages.push(json!({"role": "assistant", "content": Value::Null}));
    }
    messages.last_mut().expect("just pushed or matched")
}

fn process_message_item(item: &Value, messages: &mut Vec<Value>) {
    let mut role = item
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("user")
        .to_string();
    if role == "developer" {
        role = "system".to_string();
    }
    let content_raw = item.get("content");
    let mut content = String::new();
    let mut content_parts: Vec<Value> = Vec::new();
    let mut has_image_part = false;
    let mut reasoning_content = item
        .get("reasoning_content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(c) = content_raw {
        match c {
            Value::String(s) => content.push_str(s),
            Value::Array(arr) => {
                for part in arr {
                    match part {
                        Value::String(s) => content.push_str(s),
                        Value::Object(obj) => {
                            let ptype = obj.get("type").and_then(Value::as_str);
                            match ptype {
                                Some("input_text") | Some("text") | Some("output_text") => {
                                    if let Some(Value::String(t)) = obj.get("text") {
                                        content.push_str(t);
                                        if !t.is_empty() {
                                            content_parts.push(json!({
                                                "type": "text",
                                                "text": t,
                                            }));
                                        }
                                    }
                                }
                                Some("input_image") => {
                                    if let Some(image_part) = chat_image_part(obj) {
                                        has_image_part = true;
                                        content_parts.push(image_part);
                                    }
                                }
                                Some("reasoning_text") => {
                                    if let Some(Value::String(t)) = obj.get("text") {
                                        reasoning_content.push_str(t);
                                    }
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let chat_content = if has_image_part {
        if !content_parts
            .iter()
            .any(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        {
            content_parts.insert(
                0,
                json!({
                    "type": "text",
                    "text": " ",
                }),
            );
        }
        Value::Array(content_parts)
    } else {
        Value::String(content.clone())
    };
    if role == "assistant" || role == "model" {
        let amsg = ensure_last_assistant(messages);
        let amsg_obj = amsg.as_object_mut().expect("assistant is object");
        if !content.is_empty() {
            let prev = amsg_obj
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            amsg_obj.insert(
                "content".to_string(),
                Value::String(format!("{}{}", prev, content)),
            );
        }
        if !reasoning_content.is_empty() {
            let prev = amsg_obj
                .get("reasoning_content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            amsg_obj.insert(
                "reasoning_content".to_string(),
                Value::String(format!("{}{}", prev, reasoning_content)),
            );
        }
        if let Some(sig) = item.get("thought_signature").cloned() {
            amsg_obj.insert("thought_signature".to_string(), sig);
        }
    } else {
        messages.push(json!({"role": role, "content": chat_content}));
    }
}

fn chat_image_part(obj: &Map<String, Value>) -> Option<Value> {
    let image_url = obj.get("image_url").and_then(Value::as_str)?;
    let mut image_url_obj = Map::new();
    image_url_obj.insert("url".to_string(), Value::String(image_url.to_string()));
    if let Some(detail) = obj.get("detail").cloned() {
        image_url_obj.insert("detail".to_string(), detail);
    }
    Some(json!({
        "type": "image_url",
        "image_url": Value::Object(image_url_obj),
    }))
}

fn process_reasoning_item(item: &Value, messages: &mut Vec<Value>) {
    let mut content = String::new();
    if let Some(arr) = item.get("content").and_then(Value::as_array) {
        for cp in arr {
            match cp {
                Value::String(s) => content.push_str(s),
                Value::Object(obj) => {
                    if let Some(Value::String(t)) = obj.get("text") {
                        content.push_str(t);
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(arr) = item.get("summary").and_then(Value::as_array) {
        for cp in arr {
            match cp {
                Value::String(s) => content.push_str(s),
                Value::Object(obj) => {
                    if let Some(Value::String(t)) = obj.get("text") {
                        content.push_str(t);
                    }
                }
                _ => {}
            }
        }
    }
    if content.is_empty() {
        if let Some(s) = item.get("summary_text").and_then(Value::as_str) {
            content.push_str(s);
        }
    }
    if content.is_empty() {
        if let Some(s) = item.get("reasoning_content").and_then(Value::as_str) {
            content.push_str(s);
        }
    }
    // encrypted_content：流式 emit 时塞的完整 reasoning round-trip 回这里。
    // 是 MiMo thinking 模式"必须回传 reasoning_content"强校验的真正解 ——
    // codex 不会 mutate 这个字段，所以重新 pop 出来填到 chat messages 的
    // reasoning_content 上，多轮无损。
    if content.is_empty() {
        if let Some(s) = item.get("encrypted_content").and_then(Value::as_str) {
            content.push_str(s);
        }
    }
    if content.is_empty() {
        return;
    }
    let amsg = ensure_last_assistant(messages);
    let amsg_obj = amsg.as_object_mut().expect("assistant is object");
    let prev = amsg_obj
        .get("reasoning_content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    amsg_obj.insert(
        "reasoning_content".to_string(),
        Value::String(format!("{}{}", prev, content)),
    );
    if let Some(sig) = item.get("thought_signature").cloned() {
        amsg_obj.insert("thought_signature".to_string(), sig);
    }
}

fn process_tool_call(item: &Value, messages: &mut Vec<Value>) {
    let messages_len = messages.len();
    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .or_else(|| item.get("id").and_then(Value::as_str))
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("call_{}", messages_len));
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
    let mut name = item
        .get("name")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .unwrap_or_default();
    if name.is_empty() {
        name = match item_type {
            "commandExecution" => "run_shell_command".into(),
            "local_shell_call" => "local_shell_command".into(),
            "fileChange" => "write_file".into(),
            "web_search_call" => "web_search".into(),
            "tool_search_call" => "tool_search".into(),
            _ => String::new(),
        };
    }

    // Resolve arguments. Mirror Python ordering (which falls through several keys).
    let mut args_value: Value = item
        .get("arguments")
        .cloned()
        .or_else(|| item.get("input").cloned())
        .unwrap_or(Value::Object(Map::new()));
    let args_is_empty = is_empty_value(&args_value);
    if args_is_empty && item_type == "web_search_call" {
        if let Some(action) = item.get("action").cloned() {
            args_value = action;
        }
    }
    let args_is_empty = is_empty_value(&args_value);
    if args_is_empty {
        match item_type {
            "commandExecution" => {
                let cmd = item
                    .get("command")
                    .cloned()
                    .unwrap_or(Value::String("".into()));
                let cwd = item
                    .get("cwd")
                    .cloned()
                    .unwrap_or(Value::String(".".into()));
                args_value = json!({"command": cmd, "dir_path": cwd});
            }
            "local_shell_call" => {
                let action = item
                    .get("action")
                    .cloned()
                    .unwrap_or(Value::Object(Map::new()));
                let exec_data = action
                    .get("exec")
                    .cloned()
                    .unwrap_or(Value::Object(Map::new()));
                let command = exec_data
                    .get("command")
                    .cloned()
                    .unwrap_or(Value::Array(vec![]));
                let working_directory = exec_data.get("working_directory").cloned();
                args_value = json!({
                    "command": command,
                    "working_directory": working_directory,
                });
            }
            "fileChange" => {
                let path = item
                    .get("changes")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|c| c.get("path"))
                    .cloned()
                    .unwrap_or(Value::String("unknown".into()));
                args_value = json!({"file_path": path});
            }
            _ => {}
        }
    }

    let args_string = if args_value.is_string() {
        args_value.as_str().unwrap_or("").to_string()
    } else {
        serde_json::to_string(&args_value).unwrap_or_else(|_| "{}".into())
    };

    if name.is_empty() {
        return;
    }

    let amsg = ensure_last_assistant(messages);
    let amsg_obj = amsg.as_object_mut().expect("assistant is object");
    let tool_calls = amsg_obj
        .entry("tool_calls".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(arr) = tool_calls.as_array_mut() {
        arr.push(json!({
            "id": call_id,
            "type": "function",
            "function": {
                "name": name,
                "arguments": args_string,
            }
        }));
    }
    if let Some(sig) = item.get("thought_signature").cloned() {
        amsg_obj.insert("thought_signature".to_string(), sig);
    }
    if let Some(thought) = item.get("thought").and_then(Value::as_str) {
        let prev = amsg_obj
            .get("reasoning_content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        amsg_obj.insert(
            "reasoning_content".to_string(),
            Value::String(format!("{}{}", prev, thought)),
        );
    }
}

fn process_tool_output(item: &Value, messages: &mut Vec<Value>) {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .or_else(|| item.get("id").and_then(Value::as_str))
        .map(|s| s.to_string())
        .unwrap_or_default();
    let output_raw = item
        .get("output")
        .or_else(|| item.get("content"))
        .or_else(|| item.get("stdout"))
        .cloned()
        .unwrap_or(Value::String("".into()));
    let mut content = String::new();
    if item_type == "tool_search_output" {
        if let Some(tools) = item.get("tools").and_then(Value::as_array) {
            content = serde_json::to_string(&json!({ "tools": tools })).unwrap_or_default();
        }
    }
    match &output_raw {
        Value::String(s) => content.push_str(s),
        Value::Object(obj) => {
            if let Some(Value::String(s)) = obj.get("content") {
                content.push_str(s);
            }
            if content.is_empty() {
                if let Some(Value::Bool(false)) = obj.get("success") {
                    content.push_str("Error: Tool execution failed");
                }
            }
        }
        Value::Array(arr) => {
            for part in arr {
                match part {
                    Value::String(s) => content.push_str(s),
                    Value::Object(obj) => {
                        let ptype = obj.get("type").and_then(Value::as_str);
                        if matches!(ptype, Some("input_text") | Some("text")) {
                            if let Some(Value::String(t)) = obj.get("text") {
                                content.push_str(t);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    if content.is_empty() {
        if let Some(stderr) = item.get("stderr").and_then(Value::as_str) {
            content = format!("Error: {}", stderr);
        }
    }
    messages.push(json!({
        "role": "tool",
        "tool_call_id": call_id,
        "content": content,
    }));
}

fn repair_tool_message_links(messages: &mut Vec<Value>) {
    let mut repaired: Vec<Value> = Vec::with_capacity(messages.len());
    let mut pending: Vec<String> = Vec::new();

    for message in messages.drain(..) {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "tool" {
            let tool_call_id = message.get("tool_call_id").and_then(Value::as_str);
            let Some(tool_call_id) = tool_call_id else {
                continue;
            };
            if let Some(pos) = pending.iter().position(|id| id == tool_call_id) {
                pending.remove(pos);
                repaired.push(message);
            } else {
                eprintln!(
                    "[relay_translate] dropped orphan tool message: tool_call_id={}",
                    tool_call_id
                );
            }
            continue;
        }

        synthesize_missing_tool_outputs(&mut repaired, &mut pending);
        let next_pending = if role == "assistant" {
            assistant_tool_call_ids(&message)
        } else {
            Vec::new()
        };
        repaired.push(message);
        pending = next_pending;
    }

    synthesize_missing_tool_outputs(&mut repaired, &mut pending);
    *messages = repaired;
}

fn sanitize_assistant_messages(messages: &mut Vec<Value>) {
    let mut repaired: Vec<Value> = Vec::with_capacity(messages.len());
    for mut message in messages.drain(..) {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            repaired.push(message);
            continue;
        }

        let Some(obj) = message.as_object_mut() else {
            continue;
        };
        let valid_tool_calls = obj
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty());
        if !valid_tool_calls {
            obj.remove("tool_calls");
        }

        let has_content = obj.get("content").is_some_and(|content| match content {
            Value::Null => false,
            Value::String(_) => true,
            Value::Array(parts) => !parts.is_empty(),
            _ => true,
        });
        if valid_tool_calls || has_content {
            repaired.push(message);
            continue;
        }

        let has_reasoning = obj
            .get("reasoning_content")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty());
        let has_signature = obj.get("thought_signature").is_some();
        if has_reasoning || has_signature {
            obj.insert("content".to_string(), Value::String(String::new()));
            repaired.push(message);
        } else {
            eprintln!("[relay_translate] dropped empty assistant message before upstream request");
        }
    }
    *messages = repaired;
}

fn assistant_tool_call_ids(message: &Value) -> Vec<String> {
    message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .filter_map(|call| call.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn synthesize_missing_tool_outputs(messages: &mut Vec<Value>, pending: &mut Vec<String>) {
    for id in pending.drain(..) {
        eprintln!(
            "[relay_translate] synthesized missing tool output: tool_call_id={}",
            id
        );
        messages.push(json!({
            "role": "tool",
            "tool_call_id": id,
            "content": "[tool output missing - no function_call_output was provided for this call_id]",
        }));
    }
}

fn is_empty_value(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Object(m) => m.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

fn normalize_tools(tools: &[Value]) -> Vec<Value> {
    let mut out = Vec::with_capacity(tools.len());
    for t in tools {
        let ttype = t.get("type").and_then(Value::as_str);
        let has_function = t.get("function").is_some();
        if ttype == Some("function") && !has_function {
            // Wrap top-level function tools into {type:function, function:{...}}.
            out.push(json!({
                "type": "function",
                "function": {
                    "name": t.get("name").cloned().unwrap_or(Value::Null),
                    "description": t.get("description").cloned().unwrap_or(Value::Null),
                    "parameters": t.get("parameters").cloned().unwrap_or(Value::Null),
                    "strict": t.get("strict").and_then(Value::as_bool).unwrap_or(false),
                }
            }));
        } else {
            out.push(t.clone());
        }
    }
    out
}

// ──── Payload preparation (port of zai_provider) ────

fn prepare_payload(data: &Value, model: &str) -> Value {
    let mut payload = Map::new();
    payload.insert("model".to_string(), Value::String(model.to_string()));
    payload.insert(
        "messages".to_string(),
        data.get("messages")
            .cloned()
            .unwrap_or(Value::Array(vec![])),
    );
    payload.insert(
        "stream".to_string(),
        Value::Bool(data.get("stream").and_then(Value::as_bool).unwrap_or(false)),
    );
    for k in [
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "temperature",
        "top_p",
        "max_tokens",
    ] {
        if let Some(v) = data.get(k).cloned() {
            payload.insert(k.to_string(), v);
        }
    }
    Value::Object(payload)
}

fn transform_payload(payload: &mut Value, model_after_rewrite: &str) {
    let obj = match payload.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    let is_mimo = is_mimo_model(model_after_rewrite);
    let is_glm = is_glm_model(model_after_rewrite);
    let is_deepseek = is_deepseek_model(model_after_rewrite);

    // Fix roles: developer → system
    if let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) {
        for m in messages {
            if let Some(mo) = m.as_object_mut() {
                if mo.get("role").and_then(Value::as_str) == Some("developer") {
                    mo.insert("role".to_string(), Value::String("system".into()));
                }
            }
        }
    }

    // 旧版本曾在这里做 "MiMo 历史修剪 workaround"：drop 掉所有 reasoning_content=""
    // 的 assistant + 后续 tool 消息，绕过 MiMo thinking 模式 "char-0 / must be
    // passed back" 强校验。现在 encrypted_content round-trip 是真正解 —— emit
    // 的 reasoning item 带完整 reasoning，codex 下一轮回传时 process_reasoning_item
    // 从 encrypted_content 读出来填回 chat messages 的 reasoning_content，多轮
    // 无损，不再需要丢历史。

    // Transform tools: recurse into `namespace`, normalize `local_shell` /
    // `custom` into plain `function`, reshape `web_search` for GLM, drop
    // server-side-only types (image_generation / code_interpreter / 等).
    if let Some(tools) = obj.get_mut("tools") {
        relay_tools::transform_tools(tools, RelayToolContext::new(is_glm, model_after_rewrite));
    }

    if is_mimo {
        apply_mimo_quirks(obj, model_after_rewrite);
    }
    if is_deepseek {
        apply_deepseek_quirks(obj);
    }
    if is_mimo || is_deepseek {
        backfill_missing_reasoning_content(obj);
    }
}

const MIXED_MODE_REASONING_PLACEHOLDER: &str = "(this turn ran without thinking mode)";

fn backfill_missing_reasoning_content(obj: &mut Map<String, Value>) {
    let thinking_enabled = obj
        .get("thinking")
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str)
        .map(|value| value != "disabled")
        .unwrap_or(false);
    if !thinking_enabled {
        return;
    }

    let Some(messages) = obj.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for message in messages {
        let Some(message_obj) = message.as_object_mut() else {
            continue;
        };
        if message_obj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let has_reasoning = message_obj
            .get("reasoning_content")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty());
        if !has_reasoning {
            message_obj.insert(
                "reasoning_content".to_string(),
                Value::String(MIXED_MODE_REASONING_PLACEHOLDER.to_string()),
            );
        }
    }
}

fn is_mimo_model(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("mimo-")
}

fn is_glm_model(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("glm-")
}

fn is_deepseek_model(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("deepseek-")
}

fn apply_mimo_quirks(obj: &mut Map<String, Value>, model: &str) {
    if obj
        .get("tool_choice")
        .is_some_and(|value| value.as_str() != Some("auto"))
    {
        obj.remove("tool_choice");
    }

    if let Some(max_tokens) = obj.remove("max_tokens") {
        obj.entry("max_completion_tokens".to_string())
            .or_insert(max_tokens);
    }

    let model = model.to_ascii_lowercase();
    if model != "mimo-v2-flash" && !obj.contains_key("thinking") {
        obj.insert(
            "thinking".to_string(),
            json!({
                "type": "enabled"
            }),
        );
    }
    if model != "mimo-v2-flash" {
        obj.insert("parallel_tool_calls".to_string(), Value::Bool(true));
    }
    if matches!(model.as_str(), "mimo-v2.5-pro" | "mimo-v2.5")
        && obj
            .get("thinking")
            .and_then(|value| value.get("type"))
            .and_then(Value::as_str)
            == Some("enabled")
    {
        obj.remove("temperature");
    }
}

fn apply_deepseek_quirks(obj: &mut Map<String, Value>) {
    relay_tools::normalize_deepseek_tool_choice_in_payload(obj);
    obj.entry("thinking".to_string())
        .or_insert_with(|| json!({ "type": "enabled" }));
    obj.entry("reasoning_effort".to_string())
        .or_insert_with(|| Value::String("high".to_string()));
    obj.entry("response_format".to_string())
        .or_insert_with(|| json!({ "type": "text" }));
}

// ────────────────────────────────────────────────────────────────
// Streaming response translation (port of zai_stream.py)
// ────────────────────────────────────────────────────────────────

/// Emit the synthetic `response.created` event. Call once before forwarding
/// any upstream chunks downstream.
pub fn emit_created(state: &TranslatorState) -> Vec<u8> {
    let response_obj = build_response_skeleton(state, "in_progress", Value::Array(vec![]));
    let mut s = state.clone();
    encode_event(
        &mut s,
        "response.created",
        json!({"response": response_obj}),
    )
}

fn build_response_skeleton(state: &TranslatorState, status: &str, output: Value) -> Value {
    let md = state
        .request_metadata
        .as_object()
        .cloned()
        .unwrap_or_default();
    let temperature = md.get("temperature").cloned().unwrap_or(json!(1.0));
    let top_p = md.get("top_p").cloned().unwrap_or(json!(1.0));
    let tool_choice = md.get("tool_choice").cloned().unwrap_or(json!("auto"));
    let tools = md.get("tools").cloned().unwrap_or(json!([]));
    let store = md.get("store").cloned().unwrap_or(json!(true));
    let metadata = md.get("metadata").cloned().unwrap_or(json!({}));
    json!({
        "id": state.response_id,
        "object": "response",
        "created_at": state.created_at,
        "model": state.model,
        "status": status,
        "temperature": temperature,
        "top_p": top_p,
        "tool_choice": tool_choice,
        "tools": tools,
        "parallel_tool_calls": true,
        "store": store,
        "metadata": metadata,
        "output": output,
    })
}

/// Encode one Codex-Responses-shape SSE event from `(evt_type, data_obj)`.
/// Side-effect: bumps `seq_num`.
fn encode_event(state: &mut TranslatorState, evt_type: &str, data: Value) -> Vec<u8> {
    state.seq_num = state.seq_num.saturating_add(1);
    let mut envelope = Map::new();
    envelope.insert(
        "id".to_string(),
        Value::String(format!("evt_{}_{}", unix_ms(), state.seq_num)),
    );
    envelope.insert("object".to_string(), Value::String("response.event".into()));
    envelope.insert("type".to_string(), Value::String(evt_type.to_string()));
    envelope.insert("created_at".to_string(), json!(unix_secs()));
    envelope.insert("sequence_number".to_string(), json!(state.seq_num));
    if let Some(extra) = data.as_object() {
        for (k, v) in extra {
            envelope.insert(k.clone(), v.clone());
        }
    }
    let body = serde_json::to_vec(&Value::Object(envelope)).unwrap_or_default();
    let mut out: Vec<u8> = Vec::with_capacity(body.len() + 64);
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(evt_type.as_bytes());
    out.extend_from_slice(b"\ndata: ");
    out.extend_from_slice(&body);
    out.extend_from_slice(b"\n\n");
    out
}

/// Process one upstream `/chat/completions` SSE payload (the bytes after
/// `data: ` and before the blank line, not including the prefix).
///
/// Returns 0..N fully-encoded `event: …\ndata: …\n\n` byte chunks ready to
/// forward downstream.
pub fn handle_chunk(state: &mut TranslatorState, chunk: &[u8]) -> Vec<Vec<u8>> {
    if state.finalized {
        return Vec::new();
    }
    let mut out: Vec<Vec<u8>> = Vec::new();
    let trimmed = trim_ascii(chunk);
    if trimmed.is_empty() {
        return out;
    }
    // Tolerate a stray `data: ` prefix in case caller didn't strip it.
    let payload = trimmed.strip_prefix(b"data: ").unwrap_or(trimmed);
    if payload == b"[DONE]" {
        return out;
    }
    let data: Value = match serde_json::from_slice(payload) {
        Ok(v) => v,
        Err(_) => return out,
    };

    let choices = match data.get("choices").and_then(Value::as_array) {
        Some(c) if !c.is_empty() => c,
        _ => return out,
    };
    let choice = &choices[0];
    let delta = match choice.get("delta") {
        Some(d) if d.is_object() => d.clone(),
        _ => return out,
    };

    // 1) Tool calls (incremental)
    if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
        let alias_shell = relay_tools::response_shell_alias_enabled(&state.request_metadata);
        for tc_delta in tcs {
            let idx = tc_delta.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;

            if !state.tool_calls.contains_key(&idx) {
                let output_idx = state.next_idx;
                state.next_idx += 1;
                let initial_name = tc_delta
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let call_id = tc_delta
                    .get("id")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| format!("call_{}_{}", unix_ms(), output_idx));
                state.tool_calls.insert(
                    idx,
                    ToolCallInProgress {
                        output_index: output_idx,
                        call_id: call_id.clone(),
                        name: initial_name.clone(),
                        arguments: String::new(),
                        item_added: false,
                        emitted_arguments_len: 0,
                    },
                );
            }

            let mut item_added_event: Option<(usize, String, String)> = None;
            let mut arguments_delta_event: Option<(usize, String, String, String)> = None;
            {
                let tc = state.tool_calls.get_mut(&idx).expect("just inserted");
                if let Some(fn_delta) = tc_delta.get("function") {
                    if let Some(name_part) = fn_delta.get("name").and_then(Value::as_str) {
                        if tc.name.is_empty() || name_part != tc.name {
                            tc.name.push_str(name_part);
                        }
                        if alias_shell && tc.name == "shell" {
                            tc.name = "shell_command".to_string();
                        }
                    }
                    if let Some(args_part) = fn_delta.get("arguments") {
                        let appended = match args_part {
                            Value::String(s) => s.clone(),
                            other => serde_json::to_string(other).unwrap_or_default(),
                        };
                        if !appended.is_empty() {
                            tc.arguments.push_str(&appended);
                        }
                    }
                }

                if !tc.item_added && !tc.name.is_empty() {
                    tc.item_added = true;
                    item_added_event = Some((tc.output_index, tc.call_id.clone(), tc.name.clone()));
                }

                if tc.item_added && tc.emitted_arguments_len < tc.arguments.len() {
                    let delta = tc.arguments[tc.emitted_arguments_len..].to_string();
                    tc.emitted_arguments_len = tc.arguments.len();
                    if !delta.is_empty() {
                        arguments_delta_event =
                            Some((tc.output_index, tc.call_id.clone(), tc.name.clone(), delta));
                    }
                }
            }

            if let Some((output_idx, call_id, name)) = item_added_event {
                let mut item_view = relay_tools::response_tool_started_item(
                    &state.request_metadata,
                    Value::String(call_id),
                    &name,
                );
                if let Some(response_name) =
                    relay_tools::response_tool_name(&item_view).map(str::to_string)
                {
                    attach_namespace(&mut item_view, state, &response_name);
                }
                out.push(encode_event(
                    state,
                    "response.output_item.added",
                    json!({
                        "response_id": state.response_id,
                        "output_index": output_idx,
                        "item": item_view,
                    }),
                ));
            }

            if let Some((output_idx, call_id, name, delta)) = arguments_delta_event {
                let item_view = relay_tools::response_tool_started_item(
                    &state.request_metadata,
                    Value::String(call_id.clone()),
                    &name,
                );
                if relay_tools::is_function_argument_stream_item(&item_view) {
                    // Emit incremental delta after the tool item has a concrete name.
                    // Some upstreams split id/name/arguments across chunks; sending an
                    // empty-name output item first can make Codex drop the tool turn.
                    out.push(encode_event(
                        state,
                        "response.function_call_arguments.delta",
                        json!({
                            "response_id": state.response_id,
                            "item_id": call_id,
                            "output_index": output_idx,
                            "delta": delta,
                        }),
                    ));
                }
            }
        }
    }

    // 2) Reasoning content for GLM streams
    if let Some(rc) = delta.get("reasoning_content").and_then(Value::as_str) {
        if !rc.is_empty() {
            state.full_reasoning_content.push_str(rc);
            if state.reasoning_idx.is_none() {
                let idx = state.next_idx;
                state.next_idx += 1;
                let item_id = format!("rs_{}_{}", unix_ms(), idx);
                state.reasoning_idx = Some(idx);
                state.reasoning_item_id = Some(item_id.clone());
                let item_view = json!({
                    "id": item_id,
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": ""}],
                });
                out.push(encode_event(
                    state,
                    "response.output_item.added",
                    json!({
                        "response_id": state.response_id,
                        "output_index": idx,
                        "item": item_view,
                    }),
                ));
                out.push(encode_event(
                    state,
                    "response.reasoning_summary_part.added",
                    json!({
                        "response_id": state.response_id,
                        "item_id": item_id,
                        "output_index": idx,
                        "summary_index": 0,
                        "part": {"type": "summary_text", "text": ""},
                    }),
                ));
            }
            let idx = state.reasoning_idx.expect("just set");
            let item_id = state
                .reasoning_item_id
                .clone()
                .unwrap_or_else(|| format!("rs_{}", unix_ms()));
            out.push(encode_event(
                state,
                "response.reasoning_summary_text.delta",
                json!({
                    "response_id": state.response_id,
                    "item_id": item_id,
                    "output_index": idx,
                    "summary_index": 0,
                    "delta": rc,
                }),
            ));
        }
    }

    // 3) Content (plain assistant text)
    if let Some(content) = delta.get("content").and_then(Value::as_str) {
        if !content.is_empty() {
            state.full_content.push_str(content);
            if state.message_idx.is_none() {
                let idx = state.next_idx;
                state.next_idx += 1;
                let item_id = format!("msg_{}_{}", unix_ms(), idx);
                state.message_idx = Some(idx);
                state.item_id = Some(item_id.clone());
                let message_view = json!({
                    "id": item_id,
                    "type": "message",
                    "role": "assistant",
                    "status": "in_progress",
                    "content": [{"type": "output_text", "text": ""}],
                });
                out.push(encode_event(
                    state,
                    "response.output_item.added",
                    json!({
                        "response_id": state.response_id,
                        "output_index": idx,
                        "item": message_view,
                    }),
                ));
                out.push(encode_event(
                    state,
                    "response.content_part.added",
                    json!({
                        "response_id": state.response_id,
                        "item_id": item_id,
                        "output_index": idx,
                        "content_index": 0,
                        "part": {"type": "output_text", "text": "", "annotations": []},
                    }),
                ));
            }
            let idx = state.message_idx.expect("just set");
            let item_id = state
                .item_id
                .clone()
                .unwrap_or_else(|| format!("msg_{}", unix_ms()));
            out.push(encode_event(
                state,
                "response.output_text.delta",
                json!({
                    "response_id": state.response_id,
                    "item_id": item_id,
                    "output_index": idx,
                    "content_index": 0,
                    "delta": content,
                }),
            ));
        }
    }

    out
}

fn trim_ascii(b: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = b.len();
    while start < end
        && (b[start] == b' ' || b[start] == b'\t' || b[start] == b'\r' || b[start] == b'\n')
    {
        start += 1;
    }
    while end > start
        && (b[end - 1] == b' ' || b[end - 1] == b'\t' || b[end - 1] == b'\r' || b[end - 1] == b'\n')
    {
        end -= 1;
    }
    &b[start..end]
}

/// Emit terminator events: `response.output_item.done` per opened item, then
/// `response.completed`.
pub fn emit_completed(state: &mut TranslatorState) -> Vec<u8> {
    if state.finalized {
        return Vec::new();
    }
    state.finalized = true;
    let mut out: Vec<u8> = Vec::new();
    let final_output = collect_final_output(state);

    // Per Python, items are closed in order of their output_index.
    let mut closing: Vec<(usize, Value)> = Vec::new();
    if let Some(idx) = state.message_idx {
        let item_id = state
            .item_id
            .clone()
            .unwrap_or_else(|| format!("msg_{}", unix_ms()));
        out.extend(encode_event(
            state,
            "response.output_text.done",
            json!({
                "response_id": state.response_id,
                "item_id": item_id,
                "output_index": idx,
                "content_index": 0,
                "text": state.full_content.clone(),
            }),
        ));
        out.extend(encode_event(
            state,
            "response.content_part.done",
            json!({
                "response_id": state.response_id,
                "item_id": item_id,
                "output_index": idx,
                "content_index": 0,
                "part": {"type": "output_text", "text": state.full_content.clone(), "annotations": []},
            }),
        ));
        closing.push((
            idx,
            json!({
                "id": item_id,
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": state.full_content.clone()}],
            }),
        ));
    }
    if let Some(idx) = state.reasoning_idx {
        let item_id = state
            .reasoning_item_id
            .clone()
            .unwrap_or_else(|| format!("rs_{}", unix_ms()));
        out.extend(encode_event(
            state,
            "response.reasoning_summary_text.done",
            json!({
                "response_id": state.response_id,
                "item_id": item_id,
                "output_index": idx,
                "summary_index": 0,
                "text": state.full_reasoning_content.clone(),
            }),
        ));
        out.extend(encode_event(
            state,
            "response.reasoning_summary_part.done",
            json!({
                "response_id": state.response_id,
                "item_id": item_id,
                "output_index": idx,
                "summary_index": 0,
                "part": {"type": "summary_text", "text": state.full_reasoning_content.clone()},
            }),
        ));
        // encrypted_content：把完整 reasoning 塞到 codex 会原样保留并下轮回传
        // 的这个字段里。codex 在下一轮把整段历史送回我们 input 时，reasoning item
        // 仍然带着 encrypted_content；process_reasoning_item 从中读出来填回
        // chat messages 的 reasoning_content 字段 —— MiMo 的"必须回传
        // reasoning_content"强校验直接通过，不再需要丢历史 workaround。
        closing.push((
            idx,
            json!({
                "id": item_id,
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": state.full_reasoning_content.clone()}],
                "encrypted_content": state.full_reasoning_content.clone(),
            }),
        ));
    }
    for tc in state.tool_calls.values() {
        let mut item = relay_tools::response_tool_item(
            &state.request_metadata,
            Value::String(tc.call_id.clone()),
            &tc.name,
            &tc.arguments,
        );
        if let Some(response_name) = relay_tools::response_tool_name(&item).map(str::to_string) {
            attach_namespace(&mut item, state, &response_name);
        }
        closing.push((tc.output_index, item));
    }
    closing.sort_by_key(|(idx, _)| *idx);

    for (idx, item) in closing {
        if let Some(arguments) = relay_tools::response_tool_arguments(&item) {
            let item_id = item
                .get("id")
                .cloned()
                .unwrap_or_else(|| Value::String(format!("fc_{}", unix_ms())));
            out.extend(encode_event(
                state,
                "response.function_call_arguments.done",
                json!({
                    "response_id": state.response_id,
                    "item_id": item_id,
                    "output_index": idx,
                    "arguments": arguments,
                }),
            ));
        }
        out.extend(encode_event(
            state,
            "response.output_item.done",
            json!({
                "response_id": state.response_id,
                "output_index": idx,
                "item": item,
            }),
        ));
    }

    let mut response_obj = build_response_skeleton(state, "completed", final_output);
    if let Some(o) = response_obj.as_object_mut() {
        o.insert("completed_at".to_string(), json!(unix_secs()));
        o.insert(
            "usage".to_string(),
            json!({
                "input_tokens": 0,
                "output_tokens": 0,
                "total_tokens": 0,
            }),
        );
        // 故意把 response.id 设成空串：codex 0.130 WS 客户端
        // (codex-rs/core/src/client.rs:1053) 看到 last_response.response_id.is_empty()
        // 会放弃 `previous_response_id + 增量 input` 优化，下一轮自动回退发
        // 完整 input。chat_completions 上游(MiMo/GLM/DeepSeek)本来就 stateless，
        // 没有 prev-response 状态可以 chain，于是这个降级是免费的胜利。
        o.insert("id".to_string(), Value::String(String::new()));
    }
    out.extend(encode_event(
        state,
        "response.completed",
        json!({"response": response_obj}),
    ));
    out
}

fn collect_final_output(state: &TranslatorState) -> Value {
    let mut closing: Vec<(usize, Value)> = Vec::new();
    if let Some(idx) = state.message_idx {
        let item_id = state
            .item_id
            .clone()
            .unwrap_or_else(|| format!("msg_{}", unix_ms()));
        closing.push((
            idx,
            json!({
                "id": item_id,
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": state.full_content.clone()}],
            }),
        ));
    }
    if let Some(idx) = state.reasoning_idx {
        let item_id = state
            .reasoning_item_id
            .clone()
            .unwrap_or_else(|| format!("rs_{}", unix_ms()));
        // collect_final_output 进的是 response.completed.response.output；
        // 与 emit_completed 的 response.output_item.done 一致，都带 encrypted_content。
        closing.push((
            idx,
            json!({
                "id": item_id,
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": state.full_reasoning_content.clone()}],
                "encrypted_content": state.full_reasoning_content.clone(),
            }),
        ));
    }
    for tc in state.tool_calls.values() {
        let mut item = relay_tools::response_tool_item(
            &state.request_metadata,
            Value::String(tc.call_id.clone()),
            &tc.name,
            &tc.arguments,
        );
        if let Some(response_name) = relay_tools::response_tool_name(&item).map(str::to_string) {
            attach_namespace(&mut item, state, &response_name);
        }
        closing.push((tc.output_index, item));
    }
    closing.sort_by_key(|(idx, _)| *idx);
    Value::Array(closing.into_iter().map(|(_, v)| v).collect())
}

// ────────────────────────────────────────────────────────────────
// Sync (non-stream) response translation
// ────────────────────────────────────────────────────────────────

/// Translate a non-stream `/chat/completions` response body into a
/// Responses-shape JSON. Mirrors `_write_mapped_response` in the Python ref.
pub fn translate_sync_response(
    state: &TranslatorState,
    chat_body: &[u8],
) -> Result<Vec<u8>, TranslateError> {
    let z_data: Value = serde_json::from_slice(chat_body)
        .map_err(|e| TranslateError::InvalidJson(e.to_string()))?;
    let choice = z_data
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let message = choice
        .get("message")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let usage = z_data
        .get("usage")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));

    let mut output_items: Vec<Value> = Vec::new();
    if let Some(tcs) = message.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            let id = tc.get("id").cloned().unwrap_or(Value::Null);
            let fn_obj = tc
                .get("function")
                .cloned()
                .unwrap_or(Value::Object(Map::new()));
            let name = fn_obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let raw_args = fn_obj.get("arguments").cloned().unwrap_or(Value::Null);
            let args_string = match raw_args {
                Value::String(s) => s,
                other => serde_json::to_string(&other).unwrap_or_default(),
            };
            let mut item =
                relay_tools::response_tool_item(&state.request_metadata, id, name, &args_string);
            if let Some(response_name) = relay_tools::response_tool_name(&item).map(str::to_string)
            {
                attach_namespace(&mut item, state, &response_name);
            }
            output_items.push(item);
        }
    }
    if let Some(content) = message.get("content").and_then(Value::as_str) {
        if !content.is_empty() {
            output_items.push(json!({
                "id": format!("msg_{}", unix_ms()),
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": content, "annotations": []}],
            }));
        }
    }
    if let Some(reasoning_content) = message.get("reasoning_content").and_then(Value::as_str) {
        if !reasoning_content.is_empty() {
            output_items.push(json!({
                "id": format!("rs_{}", unix_ms()),
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": reasoning_content}],
                "encrypted_content": reasoning_content,
                "status": "completed",
            }));
        }
    }

    let mut prompt_tokens = 0u64;
    let mut completion_tokens = 0u64;
    let mut total_tokens = 0u64;
    if let Some(o) = usage.as_object() {
        prompt_tokens = o.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
        completion_tokens = o
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        total_tokens = o.get("total_tokens").and_then(Value::as_u64).unwrap_or(0);
    }

    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("stop");
    let status = if finish_reason == "length" {
        "incomplete"
    } else {
        "completed"
    };
    let mut resp_obj = build_response_skeleton(state, status, Value::Array(output_items));
    if let Some(o) = resp_obj.as_object_mut() {
        o.insert(
            "id".to_string(),
            Value::String(format!(
                "resp_{}",
                z_data
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or(&state.response_id)
            )),
        );
        o.insert(
            "created_at".to_string(),
            z_data
                .get("created")
                .cloned()
                .unwrap_or(json!(state.created_at)),
        );
        o.insert(
            "model".to_string(),
            z_data
                .get("model")
                .cloned()
                .unwrap_or(Value::String(state.model.clone())),
        );
        o.insert(
            "usage".to_string(),
            json!({
                "input_tokens": prompt_tokens,
                "output_tokens": completion_tokens,
                "total_tokens": total_tokens,
            }),
        );
        o.insert(
            "incomplete_details".to_string(),
            if finish_reason == "length" {
                json!({"reason": "max_output_tokens"})
            } else {
                Value::Null
            },
        );
        o.insert("error".to_string(), Value::Null);
        o.insert("truncation".to_string(), Value::String("disabled".into()));
        o.insert("text".to_string(), json!({"format": {"type": "text"}}));
    }
    serde_json::to_vec(&resp_obj).map_err(|e| TranslateError::Serialize(e.to_string()))
}

// ────────────────────────────────────────────────────────────────
// SSE-line splitter (chat/completions style)
// ────────────────────────────────────────────────────────────────

/// Buffer for accumulating partial SSE chunks. /chat/completions emits
/// `data: {…}\n\n`-framed events; we slice them out one at a time and yield
/// the JSON payload bytes (without the `data: ` prefix) to `handle_chunk`.
#[derive(Default, Debug)]
pub struct ChatSseBuffer {
    buf: Vec<u8>,
}

#[derive(Debug)]
pub enum ChatSseEvent {
    /// JSON payload from a `data: {…}` line.
    Data(Vec<u8>),
    /// `[DONE]` sentinel.
    Done,
}

impl ChatSseBuffer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Yield events available right now. Returns empty Vec when the buffer
    /// has no complete event yet.
    pub fn drain_events(&mut self) -> Vec<ChatSseEvent> {
        let mut out = Vec::new();
        loop {
            // Look for the next \n\n (or \r\n\r\n) frame end.
            let mut end_idx = None;
            let mut frame_skip = 2;
            for i in 0..self.buf.len().saturating_sub(1) {
                if self.buf[i] == b'\n' && self.buf[i + 1] == b'\n' {
                    end_idx = Some(i);
                    frame_skip = 2;
                    break;
                }
                if i + 3 < self.buf.len()
                    && self.buf[i] == b'\r'
                    && self.buf[i + 1] == b'\n'
                    && self.buf[i + 2] == b'\r'
                    && self.buf[i + 3] == b'\n'
                {
                    end_idx = Some(i);
                    frame_skip = 4;
                    break;
                }
            }
            let Some(end) = end_idx else { break };
            let frame = self.buf[..end].to_vec();
            self.buf.drain(..end + frame_skip);
            for line in frame.split(|b| *b == b'\n') {
                let line = strip_cr(line);
                if line.is_empty() {
                    continue;
                }
                if let Some(rest) = line.strip_prefix(b"data: ") {
                    if rest == b"[DONE]" {
                        out.push(ChatSseEvent::Done);
                    } else {
                        out.push(ChatSseEvent::Data(rest.to_vec()));
                    }
                } else if let Some(rest) = line.strip_prefix(b"data:") {
                    // tolerate "data:foo" without space
                    if rest == b"[DONE]" {
                        out.push(ChatSseEvent::Done);
                    } else {
                        out.push(ChatSseEvent::Data(rest.to_vec()));
                    }
                }
                // Other line types (id:, event:, retry:, comments) are ignored —
                // /chat/completions only uses `data:`.
            }
        }
        out
    }
}

fn strip_cr(b: &[u8]) -> &[u8] {
    if let Some(last) = b.last() {
        if *last == b'\r' {
            return &b[..b.len() - 1];
        }
    }
    b
}

// ────────────────────────────────────────────────────────────────
// Models endpoint: synthetic minimal /v1/models response
// ────────────────────────────────────────────────────────────────

/// Small `{data:[{id, object:"model"}], object:"list"}` body to short-circuit
/// `GET /v1/models` when the upstream is `/chat/completions`-only.
pub fn synthetic_models_response(default_model: &str) -> Vec<u8> {
    let body = json!({
        "object": "list",
        "data": [
            {"id": default_model, "object": "model"},
        ],
    });
    serde_json::to_vec(&body).unwrap_or_else(|_| b"{\"object\":\"list\",\"data\":[]}".to_vec())
}

// ────────────────────────────────────────────────────────────────
// Tests
// ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(b: &[u8]) -> Value {
        serde_json::from_slice(b).expect("translator output must be JSON")
    }

    #[test]
    fn simple_text_request_translation() {
        let codex = json!({
            "model": "gpt-5",
            "instructions": "sys",
            "input": "hi",
            "stream": false,
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let v = parse(&body);
        assert_eq!(v["model"], "glm-5.1");
        assert_eq!(v["stream"], false);
        let messages = v["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "sys");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "hi");
    }

    #[test]
    fn input_image_request_translation_preserves_image_url_parts() {
        let image_url = "data:image/png;base64,iVBORw0KGgo=";
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "describe this image"},
                        {"type": "input_image", "image_url": image_url, "detail": "high"}
                    ]
                }
            ],
            "stream": false,
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "mimo-v2.5").unwrap();
        let v = parse(&body);
        let content = v["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "describe this image");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], image_url);
        assert_eq!(content[1]["image_url"]["detail"], "high");
    }

    #[test]
    fn image_only_message_gets_text_part_for_chat_compatibility() {
        let image_url = "data:image/png;base64,iVBORw0KGgo=";
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_image", "image_url": image_url}
                    ]
                }
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "mimo-v2.5").unwrap();
        let v = parse(&body);
        let content = v["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], " ");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], image_url);
    }

    #[test]
    fn tool_call_round_trip() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "c1",
                    "name": "lookup",
                    "arguments": {"q": "hello"},
                },
                {
                    "type": "function_call_output",
                    "call_id": "c1",
                    "output": "world",
                },
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let v = parse(&body);
        let messages = v["messages"].as_array().unwrap();
        // Expect: assistant{tool_calls:[lookup]}, tool{tool_call_id:c1, content:world}
        assert_eq!(messages[0]["role"], "assistant");
        let tool_calls = messages[0]["tool_calls"].as_array().unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0]["id"], "c1");
        assert_eq!(tool_calls[0]["type"], "function");
        assert_eq!(tool_calls[0]["function"]["name"], "lookup");
        // arguments must be a JSON-encoded string (not nested object)
        assert!(tool_calls[0]["function"]["arguments"].is_string());
        let args = tool_calls[0]["function"]["arguments"].as_str().unwrap();
        assert!(args.contains("\"q\""));
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "c1");
        assert_eq!(messages[1]["content"], "world");
    }

    #[test]
    fn consecutive_function_calls_coalesce() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "function_call",
                    "call_id": "c1",
                    "name": "a",
                    "arguments": {"x": 1},
                },
                {
                    "type": "function_call",
                    "call_id": "c2",
                    "name": "b",
                    "arguments": {"y": 2},
                },
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let v = parse(&body);
        let messages = v["messages"].as_array().unwrap();
        assert_eq!(
            messages.len(),
            3,
            "two consecutive calls collapse into one assistant msg and get placeholder outputs"
        );
        let tool_calls = messages[0]["tool_calls"].as_array().unwrap();
        assert_eq!(tool_calls.len(), 2);
        assert_eq!(tool_calls[0]["function"]["name"], "a");
        assert_eq!(tool_calls[1]["function"]["name"], "b");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "c1");
        assert_eq!(messages[2]["role"], "tool");
        assert_eq!(messages[2]["tool_call_id"], "c2");
    }

    #[test]
    fn orphan_tool_output_is_dropped() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "I will run it."}]},
                {"type": "function_call_output", "call_id": "call_missing", "output": "unsupported call: "}
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let v = parse(&body);
        let messages = v["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "assistant");
        assert!(
            messages
                .iter()
                .all(|m| m.get("role").and_then(Value::as_str) != Some("tool")),
            "orphan tool messages must not be sent upstream"
        );
    }

    #[test]
    fn missing_tool_output_is_synthesized_before_next_message() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {"type": "function_call", "call_id": "call_a", "name": "lookup", "arguments": "{}"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]}
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let v = parse(&body);
        let messages = v["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(messages[1]["tool_call_id"], "call_a");
        assert_eq!(messages[2]["role"], "user");
    }

    #[test]
    fn developer_role_remapped_to_system() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "message",
                    "role": "developer",
                    "content": "be terse",
                },
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let v = parse(&body);
        let messages = v["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "be terse");
    }

    #[test]
    fn empty_assistant_history_is_dropped_before_chat_request() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": []
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "continue"
                }
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let v = parse(&body);
        let messages = v["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "continue");
    }

    #[test]
    fn reasoning_only_assistant_history_gets_valid_content() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "reasoning",
                    "encrypted_content": "must pass back"
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": "continue"
                }
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let v = parse(&body);
        let messages = v["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["content"], "");
        assert_eq!(messages[0]["reasoning_content"], "must pass back");
        assert_eq!(messages[1]["role"], "user");
    }

    #[test]
    fn tools_function_strict_stripped() {
        // Already-wrapped tool (the typical shape codex sends): strict at the
        // top level should be removed by `_transform_payload`.
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "foo",
                        "description": "...",
                        "parameters": {"type": "object"},
                    },
                    "strict": true,
                },
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let v = parse(&body);
        let tools = v["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert!(tools[0]["function"].is_object());
        assert!(
            tools[0].get("strict").is_none(),
            "top-level strict must be removed after _transform_payload"
        );
    }

    #[test]
    fn previous_response_id_now_tolerated() {
        // codex 0.130 多轮会话总是会带 previous_response_id；之前硬拒，
        // 让 chat_completions 上游（MiMo/GLM/DeepSeek）多轮直接断。
        // 现在改成软忽略 —— 翻译照常完成（消息历史本来就在 input 里）。
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "previous_response_id": "resp_abc",
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        // body 里不该再带 previous_response_id（chat_completions 协议里不存在）
        assert!(
            v.get("previous_response_id").map_or(true, |p| p.is_null()),
            "previous_response_id 应当被忽略，不出现在翻译后 chat 请求里"
        );
    }

    #[test]
    fn sse_text_only_stream() {
        let codex = json!({"model": "gpt-5", "input": "hi", "stream": true});
        let (_body, mut state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();

        let created = emit_created(&state);
        assert!(contains_event(&created, b"response.created"));

        let mut events: Vec<Vec<u8>> = vec![created];
        for letter in ["a", "b", "c"] {
            let chunk = format!(r#"{{"choices":[{{"delta":{{"content":"{}"}}}}]}}"#, letter);
            events.extend(handle_chunk(&mut state, chunk.as_bytes()));
        }
        let completed = emit_completed(&mut state);
        events.push(completed);

        let blob: Vec<u8> = events.into_iter().flatten().collect();
        assert!(contains_event(&blob, b"response.created"));
        assert!(contains_event(&blob, b"response.output_item.added"));
        let n_deltas = count_event(&blob, b"response.output_text.delta");
        assert_eq!(n_deltas, 3, "one delta per chunk");
        assert!(contains_event(&blob, b"response.output_item.done"));
        assert!(contains_event(&blob, b"response.completed"));
    }

    #[test]
    fn sse_tool_call_stream() {
        let codex = json!({"model": "gpt-5", "input": "hi", "stream": true});
        let (_body, mut state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let created = emit_created(&state);

        // One delta containing a full tool-call (id + name + arguments)
        let chunk = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_x",
                        "function": {
                            "name": "shell",
                            "arguments": "{\"cmd\":\"ls\"}"
                        }
                    }]
                }
            }]
        });
        let events1 = handle_chunk(&mut state, &serde_json::to_vec(&chunk).unwrap());
        // finalize chunk (signaling end)
        let finish = json!({
            "choices": [{"delta": {}, "finish_reason": "tool_calls"}]
        });
        let events2 = handle_chunk(&mut state, &serde_json::to_vec(&finish).unwrap());
        let completed = emit_completed(&mut state);

        let mut all: Vec<u8> = created;
        for e in events1 {
            all.extend(e);
        }
        for e in events2 {
            all.extend(e);
        }
        all.extend(completed);
        assert!(contains_event(&all, b"response.output_item.added"));
        assert!(contains_event(
            &all,
            b"response.function_call_arguments.delta"
        ));
        assert!(contains_event(
            &all,
            b"response.function_call_arguments.done"
        ));
        assert!(contains_event(&all, b"response.output_item.done"));
        assert!(contains_event(&all, b"response.completed"));
    }

    #[test]
    fn sse_tool_call_waits_for_name_before_added_event() {
        let codex = json!({"model": "gpt-5", "input": "hi", "stream": true});
        let (_body, mut state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();

        let id_only = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_x",
                        "function": {}
                    }]
                }
            }]
        });
        let events1 = handle_chunk(&mut state, &serde_json::to_vec(&id_only).unwrap());
        let first_blob: Vec<u8> = events1.into_iter().flatten().collect();
        assert!(!contains_event(&first_blob, b"response.output_item.added"));

        let name_and_args = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "function": {
                            "name": "shell",
                            "arguments": "{\"cmd\":\"ls\"}"
                        }
                    }]
                }
            }]
        });
        let events2 = handle_chunk(&mut state, &serde_json::to_vec(&name_and_args).unwrap());
        let mut all: Vec<u8> = events2.into_iter().flatten().collect();
        all.extend(emit_completed(&mut state));
        assert!(contains_event(&all, b"response.output_item.added"));
        assert!(contains_bytes(&all, b"\"name\":\"shell\""));
        assert!(contains_event(
            &all,
            b"response.function_call_arguments.delta"
        ));
        assert!(contains_event(
            &all,
            b"response.function_call_arguments.done"
        ));
        assert!(contains_event(&all, b"response.completed"));
    }

    #[test]
    fn sse_reasoning_content_stream() {
        let codex = json!({"model": "gpt-5", "input": "hi", "stream": true});
        let (_body, mut state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let created = emit_created(&state);
        let chunk = json!({
            "choices": [{"delta": {"reasoning_content": "thinking..."}}]
        });
        let events = handle_chunk(&mut state, &serde_json::to_vec(&chunk).unwrap());
        let completed = emit_completed(&mut state);
        let mut all = created;
        for e in events {
            all.extend(e);
        }
        all.extend(completed);
        assert!(contains_event(&all, b"response.output_item.added"));
        assert!(contains_event(
            &all,
            b"response.reasoning_summary_text.delta"
        ));
        assert!(contains_bytes(&all, b"thinking..."));
        assert!(contains_event(&all, b"response.completed"));
    }

    #[test]
    fn mimo_quirks_are_applied() {
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "tool_choice": {"type": "function", "name": "shell"},
            "max_tokens": 2048,
            "temperature": 0.2
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "mimo-v2-pro").unwrap();
        let v = parse(&body);
        assert!(v.get("tool_choice").is_none());
        assert!(v.get("max_tokens").is_none());
        assert_eq!(v["max_completion_tokens"], 2048);
        assert_eq!(v["thinking"]["type"], "enabled");
        assert_eq!(v["parallel_tool_calls"], true);
    }

    #[test]
    fn deepseek_quirks_are_applied() {
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "tool_choice": {"type": "function", "name": "shell"},
            "tools": [{"type": "local_shell"}]
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let v = parse(&body);
        assert_eq!(v["tool_choice"]["type"], "function");
        assert_eq!(v["tool_choice"]["function"]["name"], "shell_command");
        assert_eq!(v["thinking"]["type"], "enabled");
        assert_eq!(v["reasoning_effort"], "high");
        assert_eq!(v["response_format"]["type"], "text");
        assert_eq!(v["tools"][0]["function"]["name"], "shell_command");
    }

    #[test]
    fn deepseek_required_tool_choice_is_preserved() {
        let codex = json!({
            "model": "gpt-5",
            "input": "inspect the folder",
            "tool_choice": "required",
            "tools": [{"type": "local_shell"}]
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-pro").unwrap();
        let v = parse(&body);
        assert_eq!(v["tool_choice"], "required");
        assert_eq!(v["tools"][0]["function"]["name"], "shell_command");
    }

    #[test]
    fn deepseek_forced_custom_tool_choice_targets_translated_function() {
        let codex = json!({
            "model": "gpt-5",
            "input": "apply this patch",
            "tool_choice": {"type": "custom", "name": "apply_patch"},
            "tools": [
                {"type": "custom", "name": "apply_patch", "description": "Apply a patch.", "format": {"type": "grammar"}}
            ]
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-pro").unwrap();
        let v = parse(&body);
        assert_eq!(v["tool_choice"]["type"], "function");
        assert_eq!(v["tool_choice"]["function"]["name"], "apply_patch");
        assert_eq!(v["tools"][0]["function"]["name"], "apply_patch");
    }

    #[test]
    fn deepseek_forced_tool_search_choice_targets_translated_function() {
        let codex = json!({
            "model": "gpt-5",
            "input": "find tools",
            "tool_choice": {"type": "tool_search", "name": "tool_search"},
            "tools": [{
                "type": "tool_search",
                "description": "Search deferred tools.",
                "parameters": {"type": "object"}
            }]
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let v = parse(&body);
        assert_eq!(v["tool_choice"]["type"], "function");
        assert_eq!(v["tool_choice"]["function"]["name"], "tool_search");
        assert_eq!(v["tools"][0]["function"]["name"], "tool_search");
        assert_eq!(
            v["tools"][0]["function"]["parameters"]["required"][0],
            "query"
        );
    }

    #[test]
    fn deepseek_forced_dropped_tool_choice_falls_back_to_auto() {
        let codex = json!({
            "model": "gpt-5",
            "input": "generate an image",
            "tool_choice": {"type": "image_generation", "name": "image_generation"},
            "tools": [{"type": "image_generation"}]
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-pro").unwrap();
        let v = parse(&body);
        assert_eq!(v["tool_choice"], "auto");
        assert!(v["tools"].as_array().unwrap().is_empty());
    }

    #[test]
    fn reasoning_summary_round_trips_to_chat_reasoning_content() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "must pass back"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "answer"}]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "next"}]
                }
            ]
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "mimo-v2.5-pro").unwrap();
        let v = parse(&body);
        let messages = v["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(messages[0]["reasoning_content"], "must pass back");
        assert_eq!(messages[0]["content"], "answer");
    }

    #[test]
    fn sync_response_translation() {
        let codex = json!({"model": "gpt-5", "input": "hi"});
        let (_body, state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let chat = json!({
            "id": "chatcmpl-xyz",
            "created": 1700000000,
            "model": "glm-5.1",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "hello!",
                },
                "finish_reason": "stop",
            }],
            "usage": {
                "prompt_tokens": 5,
                "completion_tokens": 3,
                "total_tokens": 8,
            },
        });
        let body = translate_sync_response(&state, &serde_json::to_vec(&chat).unwrap()).unwrap();
        let v = parse(&body);
        assert_eq!(v["object"], "response");
        assert_eq!(v["status"], "completed");
        assert_eq!(v["created_at"], 1700000000);
        let output = v["output"].as_array().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0]["type"], "message");
        assert_eq!(output[0]["content"][0]["type"], "output_text");
        assert_eq!(output[0]["content"][0]["text"], "hello!");
        assert_eq!(v["usage"]["input_tokens"], 5);
        assert_eq!(v["usage"]["output_tokens"], 3);
        assert_eq!(v["usage"]["total_tokens"], 8);
    }

    #[test]
    fn web_search_tool_reshape() {
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "tools": [
                {"type": "web_search"},
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let v = parse(&body);
        let tools = v["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "web_search");
        assert_eq!(tools[0]["web_search"]["enable"], true);
        assert_eq!(tools[0]["web_search"]["search_engine"], "search_pro_jina");
        assert!(v.get("webSearchEnabled").is_none());
    }

    #[test]
    fn mimo_web_search_tool_is_dropped() {
        // MiMo Token Plan accounts without the Web Search Plugin reject any request
        // that carries a web_search tool, so we strip it before forwarding upstream.
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "tools": [
                {"type": "web_search"},
                {"type": "function", "function": {"name": "keep_me"}},
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "mimo-v2.5-pro").unwrap();
        let v = parse(&body);
        let tools = v["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1, "web_search must be stripped for MiMo");
        assert_eq!(tools[0]["function"]["name"], "keep_me");
        assert!(v.get("webSearchEnabled").is_none());
    }

    #[test]
    fn mimo_assistant_history_has_reasoning_content_fallback() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "previous"}]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "next"}]
                }
            ]
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "mimo-v2.5-pro").unwrap();
        let v = parse(&body);
        assert_eq!(v["messages"][0]["role"], "assistant");
        assert_eq!(
            v["messages"][0]["reasoning_content"],
            MIXED_MODE_REASONING_PLACEHOLDER
        );
    }

    #[test]
    fn mimo_keeps_full_history_with_encrypted_content_roundtrip() {
        // 旧版 workaround：MiMo 路径下，没有 reasoning_content 的 assistant 轮 +
        // 后续 tool 消息会被 drop（防 char-0 / must-be-passed-back 强校验报错）。
        // 现在用 encrypted_content round-trip 解决，**完整历史保留**：
        // 第二轮 codex 会把上轮 reasoning item 带 encrypted_content 字段发回来，
        // process_reasoning_item 从 encrypted_content 读出来填到 chat message 的
        // reasoning_content，校验通过、历史不丢。
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {"type": "reasoning", "summary": [], "encrypted_content": "thinking A"},
                {"type": "function_call", "call_id": "c1", "name": "f1", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "out1"},
                {"type": "function_call", "call_id": "c2", "name": "f2", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c2", "output": "out2"},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]},
            ]
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "mimo-v2.5-pro").unwrap();
        let v = parse(&body);
        let messages = v["messages"].as_array().unwrap();
        // 历史不再丢：c2 的 tool output 也得在
        let c1_present = messages
            .iter()
            .any(|m| m.get("tool_call_id").and_then(Value::as_str) == Some("c1"));
        let c2_present = messages
            .iter()
            .any(|m| m.get("tool_call_id").and_then(Value::as_str) == Some("c2"));
        assert!(c1_present, "c1 tool output must be present");
        assert!(
            c2_present,
            "c2 tool output must be present (no longer pruned)"
        );
        // reasoning_content 从 encrypted_content 提到 assistant 消息上了
        let assistant = messages
            .iter()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
            .expect("expected assistant message");
        assert_eq!(
            assistant.get("reasoning_content").and_then(Value::as_str),
            Some("thinking A"),
            "encrypted_content should round-trip into chat reasoning_content"
        );
    }

    #[test]
    fn namespace_tool_recursively_expanded() {
        // codex 把 MCP 工具打包进 type=namespace；旧逻辑直接 drop 整组。
        // 现在递归 flatten 出去，模型才能调到这些工具。
        // 注：codex Responses API 把 function tool 序列化成 nested 形态
        // ({type, function:{name,...}})，跟 chat_completions tools 数组一致。
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "tools": [
                {"type": "namespace", "name": "ns1", "tools": [
                    {"type": "function", "function": {"name": "inner_a", "description": "a", "parameters": {"type": "object"}}},
                    {"type": "function", "function": {"name": "inner_b", "description": "b", "parameters": {"type": "object"}}},
                ]},
                {"type": "function", "function": {"name": "top", "parameters": {"type": "object"}}},
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let v = parse(&body);
        let tools = v["tools"].as_array().unwrap();
        let names: Vec<String> = tools
            .iter()
            .filter_map(|t| {
                t.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .collect();
        assert!(
            names.contains(&"inner_a".to_string()),
            "namespace inner_a should be flattened: {:?}",
            names
        );
        assert!(
            names.contains(&"inner_b".to_string()),
            "namespace inner_b should be flattened: {:?}",
            names
        );
        assert!(
            names.contains(&"top".to_string()),
            "top-level function should survive: {:?}",
            names
        );
    }

    #[test]
    fn namespace_is_restored_on_sync_tool_call() {
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "tools": [
                {"type": "namespace", "name": "packyapi", "tools": [
                    {"type": "function", "function": {"name": "_fetch", "parameters": {"type": "object"}}}
                ]}
            ],
        });
        let (_body, state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let chat = json!({
            "id": "chatcmpl-tool",
            "created": 1700000000,
            "model": "deepseek-v4-flash",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_fetch",
                        "type": "function",
                        "function": {"name": "_fetch", "arguments": "{\"url\":\"https://www.packyapi.com\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let body = translate_sync_response(&state, &serde_json::to_vec(&chat).unwrap()).unwrap();
        let v = parse(&body);
        let output = v["output"].as_array().unwrap();
        assert_eq!(output[0]["type"], "function_call");
        assert_eq!(output[0]["name"], "_fetch");
        assert_eq!(output[0]["namespace"], "packyapi");
    }

    #[test]
    fn namespace_is_restored_on_stream_tool_call() {
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "stream": true,
            "tools": [
                {"type": "namespace", "name": "packyapi", "tools": [
                    {"type": "function", "function": {"name": "_fetch", "parameters": {"type": "object"}}}
                ]}
            ],
        });
        let (_body, mut state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let chunk = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_fetch",
                        "function": {
                            "name": "_fetch",
                            "arguments": "{\"url\":\"https://www.packyapi.com\"}"
                        }
                    }]
                }
            }]
        });
        let mut all: Vec<u8> = Vec::new();
        for e in handle_chunk(&mut state, &serde_json::to_vec(&chunk).unwrap()) {
            all.extend(e);
        }
        all.extend(emit_completed(&mut state));
        assert!(contains_bytes(&all, b"\"namespace\":\"packyapi\""));
    }

    #[test]
    fn custom_tool_mapped_to_function() {
        // codex `custom` freeform tool（grammar-constrained 等）→ 普通 function tool
        // 带 input: string 参数，让模型至少能调用。
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "tools": [
                {"type": "custom", "name": "apply_patch", "description": "Apply a patch.", "format": {"type": "grammar"}},
            ],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let v = parse(&body);
        let tools = v["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        let f = &tools[0]["function"];
        assert_eq!(f["name"], "apply_patch");
        assert!(f["description"].as_str().unwrap_or("").contains("grammar"));
        assert!(f["description"]
            .as_str()
            .unwrap_or("")
            .contains("*** Begin Patch"));
        assert!(f["parameters"]["properties"]["input"].is_object());
        assert_eq!(f["parameters"]["required"][0], "input");
        assert_eq!(f["parameters"]["additionalProperties"], false);
    }

    #[test]
    fn local_shell_mapped_to_shell_command_function() {
        // codex 的 `local_shell` builtin → 普通 `shell_command` function tool
        // （schema 完整，让 chat_completions 上游能正确生成 tool_call）
        let codex = json!({
            "model": "gpt-5",
            "input": "ls",
            "tools": [{"type": "local_shell"}],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "glm-5.1").unwrap();
        let v = parse(&body);
        let tools = v["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        let f = &tools[0]["function"];
        assert_eq!(f["name"], "shell_command");
        assert!(f["parameters"]["properties"]["command"].is_object());
        assert_eq!(f["parameters"]["properties"]["command"]["type"], "string");
    }

    #[test]
    fn tool_search_mapped_to_function() {
        let codex = json!({
            "model": "gpt-5",
            "input": "find tools",
            "tools": [{
                "type": "tool_search",
                "description": "Search deferred tools.",
                "parameters": {
                    "type": "object",
                    "properties": {"query": {"type": "string"}},
                    "required": ["query"]
                }
            }],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "mimo-v2.5-pro").unwrap();
        let v = parse(&body);
        let tools = v["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "tool_search");
        assert_eq!(tools[0]["function"]["parameters"]["required"][0], "query");
    }

    #[test]
    fn sparse_tool_search_gets_strong_query_schema() {
        let codex = json!({
            "model": "gpt-5",
            "input": "do tool discovery",
            "tools": [{
                "type": "tool_search"
            }],
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let v = parse(&body);
        let function = &v["tools"][0]["function"];
        assert_eq!(function["name"], "tool_search");
        assert!(function["description"]
            .as_str()
            .unwrap()
            .contains("available deferred tools"));
        assert_eq!(function["parameters"]["type"], "object");
        assert!(function["parameters"]["properties"]["query"].is_object());
        assert_eq!(function["parameters"]["required"][0], "query");
        assert_eq!(function["parameters"]["additionalProperties"], false);
    }

    #[test]
    fn tool_search_output_tools_are_exposed_upstream_next_turn() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "tool_search_call",
                    "call_id": "call_search",
                    "arguments": {"query": "gmail connector tools"}
                },
                {
                    "type": "tool_search_output",
                    "call_id": "call_search",
                    "tools": [{
                        "type": "function",
                        "name": "search_emails",
                        "description": "Search Gmail messages.",
                        "parameters": {
                            "type": "object",
                            "properties": {"query": {"type": "string"}},
                            "required": ["query"]
                        }
                    }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "summarize my inbox"}]
                }
            ]
        });
        let (body, _state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let v = parse(&body);

        let tool_names: Vec<String> = v["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| {
                tool.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        assert!(tool_names.contains(&"search_emails".to_string()));

        let messages = v["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "assistant");
        assert_eq!(
            messages[0]["tool_calls"][0]["function"]["name"],
            "tool_search"
        );
        assert_eq!(messages[1]["role"], "tool");
        assert!(messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("search_emails"));
    }

    #[test]
    fn tool_search_output_namespace_tool_restores_namespace_on_call() {
        let codex = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "tool_search_call",
                    "call_id": "call_search",
                    "arguments": {"query": "spawn_agent connector tools"}
                },
                {
                    "type": "tool_search_output",
                    "call_id": "call_search",
                    "tools": [{
                        "type": "namespace",
                        "name": "multi_agent_v1",
                        "tools": [{
                            "name": "spawn_agent",
                            "description": "Spawn a sub-agent",
                            "input_schema": {
                                "type": "object",
                                "properties": {"message": {"type": "string"}},
                                "required": ["message"]
                            }
                        }]
                    }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "use Canva"}]
                }
            ]
        });
        let (body, state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let v = parse(&body);
        let spawn_agent_tool = v["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| {
                tool.pointer("/function/name").and_then(Value::as_str) == Some("spawn_agent")
            })
            .expect("spawn_agent should be exposed upstream");
        assert_eq!(
            spawn_agent_tool["function"]["parameters"]["properties"]["message"]["type"],
            "string"
        );

        let chat = json!({
            "id": "chatcmpl-spawn-agent",
            "created": 1700000000,
            "model": "deepseek-v4-flash",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_spawn",
                        "type": "function",
                        "function": {
                            "name": "spawn_agent",
                            "arguments": "{\"message\":\"Try Canva\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let body = translate_sync_response(&state, &serde_json::to_vec(&chat).unwrap()).unwrap();
        let v = parse(&body);
        let output = v["output"].as_array().unwrap();
        assert_eq!(output[0]["type"], "function_call");
        assert_eq!(output[0]["name"], "spawn_agent");
        assert_eq!(output[0]["namespace"], "multi_agent_v1");
    }

    #[test]
    fn sync_function_tool_call_name_is_preserved() {
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "tools": [{"type": "function", "function": {"name": "shell_command", "parameters": {"type": "object"}}}],
        });
        let (_body, state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "mimo-v2.5-pro").unwrap();
        let chat = json!({
            "id": "chatcmpl-tool",
            "created": 1700000000,
            "model": "mimo-v2.5-pro",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_shell_command",
                        "type": "function",
                        "function": {"name": "shell_command", "arguments": "{\"command\":\"Get-ChildItem\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let body = translate_sync_response(&state, &serde_json::to_vec(&chat).unwrap()).unwrap();
        let v = parse(&body);
        let output = v["output"].as_array().unwrap();
        assert_eq!(output[0]["type"], "function_call");
        assert_eq!(output[0]["name"], "shell_command");
        assert_eq!(output[0]["call_id"], "call_shell_command");
    }

    #[test]
    fn sync_local_shell_alias_returns_shell_command() {
        let codex = json!({
            "model": "gpt-5",
            "input": "inspect the folder",
            "tools": [{"type": "local_shell"}],
        });
        let (_body, state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-pro").unwrap();
        let chat = json!({
            "id": "chatcmpl-tool",
            "created": 1700000000,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_shell",
                        "type": "function",
                        "function": {"name": "shell", "arguments": "{\"cmd\":\"Get-ChildItem\",\"cwd\":\".\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let body = translate_sync_response(&state, &serde_json::to_vec(&chat).unwrap()).unwrap();
        let v = parse(&body);
        let output = v["output"].as_array().unwrap();
        assert_eq!(output[0]["type"], "function_call");
        assert_eq!(output[0]["name"], "shell_command");
        let args: Value = serde_json::from_str(output[0]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["command"], "Get-ChildItem");
        assert_eq!(args["workdir"], ".");
    }

    #[test]
    fn sync_custom_tool_call_returns_custom_tool_shape() {
        let codex = json!({
            "model": "gpt-5",
            "input": "patch",
            "tools": [{"type": "custom", "name": "apply_patch", "description": "Apply a patch.", "format": {"type": "grammar"}}],
        });
        let (_body, state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-pro").unwrap();
        let patch = "*** Begin Patch\n*** End Patch";
        let chat = json!({
            "id": "chatcmpl-patch",
            "created": 1700000000,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_patch",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": serde_json::to_string(&json!({"input": patch})).unwrap()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let body = translate_sync_response(&state, &serde_json::to_vec(&chat).unwrap()).unwrap();
        let v = parse(&body);
        let output = v["output"].as_array().unwrap();
        assert_eq!(output[0]["type"], "custom_tool_call");
        assert_eq!(output[0]["name"], "apply_patch");
        assert_eq!(output[0]["input"], patch);
        assert!(output[0].get("arguments").is_none());
    }

    #[test]
    fn sync_custom_tool_call_accepts_patch_argument_alias() {
        let codex = json!({
            "model": "gpt-5",
            "input": "patch",
            "tools": [{"type": "custom", "name": "apply_patch", "description": "Apply a patch.", "format": {"type": "grammar"}}],
        });
        let (_body, state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-pro").unwrap();
        let patch = "*** Begin Patch\n*** End Patch";
        let chat = json!({
            "id": "chatcmpl-patch",
            "created": 1700000000,
            "model": "deepseek-v4-pro",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_patch",
                        "type": "function",
                        "function": {
                            "name": "apply_patch",
                            "arguments": serde_json::to_string(&json!({"patch": patch})).unwrap()
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let body = translate_sync_response(&state, &serde_json::to_vec(&chat).unwrap()).unwrap();
        let v = parse(&body);
        let output = v["output"].as_array().unwrap();
        assert_eq!(output[0]["type"], "custom_tool_call");
        assert_eq!(output[0]["name"], "apply_patch");
        assert_eq!(output[0]["input"], patch);
    }

    #[test]
    fn sync_tool_search_call_returns_tool_search_shape() {
        let codex = json!({
            "model": "gpt-5",
            "input": "find gmail tools",
            "tools": [{"type": "tool_search"}],
        });
        let (_body, state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let chat = json!({
            "id": "chatcmpl-tool-search",
            "created": 1700000000,
            "model": "deepseek-v4-flash",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_tool_search",
                        "type": "function",
                        "function": {
                            "name": "tool_search",
                            "arguments": "{\"query\":\"gmail connector tools\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        });
        let body = translate_sync_response(&state, &serde_json::to_vec(&chat).unwrap()).unwrap();
        let v = parse(&body);
        let output = v["output"].as_array().unwrap();
        assert_eq!(output[0]["type"], "tool_search_call");
        assert_eq!(output[0]["execution"], "client");
        assert_eq!(output[0]["arguments"]["query"], "gmail connector tools");
        assert!(output[0].get("name").is_none());
    }

    #[test]
    fn stream_function_tool_call_name_is_preserved() {
        let codex = json!({
            "model": "gpt-5",
            "input": "hi",
            "stream": true,
            "tools": [{"type": "function", "function": {"name": "shell_command", "parameters": {"type": "object"}}}],
        });
        let (_body, mut state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "mimo-v2.5-pro").unwrap();
        let chunk = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_shell_command",
                        "function": {
                            "name": "shell_command",
                            "arguments": "{\"command\":\"Get-ChildItem\"}"
                        }
                    }]
                }
            }]
        });
        let mut all: Vec<u8> = Vec::new();
        for event in handle_chunk(&mut state, &serde_json::to_vec(&chunk).unwrap()) {
            all.extend(event);
        }
        all.extend(emit_completed(&mut state));
        assert!(contains_bytes(&all, b"\"type\":\"function_call\""));
        assert!(contains_bytes(&all, b"\"name\":\"shell_command\""));
        assert!(!contains_bytes(&all, b"\"type\":\"local_shell_call\""));
    }

    #[test]
    fn stream_custom_tool_call_returns_custom_tool_shape() {
        let codex = json!({
            "model": "gpt-5",
            "input": "patch",
            "stream": true,
            "tools": [{"type": "custom", "name": "apply_patch", "description": "Apply a patch.", "format": {"type": "grammar"}}],
        });
        let (_body, mut state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-pro").unwrap();
        let patch = "*** Begin Patch\n*** End Patch";
        let chunk = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_patch",
                        "function": {
                            "name": "apply_patch",
                            "arguments": serde_json::to_string(&json!({"input": patch})).unwrap()
                        }
                    }]
                }
            }]
        });
        let mut all: Vec<u8> = Vec::new();
        for event in handle_chunk(&mut state, &serde_json::to_vec(&chunk).unwrap()) {
            all.extend(event);
        }
        all.extend(emit_completed(&mut state));
        assert!(contains_bytes(&all, b"\"type\":\"custom_tool_call\""));
        assert!(contains_bytes(&all, b"\"name\":\"apply_patch\""));
        assert!(!contains_bytes(
            &all,
            b"\"type\":\"function_call\",\"status\":\"completed\",\"name\":\"apply_patch\""
        ));
    }

    #[test]
    fn stream_tool_search_call_returns_tool_search_shape() {
        let codex = json!({
            "model": "gpt-5",
            "input": "find gmail tools",
            "stream": true,
            "tools": [{"type": "tool_search"}],
        });
        let (_body, mut state) =
            translate_request(&serde_json::to_vec(&codex).unwrap(), "deepseek-v4-flash").unwrap();
        let chunk = json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_tool_search",
                        "function": {
                            "name": "tool_search",
                            "arguments": "{\"query\":\"gmail connector tools\"}"
                        }
                    }]
                }
            }]
        });
        let mut all: Vec<u8> = Vec::new();
        for event in handle_chunk(&mut state, &serde_json::to_vec(&chunk).unwrap()) {
            all.extend(event);
        }
        all.extend(emit_completed(&mut state));
        assert!(contains_bytes(&all, b"\"type\":\"tool_search_call\""));
        assert!(contains_bytes(&all, b"\"execution\":\"client\""));
        assert!(contains_bytes(
            &all,
            b"\"arguments\":{\"query\":\"gmail connector tools\"}"
        ));
        assert_eq!(
            count_event(&all, b"response.function_call_arguments.delta"),
            0
        );
        assert_eq!(
            count_event(&all, b"response.function_call_arguments.done"),
            0
        );
    }

    #[test]
    fn sse_buffer_splits_two_events() {
        let mut buf = ChatSseBuffer::new();
        buf.push(b"data: {\"a\":1}\n\ndata: [DONE]\n\n");
        let evts = buf.drain_events();
        assert_eq!(evts.len(), 2);
        match &evts[0] {
            ChatSseEvent::Data(b) => assert_eq!(b, b"{\"a\":1}"),
            _ => panic!("expected Data"),
        }
        assert!(matches!(evts[1], ChatSseEvent::Done));
    }

    fn contains_event(blob: &[u8], evt: &[u8]) -> bool {
        let mut needle: Vec<u8> = Vec::with_capacity(evt.len() + 8);
        needle.extend_from_slice(b"event: ");
        needle.extend_from_slice(evt);
        blob.windows(needle.len()).any(|w| w == needle)
    }

    fn contains_bytes(blob: &[u8], needle: &[u8]) -> bool {
        blob.windows(needle.len()).any(|w| w == needle)
    }

    fn count_event(blob: &[u8], evt: &[u8]) -> usize {
        let mut needle: Vec<u8> = Vec::with_capacity(evt.len() + 8);
        needle.extend_from_slice(b"event: ");
        needle.extend_from_slice(evt);
        let mut count = 0;
        let mut i = 0;
        while i + needle.len() <= blob.len() {
            if &blob[i..i + needle.len()] == needle.as_slice() {
                count += 1;
                i += needle.len();
            } else {
                i += 1;
            }
        }
        count
    }
}
