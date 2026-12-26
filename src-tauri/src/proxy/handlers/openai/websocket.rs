// OpenAI Codex Responses WebSocket Handler (/v1/responses WS) & Tool Call Cache
use super::*;

// ==========================================
// CODE INTEGRATION: Codex WebSocket Handler
// ==========================================

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use futures::StreamExt;
use uuid::Uuid;

// ==========================================

// CODE INTEGRATION: Global Tool Call Cache

// ==========================================

use std::sync::OnceLock;

use tokio::sync::RwLock as TokioRwLock;

use std::collections::HashMap;

const WEBSOCKET_TOOL_CALL_CACHE_MAX_ENTRIES: usize = 2048;
const WEBSOCKET_TOOL_CALL_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2 * 3600);
pub(super) const WEBSOCKET_SESSION_TOOL_CACHE_MAX: usize = 512;

static WEBSOCKET_TOOL_CALL_CACHE: OnceLock<
    TokioRwLock<HashMap<String, (Value, std::time::Instant)>>,
> = OnceLock::new();

pub fn websocket_tool_call_cache_len() -> usize {
    WEBSOCKET_TOOL_CALL_CACHE
        .get()
        .and_then(|cache| cache.try_read().ok().map(|g| g.len()))
        .unwrap_or(0)
}

pub fn get_cached_tool_call(call_id: &str) -> Option<Value> {
    if let Some(cache) = WEBSOCKET_TOOL_CALL_CACHE.get() {
        if let Ok(guard) = cache.try_read() {
            return guard
                .get(call_id)
                .filter(|(_, ts)| ts.elapsed() < WEBSOCKET_TOOL_CALL_CACHE_TTL)
                .map(|(v, _)| v.clone());
        }
    }

    None
}

