// OpenAI Images API Handlers (/v1/images/generations, /v1/images/edits, chat-to-image)
use super::*;

/// OpenAI Images API: POST /v1/images/generations
/// 处理图像生成请求，转换为 Gemini API 格式
pub async fn handle_chat_redirection(
    State(state): State<AppState>,
    headers: HeaderMap,
    upstream_recorder: Option<
        axum::extract::Extension<crate::proxy::monitor::UpstreamRequestBodyHolder>,
    >,
    Json(body): Json<Value>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    handle_chat_completions(State(state), headers, upstream_recorder, None, Json(body)).await
}

pub(super) async fn intercept_chat_to_image(
    state: AppState,
    headers: HeaderMap,
    tenant_id: Option<String>,
    allowed_accounts: Option<std::collections::HashSet<String>>,
    body: Value,
    model_name: &str,
) -> Result<Response, (StatusCode, String)> {
    // 1. Extract prompt from messages
    let mut prompt = String::new();
    if let Some(messages) = body.get("messages").and_then(|v| v.as_array()) {
        for msg in messages {
            if msg.get("role").and_then(|v| v.as_str()) == Some("user") {
                if let Some(content) = msg.get("content") {
                    if let Some(s) = content.as_str() {
                        prompt = s.to_string();
                    } else if let Some(arr) = content.as_array() {
                        for part in arr {
                            if part.get("type").and_then(|v| v.as_str()) == Some("text") {
                                prompt.push_str(
                                    part.get("text").and_then(|v| v.as_str()).unwrap_or(""),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    if prompt.is_empty() {
        prompt = "A beautiful painting".to_string(); // fallback
    }

    let is_stream = body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // 2. Call internal image generator
    let img_req = json!({
        "prompt": prompt,
        "model": model_name,
        "n": 1,
        "response_format": "url"
    });

    match handle_images_generations_internal(state, headers, tenant_id, allowed_accounts, img_req)
        .await
    {
        Ok((email, img_res)) => {
            // Extract URL
            let mut img_markdown = String::new();
            if let Some(data) = img_res.get("data").and_then(|v| v.as_array()) {
                for item in data {
                    if let Some(url) = item.get("url").and_then(|v| v.as_str()) {
                        img_markdown.push_str(&format!("![Generated Image]({})\n\n", url));
                    }
                }
            }

            if img_markdown.is_empty() {
                img_markdown = "Failed to extract image URL from generation result.".to_string();
            }

            // 3. Construct Chat Completion Response
            if is_stream {
                use axum::body::Body;

                let chunk = json!({
                    "id": format!("chatcmpl-img-{}", uuid::Uuid::new_v4()),
                    "object": "chat.completion.chunk",
                    "created": chrono::Utc::now().timestamp(),
                    "model": model_name,
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "content": img_markdown
                        },
                        "finish_reason": null
                    }]
                });

                let done_chunk = json!({
                    "id": format!("chatcmpl-img-{}", uuid::Uuid::new_v4()),
                    "object": "chat.completion.chunk",
                    "created": chrono::Utc::now().timestamp(),
                    "model": model_name,
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "stop"
                    }]
                });

                let sse_data = format!(
                    "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    chunk.to_string(),
                    done_chunk.to_string()
                );

                let body = Body::from(sse_data);
                Ok(Response::builder()
                    .header("Content-Type", "text/event-stream")
                    .header("Cache-Control", "no-cache")
                    .header("X-Account-Email", email)
                    .body(body)
                    .unwrap())
            } else {
                let resp = json!({
                    "id": format!("chatcmpl-img-{}", uuid::Uuid::new_v4()),
                    "object": "chat.completion",
                    "created": chrono::Utc::now().timestamp(),
                    "model": model_name,
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": img_markdown
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 }
                });

                Ok((
                    StatusCode::OK,
                    [("X-Account-Email", email.as_str())],
                    Json(resp),
                )
                    .into_response())
            }
        }
        Err((status, msg, _email)) => Err((status, msg)),
    }
}

pub async fn handle_images_generations(
    State(state): State<AppState>,
    headers: HeaderMap,
    user_identity: Option<
        axum::extract::Extension<crate::proxy::middleware::auth::UserTokenIdentity>,
    >,
    Json(body): Json<Value>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let req_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("gemini-3.1-flash-image");
    let mapped_model = state.custom_mapping.read().await.get(req_model).cloned();
    if let Err(rejection) = crate::proxy::handlers::common::enforce_token_model_access(
        user_identity.as_ref().map(|e| &e.0),
        req_model,
        mapped_model.as_deref(),
        "openai",
        None,
    ) {
        return Ok(rejection);
    }

    match handle_images_generations_internal(
        state,
        headers,
        user_identity
            .as_ref()
            .map(|identity| identity.token_id.clone()),
        user_identity
            .as_ref()
            .and_then(|id| id.allowed_accounts())
            .cloned(),
        body,
    )
    .await
    {
        Ok((email_header, openai_response)) => Ok((
            StatusCode::OK,
            [("X-Account-Email", email_header.as_str())],
            Json(openai_response),
        )
            .into_response()),
        // Attach the attempted account to error responses too, so the traffic log shows
        // which account the failed (e.g. 502/503) image request used.
        Err((status, msg, email_opt)) => {
            let email = email_opt.unwrap_or_default();
            Ok((status, [("X-Account-Email", email)], msg).into_response())
        }
    }
}

pub async fn handle_images_generations_internal(
    state: AppState,
    headers: HeaderMap,
    tenant_id: Option<String>,
    allowed_accounts: Option<std::collections::HashSet<String>>,
    body: Value,
) -> Result<(String, Value), (StatusCode, String, Option<String>)> {
    // 1. 解析请求参数
    let prompt = body.get("prompt").and_then(|v| v.as_str()).ok_or((
        StatusCode::BAD_REQUEST,
        "Missing 'prompt' field".to_string(),
        None,
    ))?;
    let affinity_key = crate::proxy::thinking_store::SessionScope::resolve(
        &headers,
        Some(&body),
        None,
        prompt,
        tenant_id.as_deref(),
    )
    .affinity_key;

    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("gemini-3.1-flash-image");

    // [MODEL GATE] 生图入口做存在性校验（不做整池配额检查，避免与文本配额桶误杀）：
    // 不存在 / 已下线 → 404 model not exist，属于网关自答，不进入选号与账号惩罚。
    if let Some((status, reason)) =
        crate::proxy::common::model_gate::gate_inbound_model_exists_scoped(
            Some(model),
            &state.custom_mapping,
            &state.token_manager,
            allowed_accounts.as_ref(),
        )
        .await
        .rejection()
    {
        return Err((status, reason.to_string(), None));
    }

    let n = body.get("n").and_then(|v| v.as_u64()).unwrap_or(1) as usize;

    let size = body.get("size").and_then(|v| v.as_str());

    let response_format = body
        .get("response_format")
        .and_then(|v| v.as_str())
        .unwrap_or("b64_json");

    let quality = body.get("quality").and_then(|v| v.as_str());

    let image_size = generation_image_size_param(&body)
        .map_err(|message| (StatusCode::BAD_REQUEST, message, None))?;

    let style = body
        .get("style")
        .and_then(|v| v.as_str())
        .unwrap_or("vivid");

    // Canvas compatibility extension: OpenAI's standard generations endpoint does not define
    // this top-level field. Accept only inline data:image URLs and never fetch remote URLs.
    let input_images = parse_generation_input_images(body.get("image"))
        .map_err(|message| (StatusCode::BAD_REQUEST, message, None))?;

    info!(
        model = model,
        image_count = input_images.len(),
        n = n,
        size = size.unwrap_or("auto"),
        quality = quality.unwrap_or("auto"),
        style = style,
        "[Images] Received generation request"
    );

    // 2. 使用 common_utils 解析图片配置（统一逻辑，支持动态计算宽高比和 quality 映射）
    let (image_config, clean_model_name) =
        crate::proxy::mappers::common_utils::try_parse_image_config_with_params(
            model, size, quality, image_size,
        )
        .map_err(|message| (StatusCode::BAD_REQUEST, message, None))?;

    // 3. Prompt Enhancement（保留原有逻辑）
    let mut final_prompt = prompt.to_string();
    if quality == Some("hd") {
        final_prompt.push_str(", (high quality, highly detailed, 4k resolution, hdr)");
    }
    match style {
        "vivid" => final_prompt.push_str(", (vivid colors, dramatic lighting, rich details)"),
        "natural" => final_prompt.push_str(", (natural lighting, realistic, photorealistic)"),
        _ => {}
    }
    let contents_parts = build_image_contents(final_prompt, &input_images, None);

    // 4. 并发发送请求
    // 注意：不再在外部获取 Token，而是移入 Task 内部并在重试时获取
    let upstream = state.upstream.clone();
    let text_scheduler = state.text_scheduler.clone();
    let mut text_permit: Option<crate::proxy::text_scheduler::TextPermit> = None;
    let token_manager = state.token_manager.clone();
    let image_scheduler = state.image_scheduler.clone();
    let text_scheduler = state.text_scheduler.clone();
    let request_timeout = state.request_timeout;
    let max_pool_size = token_manager.len();
    // [FIX #3485] 自适应多账号池与单账号退避最大重试次数 (单账号3次，多账号整池两轮)
    let max_attempts = crate::proxy::handlers::common::calculate_max_retry_attempts(max_pool_size);

    // [Pipeline Budget] JoinSet 子任务不会继承 task_local：在 spawn 前捕获请求上下文，
    // 并在子任务内恢复，否则图片链路既没有 270s 总预算，也不会被大 body 重放护栏计数。
    let request_budget = crate::proxy::pipeline::budget::current();

    let mut tasks = JoinSet::new();

    // Track the last account actually attempted, so error responses (502/503) can be
    // attributed to an account in the traffic log instead of showing "(none)".
    let attempted_account = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));

    for _ in 0..n {
        let upstream = upstream.clone();
        let token_manager = token_manager.clone();
        let request_budget = request_budget.as_ref().map(|ctx| ctx.fork());
        let contents_parts = contents_parts.clone();
        let image_config = image_config.clone(); // 使用解析后的完整配置
        let _response_format = response_format.to_string();

        let model_to_use = clean_model_name.clone();
        let attempted_account = attempted_account.clone();
        let image_scheduler = image_scheduler.clone();
        let affinity_key = affinity_key.clone();
        let allowed_accounts = allowed_accounts.clone();

        tasks.spawn(async move {
            let mut image_permit = None;
    let mut text_permit: Option<crate::proxy::text_scheduler::TextPermit> = None;
            let mut last_error = String::new();
            let mut force_rotate = false;
            let mut retry_state = RequestRetryState::default();
            let mut retry_credentials: Option<(String, String, String, String, u64)> = None;
            let mut failure_statuses = FailureStatusTracker::default();
            let mut used_attempts = 0;

            while let Some(attempt) = next_rotation_attempt(
                &mut used_attempts,
                max_attempts,
                retry_credentials.is_some(),
            ) {
                if crate::proxy::pipeline::terminal::gate_exhausted(
                    "openai_images",
                    attempt + 1,
                    &mut failure_statuses,
                    &mut last_error,
                ) {
                    break;
                }
                let (access_token, project_id, email, account_id, _wait_ms) =
                    if let Some(credentials) = retry_credentials.take() {
                        credentials
                    } else {
                        drop(image_permit.take());
                        match token_manager
                            .get_image_token_scoped(
                                force_rotate,
                                Some(&affinity_key),
                                &model_to_use,
                                &image_scheduler,
                                request_timeout,
                                allowed_accounts.as_ref(),
                            )
                            .await
                        {
                            Ok((
                                access_token,
                                project_id,
                                email,
                                account_id,
                                wait_ms,
                                permit,
                            )) => {
                                image_permit = Some(permit);
                                (access_token, project_id, email, account_id, wait_ms)
                            }
                            Err((status, e)) => {
                                last_error = format!("Token error: {}", e);
                                failure_statuses.record(status);
                                if status == StatusCode::TOO_MANY_REQUESTS {
                                    return Err((status, e));
                                }
                                if attempt < max_attempts - 1 {
                                    tokio::time::sleep(Duration::from_millis(500)).await;
                                    continue;
                                }
                                break;
                            }
                        }
                    };
                if let Ok(mut g) = attempted_account.lock() {
                    *g = Some(email.clone());
                }

                // [FIX] Resolve to the account-specific dynamic image model, exactly like the
                // chat (openai.rs:232) and gemini (gemini.rs:155) handlers do. Sending the static
                // alias (e.g. "gemini-3-pro-image") made upstream return 404 "Requested entity was
                // not found" because each account exposes its own concrete image model id.
                let resolved_model = token_manager
                    .resolve_dynamic_model_for_account(&account_id, &model_to_use)
                    .await;

                let gemini_body = json!({
                    "project": project_id,
                    "requestId": format!("agent-{}", uuid::Uuid::new_v4()),
                    "model": resolved_model,
                    "userAgent": "antigravity",
                    "requestType": "image_gen",
                    "request": {
                        "contents": [{
                            "role": "user",
                            "parts": contents_parts
                        }],
                        "generationConfig": {
                            "candidateCount": 1, // 强制单张
                            "imageConfig": image_config // ✅ 使用完整配置（包含 aspectRatio 和 imageSize）
                        },
                        "safetySettings": [
                            { "category": "HARM_CATEGORY_HARASSMENT", "threshold": "OFF" },
                            { "category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "OFF" },
                            { "category": "HARM_CATEGORY_SEXUALLY_EXPLICIT", "threshold": "OFF" },
                            { "category": "HARM_CATEGORY_DANGEROUS_CONTENT", "threshold": "OFF" },
                        ]
                    }
                });

                let upstream_call = upstream.call_v1_internal(
                    "generateContent",
                    &access_token,
                    gemini_body,
                    None,
                    Some(account_id.as_str()),
                );
                match crate::proxy::pipeline::budget::scope_optional(
                    request_budget.clone(),
                    upstream_call,
                )
                .await
                {
                    Ok(call_result) => {
                        let response = call_result.response;
                        let status = response.status();
                        if !status.is_success() {
                            failure_statuses.record(status);
                            let retry_after = response
                                .headers()
                                .get("Retry-After")
                                .and_then(|header| header.to_str().ok())
                                .map(str::to_string);
                            let err_text = response.text().await.unwrap_or_default();
                            let status_code = status.as_u16();
                            last_error = format!("Upstream error {}: {}", status, err_text);
                            let strategy = (status_code == 429).then(|| {
                                retry_state.determine_strategy(
                                    &account_id,
                                    status_code,
                                    &err_text,
                                    retry_after.as_deref(),
                                    false,
                                )
                            });
                            // 统一流水线限流裁决：500/503等服务异常绝不打入限流
                            let classification = crate::proxy::pipeline::UpstreamClassification::classify(
                                status_code,
                                &err_text,
                                retry_after.as_deref(),
                            );
                            // (Removed premature abandon_session)
                            let should_mark_limited = classification.should_lock_account();
                            let needs_quota_refresh = if should_mark_limited {
                                tracing::warn!(
                                    "[Images] Account {} rate limited/error ({}), rotating...",
                                    email,
                                    status_code
                                );
                                token_manager
                                    .mark_rate_limited_fast(
                                        &email,
                                        status_code,
                                        retry_after.as_deref(),
                                        &err_text,
                                        Some(&resolved_model),
                                    )
                                    .await
                            } else {
                                false
                            };
                            if !matches!(strategy.as_ref(), Some(RetryStrategy::GraceRetry(_))) {
                                drop(image_permit.take());
                            }
                            if needs_quota_refresh {
                                token_manager
                                    .refresh_quota_lock_after_fast_mark(
                                        &email,
                                        Some(&resolved_model),
                                    )
                                    .await;
                            }

                            if let Some(strategy) = strategy {
                                if apply_retry_strategy(
                                    strategy.clone(),
                                    attempt,
                                    max_attempts,
                                    status_code,
                                    "image_generation",
                                )
                                .await
                                {
                                    if matches!(strategy, RetryStrategy::GraceRetry(_)) {
                                        retry_credentials = Some((
                                            access_token.clone(),
                                            project_id.clone(),
                                            email.clone(),
                                            account_id.clone(),
                                            0,
                                        ));
                                    }
                                    force_rotate =
                                        should_rotate_account(status_code, Some(&strategy));
                                    continue;
                                }
                            }

                            if status_code == 503 || status_code == 500 {
                                force_rotate = true;
                                continue; // Retry loop
                            }

                            // [FIX] 403/404 usually mean THIS account lacks the image model or
                            // project access. Rotate to another account instead of failing the
                            // whole request, so an image-capable account can serve it.
                            if (status_code == 403 || status_code == 404)
                                && attempt < max_attempts - 1
                            {
                                // 与文本链路对齐：该账号缺模型/权限时写单模型 900s 熔断，
                                // 避免下一轮再选中同一不可用账号。
                                let _ = crate::proxy::pipeline::policy::apply_model_not_found(
                                    attempt,
                                    max_attempts,
                                    || {
                                        token_manager.mark_model_unsupported(
                                            &account_id,
                                            &resolved_model,
                                            Some(900),
                                        )
                                    },
                                );
                                tracing::warn!(
                                    "[Images] Account {} returned {} for image gen, rotating to another account",
                                    email,
                                    status_code
                                );
                                force_rotate = true;
                                continue;
                            }

                            // Other errors: return
                            return Err((failure_statuses.final_status(), last_error));
                        }
                        match response.json::<Value>().await {
                            Ok(json) => {
                                if response_has_inline_image_data(&json) {
                                    token_manager.commit_session(&affinity_key, &account_id);
                                    token_manager.mark_account_success(&account_id);
                                    token_manager
                                        .clear_persisted_live_limit(
                                            &account_id,
                                            Some(&model_to_use),
                                        );
                                    return Ok((json, email, account_id));
                                }

                                // [Fixes #3756] 上游虽返回 200，但未包含合法图片数据（如安全策略拦截、拒答或空候选集）
                                let diag = extract_image_generation_diagnostic(&json);
                                tracing::warn!(
                                    account = %email,
                                    status = %diag.status,
                                    reason = %diag.message,
                                    "[Images] Upstream returned 200 OK without inline image data"
                                );
                                failure_statuses.record(diag.status);
                                last_error = diag.message.clone();

                                // 若被安全策略拦截（提示词违规或模型拒答），换账号重试相同 Prompt 毫无意义且会白白浪费额度，直接终态返回
                                if diag.is_safety_or_policy {
                                    return Err((diag.status, diag.message));
                                }

                                // 其它情况（如格式漂移或偶发空候选集）标记换号重试
                                force_rotate = true;
                                drop(image_permit.take());
                                continue;
                            }
                            Err(e) => {
                                return Err((
                                    StatusCode::BAD_GATEWAY,
                                    format!("Parse error: {}", e),
                                ))
                            }
                        }
                    }
                    Err(e) => {
                        // 终态（首字节 / 上传 / 全局预算 / 重放上限）都不是账号故障：
                        // 不轮换账号、不重复上传同一份 body（图片同样受预算与重放护栏约束）
                        if let Some(handling) = crate::proxy::pipeline::terminal::apply_terminal(
                            &e,
                            &mut failure_statuses,
                            "openai_images",
                            attempt + 1,
                            max_attempts,
                            0.0,
                            |err| {
                                token_manager.mark_account_transient_failure(&account_id, 30, err)
                            },
                        ) {
                            last_error = format!(
                                "Upstream terminal ({}): {}",
                                handling.terminal.as_str(),
                                crate::proxy::upstream::client::strip_internal_markers(&e)
                            );
                            if handling.disposition.stop_rotation {
                                break;
                            }
                            continue;
                        }
                        // [Gateway Self-Answer Guard] 模型不存在 / 无可用账号：不罚号、不轮换
                        if let Some((status, reason)) =
                            crate::proxy::common::model_gate::self_answer_disposition(&e)
                        {
                            failure_statuses.record(status);
                            last_error = reason.to_string();
                            break;
                        }
                        last_error = format!("Network error: {}", e);
                        failure_statuses.record(StatusCode::BAD_GATEWAY);
                        drop(image_permit.take());
                        continue;
                    }
                }
            }

            // All attempts failed
            Err((
                failure_statuses.final_status(),
                format!("Max retries exhausted. Last error: {}", last_error),
            ))
        });
    }

    // 5. 收集结果
    let mut images: Vec<Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut used_email: Option<String> = None;
    let mut used_account_ids: Vec<String> = Vec::new();
    let mut failure_statuses = FailureStatusTracker::default();

    while let Some(task) = tasks.join_next().await {
        match task {
            Ok(result) => match result {
                Ok((gemini_resp, email_used, account_id_used)) => {
                    // Capture the email from the first successful task for logging
                    if used_email.is_none() {
                        used_email = Some(email_used);
                    }
                    if !account_id_used.is_empty() && !used_account_ids.contains(&account_id_used) {
                        used_account_ids.push(account_id_used);
                    }
                    let raw = gemini_resp.get("response").unwrap_or(&gemini_resp);
                    if let Some(parts) = raw
                        .get("candidates")
                        .and_then(|c| c.get(0))
                        .and_then(|cand| cand.get("content"))
                        .and_then(|content| content.get("parts"))
                        .and_then(|p| p.as_array())
                    {
                        for part in parts {
                            if let Some(img) = part.get("inlineData") {
                                let data = img.get("data").and_then(|v| v.as_str()).unwrap_or("");
                                if !data.is_empty() {
                                    if response_format == "url" {
                                        let mime_type = img
                                            .get("mimeType")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("image/png");
                                        images.push(json!({
                                            "url": format!("data:{};base64,{}", mime_type, data)
                                        }));
                                    } else {
                                        images.push(json!({
                                            "b64_json": data
                                        }));
                                    }
                                    tracing::debug!("[Images] Task succeeded");
                                }
                            }
                        }
                    }
                }
                Err((status, e)) => {
                    tracing::error!("[Images] Task failed: {}", e);
                    failure_statuses.record(status);
                    errors.push(e);
                }
            },
            Err(e) => {
                let err_msg = format!("Task join error: {}", e);
                tracing::error!("[Images] Task join error: {}", e);
                failure_statuses.record(StatusCode::BAD_GATEWAY);
                errors.push(err_msg);
            }
        }
    }

    if images.is_empty() {
        let error_msg = if !errors.is_empty() {
            errors.join("; ")
        } else {
            "No images generated".to_string()
        };
        tracing::error!("[Images] All {} requests failed. Errors: {}", n, error_msg);

        let status = failure_statuses.final_status();

        let attempted = used_email
            .clone()
            .or_else(|| attempted_account.lock().ok().and_then(|g| g.clone()));
        return Err((status, error_msg, attempted));
    }

    // 部分成功时记录警告
    if !errors.is_empty() {
        tracing::warn!(
            "[Images] Partial success: {} out of {} requests succeeded. Errors: {}",
            images.len(),
            n,
            errors.join("; ")
        );
    }

    tracing::info!(
        "[Images] Successfully generated {} out of {} requested image(s)",
        images.len(),
        n
    );

    // 6. 构建 OpenAI 格式响应
    let openai_response = json!({
        "created": chrono::Utc::now().timestamp(),
        "data": images
    });

    // [FIX] 图像生成成功后仅刷新实际使用的账号配额 (Issue #1995)
    if !state.token_manager.is_silent_mode() && !used_account_ids.is_empty() {
        tokio::spawn(async move {
            let _ = account::refresh_accounts_quotas_by_ids(&used_account_ids).await;
        });
    }

    let email_header = used_email.unwrap_or_default();
    Ok((email_header, openai_response))
}

pub async fn handle_images_edits(
    State(state): State<AppState>,
    headers: HeaderMap,
    user_identity: Option<
        axum::extract::Extension<crate::proxy::middleware::auth::UserTokenIdentity>,
    >,
    mut multipart: axum::extract::Multipart,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    tracing::info!("[Images] Received edit request");

    let mut input_images: Vec<NormalizedInputImage> = Vec::new();
    let mut mask_data: Option<NormalizedInputImage> = None;
    let mut total_input_image_bytes = 0;
    let mut prompt = String::new();
    let mut n = 1;
    let mut size: Option<String> = None;
    let mut response_format = "b64_json".to_string();
    let mut model = "gemini-3.1-flash-image".to_string();
    let mut aspect_ratio: Option<String> = None;
    let mut image_size_param: Option<String> = None;
    let mut quality: Option<String> = None;
    let mut style: Option<String> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Multipart error: {}", e)))?
    {
        let name = field.name().unwrap_or("").to_string();

        if is_edit_image_field(&name) {
            let mime_type = field
                .content_type()
                .map(|content_type| content_type.to_string())
                .unwrap_or_else(|| "image/png".to_string());
            let data = field
                .bytes()
                .await
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("Image read error: {}", e)))?;
            let image = normalized_image_from_bytes(
                &data,
                &mime_type,
                input_images.len() + 1,
                total_input_image_bytes,
            )
            .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
            total_input_image_bytes = total_input_image_bytes.saturating_add(image.decoded_len);
            input_images.push(image);
        } else if name == "mask" {
            let mime_type = field
                .content_type()
                .map(|content_type| content_type.to_string())
                .unwrap_or_else(|| "image/png".to_string());
            let data = field
                .bytes()
                .await
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("Mask read error: {}", e)))?;
            let mask = normalized_image_from_bytes(
                &data,
                &mime_type,
                input_images.len(),
                total_input_image_bytes,
            )
            .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
            total_input_image_bytes = total_input_image_bytes.saturating_add(mask.decoded_len);
            mask_data = Some(mask);
        } else if name == "prompt" {
            prompt = field
                .text()
                .await
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("Prompt read error: {}", e)))?;
        } else if name == "n" {
            if let Ok(val) = field.text().await {
                n = val.parse().unwrap_or(1);
            }
        } else if name == "size" {
            let val = field
                .text()
                .await
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("Size read error: {}", e)))?;
            size = Some(val);
        } else if name == "image_size" || name == "imageSize" {
            if let Ok(val) = field.text().await {
                image_size_param = Some(val);
            }
        } else if name == "quality" {
            if let Ok(val) = field.text().await {
                quality = Some(val);
            }
        } else if name == "aspect_ratio" {
            if let Ok(val) = field.text().await {
                aspect_ratio = Some(val);
            }
        } else if name == "style" {
            if let Ok(val) = field.text().await {
                style = Some(val);
            }
        } else if name == "response_format" {
            if let Ok(val) = field.text().await {
                response_format = val;
            }
        } else if name == "model" {
            if let Ok(val) = field.text().await {
                if !val.is_empty() {
                    model = val;
                }
            }
        }
    }

    // Validation: Require either 'image' (standard edit) OR 'prompt' (generation)
    // If reference images are present, we treat it as generation with image context
    if prompt.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Missing prompt".to_string()));
    }

    let allowed_accounts = user_identity
        .as_ref()
        .and_then(|id| id.allowed_accounts())
        .cloned();

    // [MODEL GATE] 生图编辑同样在选号前做存在性校验（网关自答，不罚号）
    let gated_img_model = match crate::proxy::common::model_gate::gate_inbound_model_exists_scoped(
        Some(model.as_str()),
        &state.custom_mapping,
        &state.token_manager,
        allowed_accounts.as_ref(),
    )
    .await
    {
        decision if decision.rejection().is_some() => {
            let (status, reason) = decision.rejection().unwrap();
            return Err((status, reason.to_string()));
        }
        decision => decision.allowed_model().map(str::to_string),
    };
    if user_identity.as_ref().is_some_and(|e| {
        !e.0.allows_model_request(model.as_str(), gated_img_model.as_deref())
    }) {
        return Err((
            StatusCode::FORBIDDEN,
            format!("Model '{}' is not permitted for this API token", model),
        ));
    }
    let affinity_key = crate::proxy::thinking_store::SessionScope::resolve(
        &headers,
        None,
        None,
        prompt.clone(),
        user_identity
            .as_ref()
            .map(|identity| identity.token_id.as_str()),
    )
    .affinity_key;

    tracing::info!(
        model = model,
        n = n,
        size = size.as_deref().unwrap_or("auto"),
        aspect_ratio = aspect_ratio.as_deref().unwrap_or("auto"),
        image_size = image_size_param.as_deref().unwrap_or("auto"),
        quality = quality.as_deref().unwrap_or("auto"),
        style = style.as_deref().unwrap_or("auto"),
        image_count = input_images.len(),
        has_mask = mask_data.is_some(),
        "[Images] Received edit request metadata"
    );

    // 2. Prepare Config (Aspect Ratio / Size)
    // Priority: aspect_ratio param > size param
    // Priority: image_size param > quality param (derived from model suffix or default)

    // We reuse parse_image_config_with_params but need to adapt the inputs
    let size_input = edit_size_input(aspect_ratio.as_deref(), size.as_deref());

    let (image_config, clean_model_name) =
        crate::proxy::mappers::common_utils::try_parse_image_config_with_params(
            &model,
            size_input,
            quality.as_deref(),
            image_size_param.as_deref(),
        )
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;

    // 3. Construct Contents
    let mut final_prompt = prompt.clone();
    if let Some(s) = style {
        final_prompt.push_str(&format!(", style: {}", s));
    }
    let contents_parts = build_image_contents(final_prompt, &input_images, mask_data.as_ref());

    // 4. 并发发送请求
    // 注意：不再在外部获取 Token，而是移入 Task 内部
    let upstream = state.upstream.clone();
    let text_scheduler = state.text_scheduler.clone();
    let mut text_permit: Option<crate::proxy::text_scheduler::TextPermit> = None;
    let token_manager = state.token_manager.clone();
    let image_scheduler = state.image_scheduler.clone();
    let text_scheduler = state.text_scheduler.clone();
    let request_timeout = state.request_timeout;
    let max_pool_size = token_manager.len();
    // [FIX #3485] 自适应多账号池与单账号退避最大重试次数 (单账号3次，多账号整池两轮)
    let max_attempts = crate::proxy::handlers::common::calculate_max_retry_attempts(max_pool_size);

    let request_budget = crate::proxy::pipeline::budget::current();

    let mut tasks = JoinSet::new();
    for _ in 0..n {
        let upstream = upstream.clone();
        let token_manager = token_manager.clone();
        let request_budget = request_budget.as_ref().map(|ctx| ctx.fork());
        let contents_parts = contents_parts.clone();
        let image_config = image_config.clone();
        let response_format = response_format.clone();
        let model_to_use = clean_model_name.clone();
        let image_scheduler = image_scheduler.clone();
        let affinity_key = affinity_key.clone();
        let allowed_accounts = allowed_accounts.clone();

        tasks.spawn(async move {
            let mut image_permit = None;
    let mut text_permit: Option<crate::proxy::text_scheduler::TextPermit> = None;
            let mut last_error = String::new();
            let mut force_rotate = false;
            let mut retry_state = RequestRetryState::default();
            let mut retry_credentials: Option<(String, String, String, String, u64)> = None;
            let mut failure_statuses = FailureStatusTracker::default();
            let mut used_attempts = 0;

            while let Some(attempt) = next_rotation_attempt(
                &mut used_attempts,
                max_attempts,
                retry_credentials.is_some(),
            ) {
                if crate::proxy::pipeline::terminal::gate_exhausted(
                    "openai_images",
                    attempt + 1,
                    &mut failure_statuses,
                    &mut last_error,
                ) {
                    break;
                }
                // 4.1 获取 Token
                let (access_token, project_id, email, account_id, _wait_ms) =
                    if let Some(credentials) = retry_credentials.take() {
                        credentials
                    } else {
                        drop(image_permit.take());
                        match token_manager
                            .get_image_token_scoped(
                                force_rotate,
                                Some(&affinity_key),
                                image_account_selection_target(&model_to_use),
                                &image_scheduler,
                                request_timeout,
                                allowed_accounts.as_ref(),
                            )
                            .await
                        {
                            Ok((access_token, project_id, email, account_id, wait_ms, permit)) => {
                                image_permit = Some(permit);
                                (access_token, project_id, email, account_id, wait_ms)
                            }
                            Err((status, e)) => {
                                last_error = format!("Token error: {}", e);
                                failure_statuses.record(status);
                                if status == StatusCode::TOO_MANY_REQUESTS {
                                    return Err((status, e));
                                }
                                if attempt < max_attempts - 1 {
                                    tokio::time::sleep(Duration::from_millis(500)).await;
                                    continue;
                                }
                                break;
                            }
                        }
                    };

                let resolved_model = token_manager
                    .resolve_dynamic_model_for_account(&account_id, &model_to_use)
                    .await;

                // 4.2 Construct Request Body (Need project_id and account-resolved model)
                let gemini_body = build_image_edit_body(
                    project_id.clone(),
                    &resolved_model,
                    contents_parts.clone(),
                    image_config.clone(),
                );

                let upstream_call = upstream.call_v1_internal(
                    "generateContent",
                    &access_token,
                    gemini_body,
                    None,
                    Some(account_id.as_str()),
                );
                match crate::proxy::pipeline::budget::scope_optional(
                    request_budget.clone(),
                    upstream_call,
                )
                .await
                {
                    Ok(call_result) => {
                        let response = call_result.response;
                        let status = response.status();
                        if !status.is_success() {
                            failure_statuses.record(status);
                            let retry_after = response
                                .headers()
                                .get("Retry-After")
                                .and_then(|header| header.to_str().ok())
                                .map(str::to_string);
                            let err_text = response.text().await.unwrap_or_default();
                            let status_code = status.as_u16();
                            last_error = format!("Upstream error {}: {}", status, err_text);
                            let strategy = (status_code == 429).then(|| {
                                retry_state.determine_strategy(
                                    &account_id,
                                    status_code,
                                    &err_text,
                                    retry_after.as_deref(),
                                    false,
                                )
                            });
                            // 统一流水线限流裁决：500/503等服务异常绝不打入限流
                            let classification =
                                crate::proxy::pipeline::UpstreamClassification::classify(
                                    status_code,
                                    &err_text,
                                    retry_after.as_deref(),
                                );
                            // (Removed premature abandon_session)
                            let should_mark_limited = classification.should_lock_account();
                            let needs_quota_refresh = if should_mark_limited {
                                tracing::warn!(
                                    "[Images] Account {} rate limited/error ({}), rotating...",
                                    email,
                                    status_code
                                );
                                token_manager
                                    .mark_rate_limited_fast(
                                        &email,
                                        status_code,
                                        retry_after.as_deref(),
                                        &err_text,
                                        Some(&resolved_model),
                                    )
                                    .await
                            } else {
                                false
                            };
                            if !matches!(strategy.as_ref(), Some(RetryStrategy::GraceRetry(_))) {
                                drop(image_permit.take());
                            }
                            if needs_quota_refresh {
                                token_manager
                                    .refresh_quota_lock_after_fast_mark(
                                        &email,
                                        Some(&resolved_model),
                                    )
                                    .await;
                            }

                            if let Some(strategy) = strategy {
                                if apply_retry_strategy(
                                    strategy.clone(),
                                    attempt,
                                    max_attempts,
                                    status_code,
                                    "image_edit",
                                )
                                .await
                                {
                                    if matches!(strategy, RetryStrategy::GraceRetry(_)) {
                                        retry_credentials = Some((
                                            access_token.clone(),
                                            project_id.clone(),
                                            email.clone(),
                                            account_id.clone(),
                                            0,
                                        ));
                                    }
                                    force_rotate =
                                        should_rotate_account(status_code, Some(&strategy));
                                    continue;
                                }
                            }

                            if status_code == 503 || status_code == 500 {
                                continue; // Retry loop
                            }

                            // [FIX] 403/404 usually mean THIS account lacks the image model or
                            // project access. Rotate to another account instead of failing the
                            // whole request (same contract as image generations).
                            if (status_code == 403 || status_code == 404)
                                && attempt < max_attempts - 1
                            {
                                // 与文本链路对齐：该账号缺模型/权限时写单模型 900s 熔断。
                                let _ = crate::proxy::pipeline::policy::apply_model_not_found(
                                    attempt,
                                    max_attempts,
                                    || {
                                        token_manager.mark_model_unsupported(
                                            &account_id,
                                            &resolved_model,
                                            Some(900),
                                        )
                                    },
                                );
                                tracing::warn!(
                                    "[Images] Account {} returned {} for image edit, rotating to another account",
                                    email,
                                    status_code
                                );
                                force_rotate = true;
                                continue;
                            }
                            return Err((failure_statuses.final_status(), last_error));
                        }
                        match response.json::<Value>().await {
                            Ok(json) => {
                                if response_has_inline_image_data(&json) {
                                    token_manager.commit_session(&affinity_key, &account_id);
                                    token_manager.mark_account_success(&account_id);
                                    token_manager.clear_persisted_live_limit(
                                        &account_id,
                                        Some(&model_to_use),
                                    );
                                    return Ok((json, response_format.clone(), email, account_id));
                                }

                                // [Fixes #3756] 上游编辑接口虽返回 200，但未包含合法图片数据
                                let diag = extract_image_generation_diagnostic(&json);
                                tracing::warn!(
                                    account = %email,
                                    status = %diag.status,
                                    reason = %diag.message,
                                    "[Images] Upstream edit returned 200 OK without inline image data"
                                );
                                failure_statuses.record(diag.status);
                                last_error = diag.message.clone();

                                if diag.is_safety_or_policy {
                                    return Err((diag.status, diag.message));
                                }

                                force_rotate = true;
                                drop(image_permit.take());
                                continue;
                            }
                            Err(e) => {
                                return Err((
                                    StatusCode::BAD_GATEWAY,
                                    format!("Parse error: {}", e),
                                ))
                            }
                        }
                    }
                    Err(e) => {
                        // 终态（首字节 / 上传 / 全局预算 / 重放上限）都不是账号故障：
                        // 不轮换账号、不重复上传同一份 body（图片同样受预算与重放护栏约束）
                        if let Some(handling) = crate::proxy::pipeline::terminal::apply_terminal(
                            &e,
                            &mut failure_statuses,
                            "openai_images",
                            attempt + 1,
                            max_attempts,
                            0.0,
                            |err| {
                                token_manager.mark_account_transient_failure(&account_id, 30, err)
                            },
                        ) {
                            last_error = format!(
                                "Upstream terminal ({}): {}",
                                handling.terminal.as_str(),
                                crate::proxy::upstream::client::strip_internal_markers(&e)
                            );
                            if handling.disposition.stop_rotation {
                                break;
                            }
                            continue;
                        }
                        // [Gateway Self-Answer Guard] 模型不存在 / 无可用账号：不罚号、不轮换
                        if let Some((status, reason)) =
                            crate::proxy::common::model_gate::self_answer_disposition(&e)
                        {
                            failure_statuses.record(status);
                            last_error = reason.to_string();
                            break;
                        }
                        last_error = format!("Network error: {}", e);
                        failure_statuses.record(StatusCode::BAD_GATEWAY);
                        drop(image_permit.take());
                        continue;
                    }
                }
            }
            Err((
                failure_statuses.final_status(),
                format!("Max retries exhausted. Last error: {}", last_error),
            ))
        });
    }

    // 5. Collect Results
    let mut images: Vec<Value> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut used_email: Option<String> = None;
    let mut used_account_ids: Vec<String> = Vec::new();
    let mut failure_statuses = FailureStatusTracker::default();

    while let Some(task) = tasks.join_next().await {
        match task {
            Ok(result) => match result {
                Ok((gemini_resp, response_format, email_used, account_id_used)) => {
                    if used_email.is_none() {
                        used_email = Some(email_used);
                    }
                    if !account_id_used.is_empty() && !used_account_ids.contains(&account_id_used) {
                        used_account_ids.push(account_id_used);
                    }
                    let raw = gemini_resp.get("response").unwrap_or(&gemini_resp);
                    if let Some(parts) = raw
                        .get("candidates")
                        .and_then(|c| c.get(0))
                        .and_then(|cand| cand.get("content"))
                        .and_then(|content| content.get("parts"))
                        .and_then(|p| p.as_array())
                    {
                        for part in parts {
                            if let Some(img) = part.get("inlineData") {
                                let data = img.get("data").and_then(|v| v.as_str()).unwrap_or("");
                                if !data.is_empty() {
                                    if response_format == "url" {
                                        let mime_type = img
                                            .get("mimeType")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("image/png");
                                        images.push(json!({
                                            "url": format!("data:{};base64,{}", mime_type, data)
                                        }));
                                    } else {
                                        images.push(json!({
                                            "b64_json": data
                                        }));
                                    }
                                    tracing::debug!("[Images] Task succeeded");
                                }
                            }
                        }
                    }
                }
                Err((status, e)) => {
                    tracing::error!("[Images] Task failed: {}", e);
                    failure_statuses.record(status);
                    errors.push(e);
                }
            },
            Err(e) => {
                let err_msg = format!("Task join error: {}", e);
                tracing::error!("[Images] Task join error: {}", e);
                failure_statuses.record(StatusCode::BAD_GATEWAY);
                errors.push(err_msg);
            }
        }
    }

    if images.is_empty() {
        let error_msg = if !errors.is_empty() {
            errors.join("; ")
        } else {
            "No images generated".to_string()
        };
        tracing::error!(
            "[Images] All {} edit requests failed. Errors: {}",
            n,
            error_msg
        );
        let status = failure_statuses.final_status();

        return Err((status, error_msg));
    }

    if !errors.is_empty() {
        tracing::warn!(
            "[Images] Partial success: {} out of {} requests succeeded. Errors: {}",
            images.len(),
            n,
            errors.join("; ")
        );
    }

    tracing::info!(
        "[Images] Successfully generated {} out of {} requested edited image(s)",
        images.len(),
        n
    );

    let openai_response = json!({
        "created": chrono::Utc::now().timestamp(),
        "data": images
    });

    if !state.token_manager.is_silent_mode() && !used_account_ids.is_empty() {
        tokio::spawn(async move {
            let _ = account::refresh_accounts_quotas_by_ids(&used_account_ids).await;
        });
    }

    let email_header = used_email.unwrap_or_default();
    Ok((
        StatusCode::OK,
        [
            ("X-Mapped-Model", clean_model_name.as_str()),
            ("X-Account-Email", email_header.as_str()),
        ],
        Json(openai_response),
    )
        .into_response())
}