pub fn insert_cached_tool_call(call_id: String, item: Value) {
    if call_id.is_empty() {
        return;
    }

    let cache = WEBSOCKET_TOOL_CALL_CACHE.get_or_init(|| TokioRwLock::new(HashMap::new()));

    if let Ok(mut guard) = cache.try_write() {
        guard.insert(call_id, (item, std::time::Instant::now()));
        if guard.len() > WEBSOCKET_TOOL_CALL_CACHE_MAX_ENTRIES {
            guard.retain(|_, (_, ts)| ts.elapsed() < WEBSOCKET_TOOL_CALL_CACHE_TTL);
            if guard.len() > WEBSOCKET_TOOL_CALL_CACHE_MAX_ENTRIES {
                let target = WEBSOCKET_TOOL_CALL_CACHE_MAX_ENTRIES * 4 / 5;
                let remove_count = guard.len().saturating_sub(target);
                let mut by_age: Vec<(String, std::time::Instant)> =
                    guard.iter().map(|(k, (_, ts))| (k.clone(), *ts)).collect();
                by_age.sort_unstable_by_key(|(_, ts)| *ts);
                for (k, _) in by_age.into_iter().take(remove_count) {
                    guard.remove(&k);
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct WebsocketSessionState {
    pub(super) last_request: Option<Value>,
    pub(super) last_response_output: Value,
    pub(super) last_response_id: String,
    pub(super) last_response_pending_tool_call_ids: Vec<String>,
    pub(super) tool_call_cache: std::collections::HashMap<String, Value>,
    pub(super) tool_call_cache_order: std::collections::VecDeque<String>,
}

impl WebsocketSessionState {
    pub(super) fn insert_tool_call(&mut self, call_id: String, item: Value) {
        if call_id.is_empty() {
            return;
        }
        let is_new = self.tool_call_cache.insert(call_id.clone(), item).is_none();
        if is_new {
            self.tool_call_cache_order.push_back(call_id);
        }
        while self.tool_call_cache.len() > WEBSOCKET_SESSION_TOOL_CACHE_MAX {
            let Some(oldest) = self.tool_call_cache_order.pop_front() else {
                break;
            };
            self.tool_call_cache.remove(&oldest);
        }
    }
}

pub async fn handle_responses_websocket(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<AppState>,
    connect_info: Option<axum::extract::ConnectInfo<std::net::SocketAddr>>,
    user_identity: Option<
        axum::extract::Extension<crate::proxy::middleware::auth::UserTokenIdentity>,
    >,
) -> Response {
    let peer_ip = connect_info.map(|ci| ci.0.ip());
    let client_ip = crate::proxy::middleware::ip_filter::extract_client_ip_parts(peer_ip, &headers)
        .unwrap_or_else(|| "127.0.0.1".to_string());
    ws.on_upgrade(move |socket| {
        handle_websocket_session(socket, headers, state, user_identity, client_ip)
    })
}

async fn handle_websocket_session(
    mut socket: WebSocket,
    headers: HeaderMap,
    state: AppState,
    user_identity: Option<
        axum::extract::Extension<crate::proxy::middleware::auth::UserTokenIdentity>,
    >,
    client_ip: String,
) {
    tracing::info!("Codex responses websocket: client connected");
    let ws_user_agent = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut session_state = WebsocketSessionState {
        last_request: None,
        last_response_output: json!([]),
        last_response_id: String::new(),
        last_response_pending_tool_call_ids: Vec::new(),
        tool_call_cache: std::collections::HashMap::new(),
        tool_call_cache_order: std::collections::VecDeque::new(),
    };

    while let Some(msg_result) = socket.recv().await {
        let msg = match msg_result {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("responses websocket: read message failed: {:?}", e);
                break;
            }
        };

        let text = match msg {
            Message::Text(t) => t,
            Message::Binary(b) => match String::from_utf8(b) {
                Ok(s) => s,
                Err(_) => continue,
            },
            Message::Close(_) => {
                tracing::info!("responses websocket: client disconnected");
                break;
            }
            _ => continue,
        };

        // 每轮消息重新校验服务运行状态与 UserToken 有效性，防止停服或吊销令牌后长连接继续消费配额
        if !*state.is_running.read().await {
            let error_ev = json!({
                "type": "error",
                "error": {
                    "message": "Proxy service is currently disabled",
                    "type": "server_error",
                    "code": "503"
                }
            });
            let _ = socket.send(Message::Text(error_ev.to_string())).await;
            continue;
        }
        let mut live_model_access = user_identity.as_ref().map(|id| id.model_access.clone());
        if let Some(ref identity) = user_identity {
            match crate::modules::user_token_db::validate_token(&identity.token, &client_ip) {
                Ok((true, _)) => {
                    if let Ok(Some(fresh_token)) =
                        crate::modules::user_token_db::get_token_by_value(&identity.token)
                    {
                        live_model_access = Some(fresh_token.model_access);
                    }
                }
                Ok((false, reason)) => {
                    let msg = reason.unwrap_or_else(|| "Access denied".to_string());
                    tracing::warn!(
                        token_id = %identity.token_id,
                        client_ip = %client_ip,
                        "WebSocket turn rejected by UserToken re-validation: {}",
                        msg
                    );
                    let error_ev = json!({
                        "type": "error",
                        "error": {
                            "message": msg,
                            "type": "token_rejected",
                            "code": "403"
                        }
                    });
                    let _ = socket.send(Message::Text(error_ev.to_string())).await;
                    break;
                }
                Err(e) => {
                    tracing::error!("WebSocket UserToken validation error: {}", e);
                    let error_ev = json!({
                        "type": "error",
                        "error": {
                            "message": "Token validation failed",
                            "type": "server_error",
                            "code": "500"
                        }
                    });
                    let _ = socket.send(Message::Text(error_ev.to_string())).await;
                    break;
                }
            }
        }

        let turn_start = std::time::Instant::now();

        let payload: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                let error_ev = json!({
                    "type": "error",
                    "error": {
                        "message": format!("Invalid JSON: {}", e),
                        "type": "invalid_request_error"
                    }
                });
                let _ = socket.send(Message::Text(error_ev.to_string())).await;
                continue;
            }
        };
        drop(text);
        let ws_trace_id = format!("ws_{}", chrono::Utc::now().timestamp_subsec_millis());
        let debug_cfg = state.debug_logging.read().await.clone();
        if debug_logger::is_enabled(&debug_cfg) {
            let payload_log = json!({
                "kind": "codex_websocket_raw_request",
                "protocol": "codex_websocket",
                "trace_id": ws_trace_id,
                "payload": debug_value_without_inline_data(&payload),
            });
            debug_logger::write_exchange_payload(
                &debug_cfg,
                Some(&ws_trace_id),
                "codex_websocket_raw_request",
                &payload_log,
            )
            .await;
        }

        if should_handle_prewarm_locally(&payload, &session_state) {
            let (created, completed) = handle_prewarm_locally(&payload, &mut session_state);
            let _ = socket.send(Message::Text(created.to_string())).await;
            let _ = socket.send(Message::Text(completed.to_string())).await;
            if debug_logger::is_enabled(&debug_cfg) {
                let payload_log = json!({
                    "kind": "codex_websocket_local_response",
                    "protocol": "codex_websocket",
                    "trace_id": ws_trace_id,
                    "events": [created, completed],
                });
                debug_logger::write_exchange_payload(
                    &debug_cfg,
                    Some(&ws_trace_id),
                    "codex_websocket_local_response",
                    &payload_log,
                )
                .await;
            }
            continue;
        }

        let normalized = match normalize_responses_websocket_request(payload, &mut session_state) {
            Ok(n) => n,
            Err(e) => {
                let error_ev = json!({
                    "type": "error",
                    "error": {
                        "message": e,
                        "type": "invalid_request_error"
                    }
                });
                let _ = socket.send(Message::Text(error_ev.to_string())).await;
                continue;
            }
        };

        let openai_body = convert_codex_to_openai_request(normalized);
        let turn_model = openai_body
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let custom_tool_names =
            crate::proxy::mappers::openai::request::collect_custom_tool_names_from_value(
                openai_body.get("tools"),
            );
        let request_context = crate::proxy::pipeline::budget::RequestContext::new(
            crate::proxy::pipeline::budget::deadline_now(),
        );
        if let Some(model_access) = live_model_access {
            request_context.set_model_access(model_access, "");
        }
        let response_result = crate::proxy::pipeline::budget::scope(
            request_context.clone(),
            handle_chat_completions(
                State(state.clone()),
                headers.clone(),
                None,
                user_identity.clone(),
                Json(openai_body),
            ),
        )
        .await;

        let response = match response_result {
            Ok(res) => res.into_response(),
            Err((status, err_msg)) => {
                if let Some(ref identity) = user_identity {
                    let _ = crate::modules::user_token_db::record_token_usage_and_ip(
                        &identity.token_id,
                        &client_ip,
                        &turn_model,
                        0,
                        0,
                        status.as_u16(),
                        ws_user_agent.clone(),
                    );
                }
                state
                    .monitor
                    .log_request(crate::proxy::monitor::ProxyRequestLog {
                        id: uuid::Uuid::new_v4().to_string(),
                        timestamp: chrono::Utc::now().timestamp(),
                        method: "WS".to_string(),
                        url: "/v1/responses".to_string(),
                        status: status.as_u16(),
                        duration: turn_start.elapsed().as_millis() as u64,
                        model: Some(turn_model.clone()),
                        mapped_model: None,
                        upstream_model: None,
                        account_email: None,
                        client_ip: Some(client_ip.clone()),
                        error: Some(err_msg.clone()),
                        request_body: None,
                        upstream_request_body: None,
                        response_body: None,
                        request_headers: None,
                        upstream_request_headers: None,
                        response_headers: None,
                        input_tokens: None,
                        output_tokens: None,
                        cached_tokens: None,
                        reasoning_tokens: None,
                        protocol: Some("openai".to_string()),
                        username: user_identity.as_ref().map(|id| id.username.clone()),
                        session_id: None,
                    })
                    .await;
                let error_ev = json!({
                    "type": "error",
                    "error": {
                        "message": err_msg,
                        "type": "server_error",
                        "code": status.as_u16().to_string()
                    }
                });
                let _ = socket.send(Message::Text(error_ev.to_string())).await;
                continue;
            }
        };

        let resp_status = response.status();
        let resp_account_email = response
            .headers()
            .get("X-Account-Email")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let resp_mapped_model = response
            .headers()
            .get("X-Mapped-Model")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let resp_upstream_model = response
            .headers()
            .get("X-Upstream-Model")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        if !resp_status.is_success() {
            if let Some(ref identity) = user_identity {
                let _ = crate::modules::user_token_db::record_token_usage_and_ip(
                    &identity.token_id,
                    &client_ip,
                    resp_mapped_model.as_deref().unwrap_or(&turn_model),
                    0,
                    0,
                    resp_status.as_u16(),
                    ws_user_agent.clone(),
                );
            }
            state
                .monitor
                .log_request(crate::proxy::monitor::ProxyRequestLog {
                    id: uuid::Uuid::new_v4().to_string(),
                    timestamp: chrono::Utc::now().timestamp(),
                    method: "WS".to_string(),
                    url: "/v1/responses".to_string(),
                    status: resp_status.as_u16(),
                    duration: turn_start.elapsed().as_millis() as u64,
                    model: Some(turn_model.clone()),
                    mapped_model: resp_mapped_model.clone(),
                    upstream_model: resp_upstream_model.clone(),
                    account_email: resp_account_email.clone(),
                    client_ip: Some(client_ip.clone()),
                    error: Some(format!("HTTP {}", resp_status.as_u16())),
                    request_body: None,
                    upstream_request_body: None,
                    response_body: None,
                    request_headers: None,
                    upstream_request_headers: None,
                    response_headers: None,
                    input_tokens: None,
                    output_tokens: None,
                    cached_tokens: None,
                    reasoning_tokens: None,
                    protocol: Some("openai".to_string()),
                    username: user_identity.as_ref().map(|id| id.username.clone()),
                    session_id: None,
                })
                .await;
            let error_ev = json!({
                "type": "error",
                "error": {
                    "message": format!("Upstream returned status {}", resp_status),
                    "type": "server_error"
                }
            });
            let _ = socket.send(Message::Text(error_ev.to_string())).await;
            continue;
        }

        let body = response.into_body();
        let mut stream = body.into_data_stream();

        let mut turn_input_tokens: i32 = 0;
        let mut turn_output_tokens: i32 = 0;
        let mut turn_cached_tokens: i32 = 0;
        let mut translation_state = TranslationState {
            response_id: format!("resp-{}", &Uuid::new_v4().to_string()[..24]),
            item_id: format!("item-{}", &Uuid::new_v4().to_string()[..16]),
            message_output_index: None,
            next_output_index: 0,
            tool_output_indices: std::collections::HashMap::new(),
            message_item_added: false,
            content_part_added: false,
            accumulated_text: String::new(),
            tool_calls: std::collections::HashMap::new(),
            tool_calls_added: std::collections::HashSet::new(),
            custom_tool_names,
        };

        let created_ev = json!({
            "type": "response.created",
            "response": {
                "id": &translation_state.response_id,
                "object": "response",
                "status": "in_progress",
                "output": []
            }
        });
        let mut outgoing_ws_events = Vec::new();
        send_ws_event(&mut socket, &mut outgoing_ws_events, &created_ev).await;

        let mut buffer = bytes::BytesMut::new();
        while let Some(chunk_res) = stream.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("Stream chunk error: {:?}", e);
                    break;
                }
            };
            buffer.extend_from_slice(&chunk);
            while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                let line_raw = buffer.split_to(pos + 1);
                if let Ok(line_str) = std::str::from_utf8(&line_raw) {
                    let line = line_str.trim();
                    if line.is_empty() || !line.starts_with("data: ") {
                        continue;
                    }
                    let json_part = line.trim_start_matches("data: ").trim();
                    if json_part == "[DONE]" {
                        break;
                    }
                    if let Ok(chunk_json) = serde_json::from_str::<Value>(json_part) {
                        if let Some(usage) = chunk_json.get("usage") {
                            if let Some(v) = usage.get("prompt_tokens").and_then(Value::as_i64) {
                                turn_input_tokens = v.clamp(0, i32::MAX as i64) as i32;
                            }
                            if let Some(v) = usage.get("completion_tokens").and_then(Value::as_i64)
                            {
                                turn_output_tokens = v.clamp(0, i32::MAX as i64) as i32;
                            }
                            if let Some(v) = usage
                                .pointer("/prompt_tokens_details/cached_tokens")
                                .and_then(Value::as_i64)
                            {
                                turn_cached_tokens = v.clamp(0, i32::MAX as i64) as i32;
                            }
                        }
                        translate_openai_chunk_to_ws(
                            &chunk_json,
                            &mut translation_state,
                            &mut socket,
                            &mut outgoing_ws_events,
                        )
                        .await;
                    }
                }
            }
        }

        if !buffer.is_empty() {
            if let Ok(line_str) = std::str::from_utf8(&buffer) {
                let line = line_str.trim();
                if line.starts_with("data: ") {
                    let json_part = line.trim_start_matches("data: ").trim();
                    if json_part != "[DONE]" {
                        if let Ok(chunk_json) = serde_json::from_str::<Value>(json_part) {
                            if let Some(usage) = chunk_json.get("usage") {
                                if let Some(v) = usage.get("prompt_tokens").and_then(Value::as_i64)
                                {
                                    turn_input_tokens = v.clamp(0, i32::MAX as i64) as i32;
                                }
                                if let Some(v) =
                                    usage.get("completion_tokens").and_then(Value::as_i64)
                                {
                                    turn_output_tokens = v.clamp(0, i32::MAX as i64) as i32;
                                }
                                if let Some(v) = usage
                                    .pointer("/prompt_tokens_details/cached_tokens")
                                    .and_then(Value::as_i64)
                                {
                                    turn_cached_tokens = v.clamp(0, i32::MAX as i64) as i32;
                                }
                            }
                            translate_openai_chunk_to_ws(
                                &chunk_json,
                                &mut translation_state,
                                &mut socket,
                                &mut outgoing_ws_events,
                            )
                            .await;
                        }
                    }
                }
            }
        }

        // 记录本轮 WebSocket 用量至 UserToken 统计与 ProxyMonitor / TokenStats
        let accounted_model = resp_mapped_model.as_deref().unwrap_or(&turn_model);
        if let Some(ref identity) = user_identity {
            if let Err(e) = crate::modules::user_token_db::record_token_usage_and_ip(
                &identity.token_id,
                &client_ip,
                accounted_model,
                turn_input_tokens,
                turn_output_tokens,
                resp_status.as_u16(),
                ws_user_agent.clone(),
            ) {
                tracing::warn!("Failed to record WebSocket UserToken usage: {}", e);
            }
        }
        let has_token_usage = turn_input_tokens > 0 || turn_output_tokens > 0;
        state
            .monitor
            .log_request(crate::proxy::monitor::ProxyRequestLog {
                id: uuid::Uuid::new_v4().to_string(),
                timestamp: chrono::Utc::now().timestamp(),
                method: "WS".to_string(),
                url: "/v1/responses".to_string(),
                status: resp_status.as_u16(),
                duration: turn_start.elapsed().as_millis() as u64,
                model: Some(turn_model.clone()),
                mapped_model: resp_mapped_model.clone(),
                upstream_model: resp_upstream_model,
                account_email: resp_account_email,
                client_ip: Some(client_ip.clone()),
                error: None,
                request_body: None,
                upstream_request_body: None,
                response_body: None,
                request_headers: None,
                upstream_request_headers: None,
                response_headers: None,
                input_tokens: has_token_usage.then_some(turn_input_tokens as u32),
                output_tokens: has_token_usage.then_some(turn_output_tokens as u32),
                cached_tokens: (turn_cached_tokens > 0).then_some(turn_cached_tokens as u32),
                reasoning_tokens: None,
                protocol: Some("openai".to_string()),
                username: user_identity.as_ref().map(|id| id.username.clone()),
                session_id: Some(translation_state.response_id.clone()),
            })
            .await;

        let completed_output = finalize_ws_events(
            &mut translation_state,
            &mut socket,
            &mut session_state,
            &mut outgoing_ws_events,
        )
        .await;
        if debug_logger::is_enabled(&debug_cfg) {
            let payload_log = json!({
                "kind": "codex_websocket_converted_response",
                "protocol": "codex_websocket",
                "trace_id": ws_trace_id,
                "events": debug_value_without_inline_data(&Value::Array(outgoing_ws_events)),
                "completed_output": debug_value_without_inline_data(&completed_output),
            });
            debug_logger::write_exchange_payload(
                &debug_cfg,
                Some(&ws_trace_id),
                "codex_websocket_converted_response",
                &payload_log,
            )
            .await;
        }

        session_state.last_response_output =
            into_history_without_inline_media(completed_output).unwrap_or_else(|| json!([]));
        session_state.last_response_id = translation_state.response_id.clone();
        session_state.last_response_pending_tool_call_ids = translation_state
            .tool_calls
            .values()
            .map(|(_, call_id, _, _)| call_id.clone())
            .collect();
    }
}

pub(super) fn should_handle_prewarm_locally(
    payload: &Value,
    state: &WebsocketSessionState,
) -> bool {
    if state.last_request.is_some() {
        return false;
    }
    let event_type = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if event_type != "response.create" {
        return false;
    }
    if let Some(generate) = payload.get("generate").and_then(|v| v.as_bool()) {
        if !generate {
            return true;
        }
    }
    false
}

pub(super) fn handle_prewarm_locally(
    payload: &Value,
    state: &mut WebsocketSessionState,
) -> (Value, Value) {
    let response_id = format!("resp_prewarm_{}", Uuid::new_v4());
    let created_at = chrono::Utc::now().timestamp();
    let model = payload
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");

    let created_ev = json!({
        "type": "response.created",
        "sequence_number": 0,
        "response": {
            "id": &response_id,
            "object": "response",
            "created_at": created_at,
            "status": "in_progress",
            "background": false,
            "error": null,
            "output": [],
            "model": model,
        }
    });

    let completed_ev = json!({
        "type": "response.completed",
        "sequence_number": 1,
        "response": {
            "id": &response_id,
            "object": "response",
            "created_at": created_at,
            "status": "completed",
            "background": false,
            "error": null,
            "output": [],
            "usage": {
                "input_tokens": 0,
                "input_tokens_details": {
                    "cached_tokens": 0
                },
                "output_tokens": 0,
                "output_tokens_details": {
                    "reasoning_tokens": 0
                },
                "total_tokens": 0
            },
            "model": model,
        }
    });

    let mut normalized = history_without_inline_media(payload);
    if let Some(obj) = normalized.as_object_mut() {
        obj.remove("type");
        obj.remove("generate");
    }
    state.last_request = Some(normalized);
    state.last_response_output = json!([]);
    state.last_response_id = response_id;
    state.last_response_pending_tool_call_ids = Vec::new();

    (created_ev, completed_ev)
}

pub(super) fn normalize_responses_websocket_request(
    mut payload: Value,
    state: &mut WebsocketSessionState,
) -> Result<Value, String> {
    let event_type = payload
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    match event_type.as_str() {
        "response.create" => {
            if state.last_request.is_none() {
                if let Some(obj) = payload.as_object_mut() {
                    obj.remove("type");
                    obj.insert("stream".to_string(), Value::Bool(true));
                    if !obj.contains_key("input") {
                        obj.insert("input".to_string(), json!([]));
                    }
                }
                let model_name = payload.get("model").and_then(|v| v.as_str()).unwrap_or("");
                if model_name.is_empty() {
                    return Err("missing model in response.create request".to_string());
                }
                validate_responses_input_image_limits(payload.get("input"))?;
                state.last_request = Some(history_without_inline_media(&payload));
                Ok(payload)
            } else {
                normalize_response_subsequent_request(payload, state)
            }
        }
        "response.append" => normalize_response_subsequent_request(payload, state),
        _ => Err(format!(
            "unsupported websocket request type: {}",
            event_type
        )),
    }
}

fn normalize_response_subsequent_request(
    mut payload: Value,
    state: &mut WebsocketSessionState,
) -> Result<Value, String> {
    if state.last_request.is_none() {
        return Err("websocket request received before response.create".to_string());
    }
    validate_responses_input_image_limits(payload.get("input"))?;

    // [FIX] 拦截 compaction 和完整历史替换事件
    if should_replace_websocket_transcript(&payload) {
        if let Some(obj) = payload.as_object_mut() {
            obj.remove("type");
            obj.remove("previous_response_id");
            obj.insert("stream".to_string(), Value::Bool(true));
        }
        state.last_request = Some(history_without_inline_media(&payload));
        return Ok(payload);
    }

    // [FIX] 始终走完整的 merge 逻辑，废弃 transcript replacement 分支
    // 旧逻辑在检测到 function_call/assistant 时直接替换整个历史，导致多轮对话历史丢失
    // 正确做法：last_request.input + last_response_output + new payload.input 全部合并
    let mut last_request = state.last_request.take().expect("checked above");
    let mut merged_input = last_request
        .as_object_mut()
        .and_then(|obj| obj.remove("input"))
        .and_then(|value| match value {
            Value::Array(items) => Some(items),
            _ => None,
        })
        .unwrap_or_default();

    // 上一轮请求的 input 已按所有权移入 merged_input。
    // 2. 上一轮 response 的 output items（assistant 回复、工具调用等）
    if let Value::Array(items) = std::mem::take(&mut state.last_response_output) {
        merged_input.extend(items);
    }

    // 3. 本轮新的 input items（用户消息、工具调用结果等）
    let current_input = payload
        .as_object_mut()
        .and_then(|obj| obj.remove("input"))
        .and_then(|value| match value {
            Value::Array(items) => Some(items),
            _ => None,
        })
        .unwrap_or_default();
    for item in current_input {
        let t = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if t == "compaction" || t == "compaction_summary" {
            continue;
        }
        if t == "function_call_output" || t == "custom_tool_call_output" {
            if let Some(call_id) = item.get("call_id").and_then(|v| v.as_str()) {
                state
                    .last_response_pending_tool_call_ids
                    .retain(|x| x != call_id);
            }
        }
        merged_input.push(item);
    }

    repair_tool_calls(&mut merged_input, &state.tool_call_cache);

    let deduped = dedupe_function_calls_by_call_id(dedupe_input_items_by_id(merged_input));

    if let Some(obj) = payload.as_object_mut() {
        obj.remove("type");
        obj.remove("previous_response_id");
        obj.insert("input".to_string(), Value::Array(deduped));
        if !obj.contains_key("model") {
            if let Some(model) = last_request.get_mut("model").map(Value::take) {
                obj.insert("model".to_string(), model);
            }
        }
        if !obj.contains_key("instructions") {
            if let Some(instructions) = last_request.get_mut("instructions").map(Value::take) {
                obj.insert("instructions".to_string(), instructions);
            }
        }
        if !obj.contains_key("tools") {
            if let Some(tools) = last_request.get_mut("tools").map(Value::take) {
                obj.insert("tools".to_string(), tools);
            }
        }
        if !obj.contains_key("tool_choice") {
            if let Some(tool_choice) = last_request.get_mut("tool_choice").map(Value::take) {
                obj.insert("tool_choice".to_string(), tool_choice);
            }
        }
        obj.insert("stream".to_string(), Value::Bool(true));
    }
    state.last_request = Some(history_without_inline_media(&payload));
    Ok(payload)
}

fn should_replace_websocket_transcript(payload: &Value) -> bool {
    let previous_response_id = payload
        .get("previous_response_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !previous_response_id.is_empty() {
        return false;
    }
    if let Some(input_array) = payload.get("input").and_then(|v| v.as_array()) {
        for item in input_array {
            let item_type = responses_input_item_type(&item).to_string();
            if item_type == "function_call" || item_type == "custom_tool_call" {
                return true;
            }
            if item_type == "message" {
                let role = item.get("role").and_then(|v| v.as_str()).unwrap_or("");
                if role == "assistant" {
                    return true;
                }
            }
        }
    }
    false
}

fn dedupe_input_items_by_id(items: Vec<Value>) -> Vec<Value> {
    use std::collections::{HashMap, HashSet};
    let mut referenced_call_ids = HashSet::new();
    for item in &items {
        let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if item_type == "function_call_output" || item_type == "custom_tool_call_output" {
            if let Some(call_id) = item.get("call_id").and_then(|v| v.as_str()) {
                if !call_id.is_empty() {
                    referenced_call_ids.insert(call_id.to_string());
                }
            }
        }
    }

    let mut keep_map: HashMap<String, (usize, bool)> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        let item_id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if item_id.is_empty() {
            continue;
        }
        let call_id = item.get("call_id").and_then(|v| v.as_str()).unwrap_or("");
        let is_referenced = !call_id.is_empty() && referenced_call_ids.contains(call_id);
        if let Some(&(_existing_idx, existing_referenced)) = keep_map.get(item_id) {
            if is_referenced || !existing_referenced {
                keep_map.insert(item_id.to_string(), (idx, is_referenced));
            }
        } else {
            keep_map.insert(item_id.to_string(), (idx, is_referenced));
        }
    }

    let mut keep_indices = HashSet::new();
    for (_, (idx, _)) in keep_map {
        keep_indices.insert(idx);
    }

    let mut filtered = Vec::new();
    for (idx, item) in items.into_iter().enumerate() {
        let item_id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
        if !item_id.is_empty() {
            if !keep_indices.contains(&idx) {
                continue;
            }
        }
        filtered.push(item);
    }
    filtered
}

fn dedupe_function_calls_by_call_id(items: Vec<Value>) -> Vec<Value> {
    use std::collections::HashSet;
    let mut seen_call_ids = HashSet::new();
    let mut filtered = Vec::new();
    for item in items {
        let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if item_type == "function_call" || item_type == "custom_tool_call" {
            if let Some(call_id) = item.get("call_id").and_then(|v| v.as_str()) {
                if !call_id.is_empty() {
                    if seen_call_ids.contains(call_id) {
                        continue;
                    }
                    seen_call_ids.insert(call_id.to_string());
                }
            }
        }
        filtered.push(item);
    }
    filtered
}

fn repair_tool_calls(
    input_items: &mut Vec<Value>,
    tool_call_cache: &std::collections::HashMap<String, Value>,
) {
    let mut call_present = std::collections::HashSet::new();
    for item in input_items.iter() {
        let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if item_type == "function_call" || item_type == "custom_tool_call" {
            if let Some(call_id) = item.get("call_id").and_then(|v| v.as_str()) {
                call_present.insert(call_id.to_string());
            }
        }
    }

    let mut new_items = Vec::new();
    let mut inserted = std::collections::HashSet::new();
    for item in input_items.drain(..) {
        let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if item_type == "function_call_output" || item_type == "custom_tool_call_output" {
            if let Some(call_id) = item.get("call_id").and_then(|v| v.as_str()) {
                if !call_id.is_empty()
                    && !call_present.contains(call_id)
                    && !inserted.contains(call_id)
                {
                    if let Some(cached_call) = tool_call_cache.get(call_id) {
                        new_items.push(cached_call.clone());
                        inserted.insert(call_id.to_string());
                    }
                }
            }
        }
        new_items.push(item);
    }
    *input_items = new_items;
}

pub(super) fn convert_codex_to_openai_request(mut body: Value) -> Value {
    merge_additional_tools_from_input(&mut body);
    let instructions = body
        .get("instructions")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let interaction_ledger = codex_ledger_from_body(&body);
    let input_items = body
        .as_object_mut()
        .and_then(|obj| obj.remove("input"))
        .map(|value| match value {
            Value::Array(items) => items,
            Value::String(text) => vec![json!({
                "type": "message",
                "role": "user",
                "content": text
            })],
            other => vec![json!({
                "type": "message",
                "role": "user",
                "content": other
            })],
        })
        .unwrap_or_default();

    let mut messages = Vec::new();
    if !instructions.is_empty() {
        messages.push(json!({ "role": "system", "content": instructions }));
    }

    let mut call_id_to_name = std::collections::HashMap::new();
    let mut skipped_incomplete_custom_call_ids = std::collections::HashSet::new();

    {
        for item in &input_items {
            let item_type = responses_input_item_type(item);
            if item_type == "custom_tool_call"
                && item.get("status").and_then(|v| v.as_str()) == Some("incomplete")
            {
                if let Some(call_id) = item
                    .get("call_id")
                    .and_then(|v| v.as_str())
                    .or_else(|| item.get("id").and_then(|v| v.as_str()))
                {
                    skipped_incomplete_custom_call_ids.insert(call_id.to_string());
                }
                continue;
            }
            match item_type {
                "function_call" | "custom_tool_call" | "local_shell_call" | "web_search_call" => {
                    let call_id = item
                        .get("call_id")
                        .and_then(|v| v.as_str())
                        .or_else(|| item.get("id").and_then(|v| v.as_str()))
                        .unwrap_or("unknown");
                    let name = if item_type == "local_shell_call" {
                        "local_shell_call".to_string()
                    } else if item_type == "web_search_call" {
                        "web_search_call".to_string()
                    } else {
                        responses_qualified_tool_name(item).unwrap_or_else(|| "unknown".to_string())
                    };
                    call_id_to_name.insert(call_id.to_string(), name);
                }
                _ => {}
            }
        }
    }

    {
        for mut item in input_items {
            let item_type = responses_input_item_type(&item).to_string();
            if item_type == "custom_tool_call"
                && item.get("status").and_then(|v| v.as_str()) == Some("incomplete")
            {
                continue;
            }
            match item_type.as_str() {
                "message" => {
                    let role = item
                        .get("role")
                        .and_then(Value::as_str)
                        .unwrap_or("user")
                        .to_string();
                    let (text_parts, image_parts) = responses_message_parts(&mut item);
                    let joined_text = text_parts.join("\n");
                    if is_codex_transcript_only_assistant_message(&item, &joined_text) {
                        continue;
                    }

                    if role == "assistant"
                        && joined_text.trim().is_empty()
                        && image_parts.is_empty()
                    {
                        continue;
                    }

                    if image_parts.is_empty() {
                        let content = strip_codex_step_markers(&joined_text);
                        messages.push(json!({ "role": role, "content": content }));
                    } else {
                        let mut content_blocks = Vec::new();
                        let clean_text = strip_codex_step_markers(&joined_text);
                        if !clean_text.is_empty() {
                            content_blocks.push(json!({ "type": "text", "text": clean_text }));
                        }
                        content_blocks.extend(image_parts);
                        messages.push(json!({ "role": role, "content": content_blocks }));
                    }
                }
                "function_call" | "custom_tool_call" | "local_shell_call" | "web_search_call" => {
                    let mut name = responses_qualified_tool_name(&item)
                        .unwrap_or_else(|| "unknown".to_string());
                    let mut args_str = item
                        .get("arguments")
                        .and_then(|v| v.as_str())
                        .unwrap_or("{}")
                        .to_string();
                    let call_id = item
                        .get("call_id")
                        .and_then(|v| v.as_str())
                        .or_else(|| item.get("id").and_then(|v| v.as_str()))
                        .unwrap_or("unknown");

                    if item_type == "custom_tool_call" {
                        if let Some(input) = item.get("input").and_then(|v| v.as_str()) {
                            args_str = serde_json::to_string(&json!({ "input": input }))
                                .unwrap_or_else(|_| "{}".to_string());
                        }
                    } else if item_type == "local_shell_call" || name == "local_shell_call" {
                        name = "shell".to_string();
                        if let Some(action) = item.get("action") {
                            if let Some(exec) = action.get("exec") {
                                let mut args_obj = serde_json::Map::new();
                                if let Some(cmd) = exec.get("command") {
                                    let cmd_val = if cmd.is_string() {
                                        json!([cmd])
                                    } else {
                                        cmd.clone()
                                    };
                                    args_obj.insert("command".to_string(), cmd_val);
                                }
                                if let Some(wd) =
                                    exec.get("working_directory").or(exec.get("workdir"))
                                {
                                    args_obj.insert("workdir".to_string(), wd.clone());
                                }
                                args_str = serde_json::to_string(&args_obj)
                                    .unwrap_or_else(|_| "{}".to_string());
                            }
                        }
                    } else if item_type == "web_search_call" || name == "web_search_call" {
                        name = "google_search".to_string();
                        if let Some(action) = item.get("action") {
                            let mut args_obj = serde_json::Map::new();
                            if let Some(q) = action.get("query") {
                                args_obj.insert("query".to_string(), q.clone());
                            }
                            args_str = serde_json::to_string(&args_obj)
                                .unwrap_or_else(|_| "{}".to_string());
                        }
                    }

                    messages.push(json!({
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": { "name": name, "arguments": args_str }
                        }]
                    }));
                }
                "function_call_output" | "custom_tool_call_output" => {
                    let call_id = item
                        .get("call_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    if item_type == "custom_tool_call_output"
                        && skipped_incomplete_custom_call_ids.contains(&call_id)
                    {
                        tracing::warn!(
                            "Skipping output for incomplete custom tool call {}",
                            call_id
                        );
                        continue;
                    }
                    let (mut output_str, output_media) = responses_tool_output_parts(&mut item);

                    let name = match call_id_to_name.get(&call_id).cloned().or_else(|| {
                        get_cached_tool_call(&call_id)
                            .and_then(|v| responses_qualified_tool_name(&v))
                    }) {
                        Some(name) => name,
                        None if item_type == "custom_tool_call_output" => {
                            tracing::warn!(
                                "Skipping orphan custom_tool_call_output for unknown call_id {}",
                                call_id
                            );
                            continue;
                        }
                        None => "shell".to_string(),
                    };

                    output_str = strip_codex_step_markers(&output_str);
                    let output_content =
                        build_responses_tool_output_content(output_str, output_media);

                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "name": name,
                        "content": output_content
                    }));
                }
                _ => {}
            }
        }
    }

    let dropped = drop_leading_orphan_tool_history(&mut messages);
    if dropped > 0 {
        tracing::warn!(
            dropped_messages = dropped,
            "[Responses Compat] Dropped leading orphan websocket tool history"
        );
    }
    if rewrite_terminal_assistant_prefill(&mut messages) {
        tracing::debug!(
            "[Responses Compat] Rewrote websocket terminal assistant text prefill as user input"
        );
    }

    if let Some(obj) = body.as_object_mut() {
        obj.insert("messages".to_string(), Value::Array(messages));
        if let Some(ledger) = interaction_ledger {
            obj.insert("_interaction_ledger".to_string(), json!(ledger));
        }
        obj.remove("input");
        obj.remove("instructions");
    }
    body
}

pub(super) struct TranslationState {
    pub(super) response_id: String,
    pub(super) item_id: String,
    pub(super) message_output_index: Option<u32>,
    pub(super) next_output_index: u32,
    pub(super) tool_output_indices: std::collections::HashMap<u32, u32>,
    pub(super) message_item_added: bool,
    pub(super) content_part_added: bool,
    pub(super) accumulated_text: String,
    pub(super) tool_calls: std::collections::HashMap<u32, (String, String, String, String)>,
    pub(super) tool_calls_added: std::collections::HashSet<u32>,
    pub(super) custom_tool_names: std::collections::HashSet<String>,
}

async fn send_ws_event(socket: &mut WebSocket, ws_events: &mut Vec<Value>, event: &Value) {
    ws_events.push(event.clone());
    let _ = socket.send(Message::Text(event.to_string())).await;
}

pub(super) fn collect_openai_chunk_ws_events(
    chunk: &Value,
    state: &mut TranslationState,
) -> Vec<Value> {
    let mut events = Vec::new();
    if let Some(choices) = chunk.get("choices").and_then(|c| c.as_array()) {
        for choice in choices {
            if let Some(delta) = choice.get("delta") {
                if let Some(reasoning) = delta.get("reasoning_content").and_then(|v| v.as_str()) {
                    if !reasoning.is_empty() {
                        let message_output_index = match state.message_output_index {
                            Some(idx) => idx,
                            None => {
                                let idx = state.next_output_index;
                                state.next_output_index += 1;
                                state.message_output_index = Some(idx);
                                idx
                            }
                        };
                        events.push(json!({
                            "type": "response.reasoning_summary_text.delta",
                            "sequence_number": 0,
                            "item_id": &state.item_id,
                            "output_index": message_output_index,
                            "summary_index": 0,
                            "delta": reasoning
                        }));

                        if !state.message_item_added {
                            events.push(json!({
                                "type": "response.output_item.added",
                                "output_index": message_output_index,
                                "item": {
                                    "id": &state.item_id,
                                    "type": "message",
                                    "role": "assistant",
                                    "phase": "commentary",
                                    "status": "in_progress",
                                    "content": []
                                }
                            }));
                            events.push(json!({
                                "type": "response.content_part.added",
                                "item_id": &state.item_id,
                                "output_index": message_output_index,
                                "content_index": 0,
                                "part": {
                                    "type": "output_text",
                                    "text": ""
                                }
                            }));
                            state.message_item_added = true;
                            state.content_part_added = true;
                        }

                        events.push(json!({
                            "type": "response.output_text.delta",
                            "item_id": &state.item_id,
                            "output_index": message_output_index,
                            "content_index": 0,
                            "delta": reasoning
                        }));
                        state.accumulated_text.push_str(reasoning);
                    }
                }

                if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
                    if !content.is_empty() {
                        let message_output_index = match state.message_output_index {
                            Some(idx) => idx,
                            None => {
                                let idx = state.next_output_index;
                                state.next_output_index += 1;
                                state.message_output_index = Some(idx);
                                idx
                            }
                        };
                        if !state.message_item_added {
                            events.push(json!({
                                "type": "response.output_item.added",
                                "output_index": message_output_index,
                                "item": {
                                    "id": &state.item_id,
                                    "type": "message",
                                    "role": "assistant",
                                    "phase": "commentary",
                                    "status": "in_progress",
                                    "content": []
                                }
                            }));
                            events.push(json!({
                                "type": "response.content_part.added",
                                "item_id": &state.item_id,
                                "output_index": message_output_index,
                                "content_index": 0,
                                "part": {
                                    "type": "output_text",
                                    "text": ""
                                }
                            }));
                            state.message_item_added = true;
                            state.content_part_added = true;
                        }

                        events.push(json!({
                            "type": "response.output_text.delta",
                            "item_id": &state.item_id,
                            "output_index": message_output_index,
                            "content_index": 0,
                            "delta": content
                        }));
                        state.accumulated_text.push_str(content);
                    }
                }

                if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                    for tc in tool_calls {
                        let tc_idx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                        let tc_id = tc.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let tc_name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let tc_args = tc
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");

                        if !tc_id.is_empty() || !tc_name.is_empty() {
                            let tool_item_id =
                                format!("item-{}", &Uuid::new_v4().to_string()[..16]);
                            let call_id = if tc_id.is_empty() {
                                format!("call_{}", &Uuid::new_v4().to_string()[..16])
                            } else {
                                tc_id.to_string()
                            };
                            state.tool_calls.insert(
                                tc_idx,
                                (
                                    tool_item_id,
                                    call_id.clone(),
                                    tc_name.to_string(),
                                    String::new(),
                                ),
                            );
                            if !tc_name.is_empty() {
                                // 临时插入一个包含 name 的 Value，最终会被 finalize_ws_events 里的完整 Value 覆盖
                                insert_cached_tool_call(call_id, json!({ "name": tc_name }));
                            }
                        }

                        if let Some((tool_item_id, call_id, name, args)) =
                            state.tool_calls.get_mut(&tc_idx)
                        {
                            args.push_str(tc_args);
                            let tool_output_index = match state.tool_output_indices.get(&tc_idx) {
                                Some(idx) => *idx,
                                None => {
                                    let idx = state.next_output_index;
                                    state.next_output_index += 1;
                                    state.tool_output_indices.insert(tc_idx, idx);
                                    idx
                                }
                            };
                            let (actual_name, namespace) = split_namespace_tool_name(name);
                            let is_custom_tool = crate::proxy::mappers::openai::is_custom_tool_name(
                                name,
                                &actual_name,
                                &state.custom_tool_names,
                            );

                            if !state.tool_calls_added.contains(&tc_idx) {
                                let mut item_obj = serde_json::json!({
                                    "id": tool_item_id,
                                    "type": if is_custom_tool { "custom_tool_call" } else { "function_call" },
                                    "status": "in_progress",
                                    "name": actual_name,
                                    "call_id": call_id,
                                });
                                if is_custom_tool {
                                    item_obj["input"] = json!("");
                                } else {
                                    item_obj["arguments"] = json!("");
                                }
                                if let Some(ns) = namespace {
                                    item_obj["namespace"] = json!(ns);
                                }
                                events.push(json!({
                                    "type": "response.output_item.added",
                                    "output_index": tool_output_index,
                                    "item": item_obj
                                }));
                                state.tool_calls_added.insert(tc_idx);
                            }

                            if !is_custom_tool && !tc_args.is_empty() {
                                events.push(json!({
                                    "type": "response.function_call_arguments.delta",
                                    "item_id": tool_item_id,
                                    "output_index": tool_output_index,
                                    "delta": tc_args
                                }));
                            }
                        }
                    }
                }
            }
        }
    }
    events
}

async fn translate_openai_chunk_to_ws(
    chunk: &Value,
    state: &mut TranslationState,
    socket: &mut WebSocket,
    ws_events: &mut Vec<Value>,
) {
    let events = collect_openai_chunk_ws_events(chunk, state);
    for event in &events {
        send_ws_event(socket, ws_events, event).await;
    }
}

pub(super) fn collect_ws_finalize_events(
    state: &mut TranslationState,
    session_state: &mut WebsocketSessionState,
) -> (Vec<Value>, Value) {
    let mut events = Vec::new();
    let mut output_items = Vec::new();
    let mut tool_keys: Vec<u32> = state.tool_calls.keys().cloned().collect();
    tool_keys.sort();

    for tc_idx in tool_keys {
        if let Some((tool_item_id, call_id, name, args)) = state.tool_calls.get(&tc_idx) {
            let tool_output_index = match state.tool_output_indices.get(&tc_idx) {
                Some(idx) => *idx,
                None => {
                    let idx = state.next_output_index;
                    state.next_output_index += 1;
                    state.tool_output_indices.insert(tc_idx, idx);
                    idx
                }
            };
            let (actual_name, namespace) = split_namespace_tool_name(name);
            let is_custom_tool = crate::proxy::mappers::openai::is_custom_tool_name(
                name,
                &actual_name,
                &state.custom_tool_names,
            );
            let final_payload = if is_custom_tool {
                crate::proxy::mappers::openai::extract_custom_tool_input(args)
            } else {
                args.clone()
            };

            if is_custom_tool {
                if !final_payload.is_empty() {
                    events.push(json!({
                        "type": "response.custom_tool_call_input.delta",
                        "item_id": tool_item_id,
                        "output_index": tool_output_index,
                        "call_id": call_id,
                        "delta": &final_payload
                    }));
                }
                events.push(json!({
                    "type": "response.custom_tool_call_input.done",
                    "item_id": tool_item_id,
                    "output_index": tool_output_index,
                    "call_id": call_id,
                    "input": &final_payload
                }));
            } else {
                events.push(json!({
                    "type": "response.function_call_arguments.done",
                    "item_id": tool_item_id,
                    "output_index": tool_output_index,
                    "arguments": &final_payload
                }));
            }

            let mut item_obj = serde_json::json!({
                "id": tool_item_id,
                "type": if is_custom_tool { "custom_tool_call" } else { "function_call" },
                "status": "completed",
                "name": actual_name,
                "call_id": call_id,
            });
            if is_custom_tool {
                item_obj["input"] = json!(&final_payload);
            } else {
                item_obj["arguments"] = json!(&final_payload);
            }
            if let Some(ns) = namespace {
                item_obj["namespace"] = json!(ns);
            }

            events.push(json!({
                "type": "response.output_item.done",
                "output_index": tool_output_index,
                "item": item_obj
            }));

            let tc_val = item_obj.clone();

            session_state.insert_tool_call(call_id.clone(), tc_val.clone());
            insert_cached_tool_call(call_id.clone(), tc_val.clone());
            output_items.push(tc_val);
        }
    }

    if state.message_item_added {
        let message_output_index = state.message_output_index.unwrap_or(0);
        events.push(json!({
            "type": "response.output_text.done",
            "item_id": &state.item_id,
            "output_index": message_output_index,
            "content_index": 0,
            "text": &state.accumulated_text
        }));
        events.push(json!({
            "type": "response.content_part.done",
            "item_id": &state.item_id,
            "output_index": message_output_index,
            "content_index": 0,
            "part": {
                "type": "output_text",
                "text": &state.accumulated_text
            }
        }));
        events.push(json!({
            "type": "response.output_item.done",
            "output_index": message_output_index,
            "item": {
                "id": &state.item_id,
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "status": "completed",
                "content": [{
                    "type": "output_text",
                    "text": &state.accumulated_text
                }]
            }
        }));

        output_items.push(json!({
            "id": &state.item_id,
            "type": "message",
            "role": "assistant",
            "phase": "final_answer",
            "status": "completed",
            "content": [{
                "type": "output_text",
                "text": &state.accumulated_text
            }]
        }));
    }

    events.push(json!({
        "type": "response.completed",
        "response": {
            "id": &state.response_id,
            "object": "response",
            "status": "completed",
            "output": output_items
        }
    }));

    (events, json!(output_items))
}

async fn finalize_ws_events(
    state: &mut TranslationState,
    socket: &mut WebSocket,
    session_state: &mut WebsocketSessionState,
    ws_events: &mut Vec<Value>,
) -> Value {
    let (events, output_items) = collect_ws_finalize_events(state, session_state);
    for event in &events {
        send_ws_event(socket, ws_events, event).await;
    }
    output_items
}
