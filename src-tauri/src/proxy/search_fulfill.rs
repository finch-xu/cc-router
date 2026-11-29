//! 联网搜索插件接管 Claude Code 的 WebSearch 子请求 (设计: docs/superpowers/specs/2026-11-28-search-plugins-design.md §4)。
//!
//! 只接管「`tools` 里恰好一个 `web_search_*` 服务端工具」的 `/v1/messages` 请求。两种做法:
//! - `api`: 在这里调厂商的搜索接口, 合成 `server_tool_use` → `web_search_tool_result` → `text` 的响应;
//! - `model`: 换成一个只含选定订阅的临时虚拟模型, 交回 pipeline 照常透传 (见 [`model_route`])。
//!
//! Key 只发往订阅自己的域名: 搜索接口 URL 的 host 必须等于订阅 base_url 的 host。

use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use cc_router_plugin_spec::rules_engine::Applied;
use cc_router_plugin_spec::search_plugin::{build_request_body, parse_results, ApiBackend, SearchHit};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::observability::request_log::{RequestLogEntry, RequestStatus};
use crate::plugins::search::LoadedSearch;
use crate::provider::model::{AuthType, EndpointProtocol};
use crate::proxy::client_fingerprint::{ClientContext, RequestEntryKind};
use crate::proxy::pipeline::{emit_attempt_finished, emit_attempt_started};
use crate::proxy::tool_log::ToolLogFields;
use crate::proxy::upstream::{self, UpstreamResponse};
use crate::state::AppState;
use crate::subscription::model::SubscriptionRow;
use crate::virtual_model::model::{RoutingMode, VirtualModelConfig, VirtualModelName};

/// Claude Code 的 WebSearch 子请求的用户消息前缀 (2.1.x 实测)。
const CC_QUERY_PREFIX: &str = "Perform a web search for the query:";
/// 前缀不匹配时, 整段用户文字不超过这么长才当作搜索词。
const MAX_FREEFORM_QUERY: usize = 400;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);
/// 每条结果放进 text 块的正文上限 (字符)。
const TEXT_PER_HIT: usize = 800;
const ERROR_BODY_LIMIT: usize = 4096;

/// 一个可以接管的搜索请求的形状。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchShape {
    /// 工具名 (回显到 `server_tool_use.name`)
    pub tool_name: String,
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
}

fn string_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default()
}

/// `tools` 里恰好一个 `web_search_*` 工具 → 可接管。混了别的工具 (主对话带全部工具) 的请求不接管。
pub fn search_shape(entry: RequestEntryKind, body: &Value) -> Option<SearchShape> {
    if entry != RequestEntryKind::Messages {
        return None;
    }
    let tools = body.get("tools")?.as_array()?;
    let [tool] = tools.as_slice() else { return None };
    if !tool.get("type")?.as_str()?.starts_with("web_search_") {
        return None;
    }
    Some(SearchShape {
        tool_name: tool.get("name").and_then(Value::as_str).unwrap_or("web_search").to_string(),
        allowed_domains: string_list(tool.get("allowed_domains")),
        blocked_domains: string_list(tool.get("blocked_domains")),
    })
}

fn message_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 最后一条 user 消息里的搜索词。Claude Code 的格式是固定前缀 + 搜索词; 其他客户端整段文字够短也当搜索词。
pub fn extract_query(body: &Value) -> Option<String> {
    let last_user = body
        .get("messages")?
        .as_array()?
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))?;
    let text = message_text(last_user.get("content")?);
    let text = text.trim();
    let query = match text.strip_prefix(CC_QUERY_PREFIX) {
        Some(rest) => rest.trim(),
        None if text.chars().count() <= MAX_FREEFORM_QUERY => text,
        None => return None,
    };
    (!query.is_empty()).then(|| query.to_string())
}

/// 往 `plugins_applied` (JSON 数组) 里追加一条搜索插件记录。
pub fn with_applied(ctx: &ClientContext, plugin: &LoadedSearch, error: Option<String>) -> ClientContext {
    let mut list: Vec<Value> = ctx
        .plugins_applied
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let applied = Applied {
        plugin_id: plugin.plugin_id.clone(),
        version: plugin.version.clone(),
        rules: vec![plugin.backend().as_str().to_string()],
        error,
    };
    list.extend(serde_json::to_value(applied).ok());
    ClientContext { plugins_applied: serde_json::to_string(&list).ok(), ..ctx.clone() }
}

pub fn host_of(url: &str) -> Option<String> {
    cc_router_plugin_spec::notifier_plugin::parse_url_scheme_host(url).map(|(_, h)| h)
}

/// 订阅能不能当这个插件的 Key 来源 (两种做法共用的检查)。
pub fn check_key_subscription(plugin: &LoadedSearch, row: &SubscriptionRow) -> Result<(), String> {
    if !row.enabled {
        return Err(format!("订阅「{}」已停用", row.display_name));
    }
    if row.auth_type != AuthType::ApiKey || row.endpoint_protocol != EndpointProtocol::Messages {
        return Err(format!("订阅「{}」不是 Anthropic 透传订阅", row.display_name));
    }
    if row.api_key.trim().is_empty() {
        return Err(format!("订阅「{}」还没有填 API Key", row.display_name));
    }
    let key_param = plugin.plugin.key_param();
    if let Some(cc_router_plugin_spec::search_plugin::SearchParamKind::Subscription { providers }) =
        plugin.plugin.param(key_param).map(|p| &p.kind)
    {
        if !providers.is_empty() && !providers.contains(&row.provider_id) {
            return Err(format!("订阅「{}」的厂商不在插件允许的范围内", row.display_name));
        }
    }
    if let Some(api) = &plugin.plugin.api {
        if plugin.backend() == cc_router_plugin_spec::search_plugin::BackendKind::Api {
            api_url_for(api, row)?;
        }
    }
    Ok(())
}

/// `api` 做法的接口地址: 必须在插件端点表里, 且 host 等于订阅 base_url 的 host。
pub fn api_url_for<'a>(api: &'a ApiBackend, row: &SubscriptionRow) -> Result<&'a str, String> {
    let url = api
        .url_for(&row.provider_id, &row.endpoint_id)
        .ok_or_else(|| format!("订阅「{}」所用的端点没有搜索接口", row.display_name))?;
    match (host_of(url), host_of(&row.base_url)) {
        (Some(a), Some(b)) if a == b => Ok(url),
        _ => Err(format!("搜索接口的域名与订阅「{}」的域名不一致, 已拒绝发送 Key", row.display_name)),
    }
}

async fn key_row(state: &AppState, plugin: &LoadedSearch) -> Result<SubscriptionRow, String> {
    let id = plugin
        .param_str(plugin.plugin.key_param())
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| "插件还没有选择订阅".to_string())?;
    let rt = state.subscriptions.read().await.get(&id).cloned().ok_or_else(|| "插件选择的订阅已被删除".to_string())?;
    let row = rt.read().await.row.clone();
    Ok(row)
}

/// `model` 做法: 一个只含选定订阅的临时虚拟模型 (名字 = 插件的虚拟模型名), 按开关关掉思考。
pub async fn model_route(state: &AppState, plugin: &LoadedSearch, body: &mut Value) -> Result<VirtualModelConfig, String> {
    let backend = plugin.plugin.model.as_ref().ok_or_else(|| "插件没有模型搜索做法".to_string())?;
    let row = key_row(state, plugin).await?;
    check_key_subscription(plugin, &row)?;
    let model = plugin.param_str(&backend.model).map(str::trim).filter(|m| !m.is_empty()).ok_or_else(|| "插件还没有填模型".to_string())?;
    let name = VirtualModelName::custom(&plugin.vm_name()).ok_or_else(|| "插件 id 不能用作虚拟模型名".to_string())?;
    if let Some(p) = &backend.thinking {
        let keep = plugin.params.as_ref().and_then(|m| m.get(p)).and_then(Value::as_bool).unwrap_or(false);
        if !keep {
            if let Some(obj) = body.as_object_mut() {
                obj.insert("thinking".into(), json!({ "type": "disabled" }));
            }
        }
    }
    Ok(VirtualModelConfig {
        name,
        mode: RoutingMode::Sequential,
        subscription_ids: vec![row.id],
        upstream_models: std::iter::once((row.id, model.to_string())).collect(),
        last_used_index: 0,
    })
}

// ---------------------------------------------------------------------------
// api 做法
// ---------------------------------------------------------------------------

enum Outcome {
    Hits(Vec<SearchHit>),
    Failed(String),
}

struct Sent {
    outcome: Outcome,
    http_status: Option<u16>,
    error_body: Option<String>,
}

async fn send_once(
    state: &AppState,
    url: &str,
    body: &[u8],
    headers: reqwest::header::HeaderMap,
    capture: &mut crate::proxy::header_log::UpstreamHeaderCapture,
    log_headers: bool,
) -> Result<UpstreamResponse, String> {
    let (result, timing) = match tokio::time::timeout(
        SEARCH_TIMEOUT,
        upstream::send_timed(&state.http_client, url, body.to_vec(), headers, false),
    )
    .await
    {
        Ok(v) => v,
        Err(_) => return Err(format!("搜索接口 {} 秒内没有响应", SEARCH_TIMEOUT.as_secs())),
    };
    capture.net = Some(timing);
    match result {
        Ok(resp) => {
            capture.response = crate::proxy::header_log::serialize(resp.headers(), log_headers);
            Ok(resp)
        }
        Err(e) => Err(e.to_string()),
    }
}

fn retryable(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT || status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// 调搜索接口 (408 / 429 / 5xx / 网络错误重试一次)。
async fn call_api(
    state: &AppState,
    api: &ApiBackend,
    row: &SubscriptionRow,
    request: &Value,
    shape: &SearchShape,
    limit: usize,
    capture: &mut crate::proxy::header_log::UpstreamHeaderCapture,
    log_headers: bool,
) -> Sent {
    let url = match api_url_for(api, row) {
        Ok(u) => u.to_string(),
        Err(e) => return Sent { outcome: Outcome::Failed(e), http_status: None, error_body: None },
    };
    let mut headers = reqwest::header::HeaderMap::new();
    let auth = api.auth_format.replace("{api_key}", row.api_key.trim());
    match (
        reqwest::header::HeaderName::from_bytes(api.auth_header.as_bytes()),
        reqwest::header::HeaderValue::from_str(&auth),
    ) {
        (Ok(n), Ok(mut v)) => {
            v.set_sensitive(true);
            headers.insert(n, v);
        }
        _ => return Sent { outcome: Outcome::Failed("鉴权头无法组装".into()), http_status: None, error_body: None },
    }
    headers.insert(reqwest::header::CONTENT_TYPE, reqwest::header::HeaderValue::from_static("application/json"));
    capture.request = crate::proxy::header_log::capture_untagged(&headers, log_headers, &[row.api_key.trim()]);
    let bytes = serde_json::to_vec(request).unwrap_or_default();

    let mut last = Sent { outcome: Outcome::Failed("未发送".into()), http_status: None, error_body: None };
    for attempt in 0..2 {
        match send_once(state, &url, &bytes, headers.clone(), capture, log_headers).await {
            Ok(UpstreamResponse::NonStreaming { status, body, body_text, .. }) => {
                if status.is_success() {
                    let hits = parse_results(&api.response, &body, &shape.allowed_domains, &shape.blocked_domains, limit);
                    return Sent { outcome: Outcome::Hits(hits), http_status: Some(status.as_u16()), error_body: None };
                }
                if api.response.empty_on_status.contains(&status.as_u16()) {
                    return Sent { outcome: Outcome::Hits(Vec::new()), http_status: Some(status.as_u16()), error_body: None };
                }
                last = Sent {
                    outcome: Outcome::Failed(format!("搜索接口返回 HTTP {}", status.as_u16())),
                    http_status: Some(status.as_u16()),
                    error_body: body_text.map(|t| crate::proxy::pipeline::truncate_body(&t, ERROR_BODY_LIMIT)),
                };
                if !retryable(status) || attempt == 1 {
                    return last;
                }
            }
            Ok(UpstreamResponse::Streaming { .. }) => {
                return Sent { outcome: Outcome::Failed("搜索接口返回了流式响应".into()), http_status: None, error_body: None };
            }
            Err(e) => {
                last = Sent { outcome: Outcome::Failed(format!("网络错误: {e}")), http_status: None, error_body: None };
            }
        }
    }
    last
}

/// 结果数上限: 请求的 `max_uses` 不管 (那是搜索次数); 取发给上游的那个数字参数 (条数), 再封顶。
fn result_limit(plugin: &LoadedSearch, api: &ApiBackend) -> usize {
    use cc_router_plugin_spec::search_plugin::{BodySource, SearchParamKind};
    let n = api
        .body
        .iter()
        .find_map(|(_, f)| match &f.source {
            BodySource::Param(p) if matches!(plugin.plugin.param(p).map(|d| &d.kind), Some(SearchParamKind::Number { .. })) => {
                plugin.params.as_ref()?.get(p)?.as_u64()
            }
            _ => None,
        })
        .unwrap_or(10);
    (n as usize).clamp(1, cc_router_plugin_spec::search_plugin::MAX_RESULTS)
}

fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// 给主模型读的文字版结果 (Claude Code 把 text 块与链接一起交给主模型)。
pub fn results_text(query: &str, hits: &[SearchHit]) -> String {
    if hits.is_empty() {
        return format!("No web results found for \"{query}\".");
    }
    let mut out = format!("Web search results for \"{query}\":\n");
    for (i, h) in hits.iter().enumerate() {
        out.push_str(&format!("\n{}. {}\n   {}", i + 1, h.title, h.url));
        if let Some(age) = &h.page_age {
            out.push_str(&format!(" ({age})"));
        }
        if !h.content.is_empty() {
            out.push_str(&format!("\n   {}", truncate_chars(&h.content.replace('\n', " "), TEXT_PER_HIT)));
        }
        out.push('\n');
    }
    out
}

/// Anthropic 形状的三个内容块。
pub fn content_blocks(tool_name: &str, tool_id: &str, query: &str, outcome: &Result<Vec<SearchHit>, String>) -> Vec<Value> {
    let call = json!({ "type": "server_tool_use", "id": tool_id, "name": tool_name, "input": { "query": query } });
    match outcome {
        Ok(hits) => {
            let results: Vec<Value> = hits
                .iter()
                .map(|h| {
                    let mut r = json!({
                        "type": "web_search_result",
                        "title": h.title,
                        "url": h.url,
                        "encrypted_content": base64::engine::general_purpose::STANDARD.encode(if h.content.is_empty() { &h.url } else { &h.content }),
                    });
                    r["page_age"] = h.page_age.clone().map(Value::String).unwrap_or(Value::Null);
                    r
                })
                .collect();
            vec![
                call,
                json!({ "type": "web_search_tool_result", "tool_use_id": tool_id, "content": results }),
                json!({ "type": "text", "text": results_text(query, hits) }),
            ]
        }
        Err(msg) => vec![
            call,
            json!({ "type": "web_search_tool_result", "tool_use_id": tool_id,
                    "content": { "type": "web_search_tool_result_error", "error_code": "unavailable" } }),
            json!({ "type": "text", "text": format!("Web search failed: {msg}") }),
        ],
    }
}

fn usage(searches: u32) -> Value {
    json!({
        "input_tokens": 0,
        "output_tokens": 0,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "server_tool_use": { "web_search_requests": searches }
    })
}

/// 非流式响应体。
pub fn message_json(msg_id: &str, model: &str, blocks: Vec<Value>, searches: u32) -> Value {
    json!({
        "id": msg_id,
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": blocks,
        "stop_reason": "end_turn",
        "stop_sequence": Value::Null,
        "usage": usage(searches),
    })
}

fn sse(event: &str, data: Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

/// 流式响应体 (一次性写完的 SSE)。
pub fn message_sse(msg_id: &str, model: &str, blocks: &[Value], searches: u32) -> String {
    let mut out = sse(
        "message_start",
        json!({ "type": "message_start", "message": {
            "id": msg_id, "type": "message", "role": "assistant", "model": model, "content": [],
            "stop_reason": Value::Null, "stop_sequence": Value::Null,
            "usage": { "input_tokens": 0, "output_tokens": 0 }
        }}),
    );
    for (i, b) in blocks.iter().enumerate() {
        match b.get("type").and_then(Value::as_str) {
            Some("server_tool_use") => {
                let mut start = b.clone();
                let input = start["input"].take();
                start["input"] = json!({});
                out += &sse("content_block_start", json!({ "type": "content_block_start", "index": i, "content_block": start }));
                out += &sse(
                    "content_block_delta",
                    json!({ "type": "content_block_delta", "index": i,
                            "delta": { "type": "input_json_delta", "partial_json": input.to_string() } }),
                );
            }
            Some("text") => {
                out += &sse("content_block_start", json!({ "type": "content_block_start", "index": i, "content_block": { "type": "text", "text": "" } }));
                out += &sse(
                    "content_block_delta",
                    json!({ "type": "content_block_delta", "index": i, "delta": { "type": "text_delta", "text": b["text"] } }),
                );
            }
            _ => {
                out += &sse("content_block_start", json!({ "type": "content_block_start", "index": i, "content_block": b }));
            }
        }
        out += &sse("content_block_stop", json!({ "type": "content_block_stop", "index": i }));
    }
    out += &sse(
        "message_delta",
        json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn", "stop_sequence": Value::Null }, "usage": usage(searches) }),
    );
    out += &sse("message_stop", json!({ "type": "message_stop" }));
    out
}

fn respond(is_streaming: bool, msg_id: &str, model: &str, blocks: Vec<Value>, searches: u32) -> Response {
    if is_streaming {
        let body = message_sse(msg_id, model, &blocks, searches);
        (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "text/event-stream"), (axum::http::header::CACHE_CONTROL, "no-cache")],
            body,
        )
            .into_response()
    } else {
        (StatusCode::OK, axum::Json(message_json(msg_id, model, blocks, searches))).into_response()
    }
}

/// 没法搜索时 (插件未启用、订阅不可用) 的响应: 同样是 200 + `web_search_tool_result_error`。
pub fn failure_response(shape: &SearchShape, body: &Value, client_model: &str, is_streaming: bool, msg: &str) -> Response {
    let msg_id = format!("msg_ccr_{}", Uuid::new_v4().simple());
    let tool_id = format!("srvtoolu_ccr_{}", &Uuid::new_v4().simple().to_string()[..16]);
    let query = extract_query(body).unwrap_or_default();
    let blocks = content_blocks(&shape.tool_name, &tool_id, &query, &Err(msg.to_string()));
    respond(is_streaming, &msg_id, client_model, blocks, 0)
}

/// `api` 做法: 调搜索接口并合成响应。HTTP 状态恒为 200, 失败放在 `web_search_tool_result_error` 里
/// (与 Anthropic 官方服务端工具出错时一致, Claude Code 能正常显示「搜索失败」)。
pub async fn fulfill_api(
    state: &AppState,
    plugin: &LoadedSearch,
    shape: &SearchShape,
    body: &Value,
    client_model: &str,
    is_streaming: bool,
    ctx: &ClientContext,
) -> Response {
    let start = Instant::now();
    let msg_id = format!("msg_ccr_{}", Uuid::new_v4().simple());
    let tool_id = format!("srvtoolu_ccr_{}", &Uuid::new_v4().simple().to_string()[..16]);
    let vm_name = VirtualModelName::custom(&plugin.vm_name()).unwrap_or(VirtualModelName::Fallback);
    let query = extract_query(body);

    let row = key_row(state, plugin).await;
    let mut capture = crate::proxy::header_log::UpstreamHeaderCapture::default();
    let (outcome, http_status, error_body, row) = match (row, query.as_deref(), plugin.plugin.api.as_ref()) {
        (Err(e), _, _) => (Err(e), None, None, None),
        (_, None, _) => (Err("没有从请求里取到搜索词".to_string()), None, None, None),
        (_, _, None) => (Err("插件没有搜索 API 做法".to_string()), None, None, None),
        (Ok(row), Some(q), Some(api)) => match check_key_subscription(plugin, &row) {
            Err(e) => (Err(e), None, None, Some(row)),
            Ok(()) => {
                let params = plugin.params.clone().unwrap_or_default();
                // Claude Code 的子请求里没有用户原话, `question` 恒为空 (插件把它声明成可省略字段)
                match build_request_body(api, &params, q, None, &shape.allowed_domains) {
                    Err(e) => (Err(e), None, None, Some(row)),
                    Ok(req) => {
                        emit_attempt_started(state, row.id, vm_name.clone(), ctx);
                        let sent = call_api(state, api, &row, &req, shape, result_limit(plugin, api), &mut capture, ctx.log_headers).await;
                        let outcome = match sent.outcome {
                            Outcome::Hits(h) => Ok(h),
                            Outcome::Failed(e) => Err(e),
                        };
                        emit_attempt_finished(state, row.id, vm_name.clone(), outcome.is_ok());
                        (outcome, sent.http_status, sent.error_body, Some(row))
                    }
                }
            }
        },
    };

    if let Err(e) = &outcome {
        tracing::warn!(plugin = %plugin.plugin_id, error = %e, "联网搜索插件搜索失败");
    }
    let shown_query = query.clone().unwrap_or_default();
    let blocks = content_blocks(&shape.tool_name, &tool_id, &shown_query, &outcome);
    let searches = u32::from(http_status.is_some());

    let latency = start.elapsed().as_millis() as u64;
    let ctx = with_applied(ctx, plugin, outcome.as_ref().err().cloned());
    let hints = row.as_ref().map(|r| r.source_hints()).unwrap_or_default();
    let attempt_ctx = ctx.with_upstream_headers(capture, &hints, &HeaderMap::new(), start);
    let hits = outcome.as_ref().map(Vec::len).unwrap_or(0);
    let entry = RequestLogEntry {
        id: Uuid::new_v4(),
        timestamp_ms: chrono::Utc::now().timestamp_millis(),
        virtual_model_name: vm_name,
        subscription_id: row.as_ref().map(|r| r.id).unwrap_or_else(Uuid::nil),
        provider_id: row.as_ref().map(|r| r.provider_id.clone()).unwrap_or_default(),
        endpoint_id: row.as_ref().map(|r| r.endpoint_id.clone()).unwrap_or_default(),
        real_model_name: format!("search:{}", plugin.plugin_id),
        response_model_name: None,
        is_streaming,
        status: if outcome.is_ok() { RequestStatus::Success } else { RequestStatus::Error },
        http_status,
        ttft_ms: Some(latency),
        first_content_ms: Some(latency),
        total_latency_ms: Some(latency),
        upstream_input_tokens: Some(0),
        upstream_output_tokens: Some(0),
        upstream_cache_creation: None,
        upstream_cache_read: None,
        retry_count: 0,
        error_message: outcome.as_ref().err().cloned(),
        upstream_response_body: error_body,
        monitor_session: attempt_ctx.monitor_session(),
        trace_id: attempt_ctx.trace_id.clone(),
        client_tool: attempt_ctx.info.tool,
        client_user_agent: attempt_ctx.info.user_agent.clone(),
        client_version: attempt_ctx.info.version.clone(),
        client_ip: attempt_ctx.ip.clone(),
        entry_kind: Some(attempt_ctx.entry_kind.as_str()),
        downstream_http_version: attempt_ctx.http_version.clone(),
        client_effort: None,
        effective_effort: None,
        effort_source: None,
        upstream_effort: None,
        tool_calls: ToolLogFields {
            stop_reason: Some("end_turn".into()),
            tool_use_count: Some(1),
            tool_use_names: Some(json!([shape.tool_name]).to_string()),
            ..ToolLogFields::request_only(&attempt_ctx.tools)
        },
        headers: attempt_ctx.header_log(),
        net: attempt_ctx.net_log(),
        plugins_applied: attempt_ctx.plugins_applied.clone(),
    };
    tracing::debug!(plugin = %plugin.plugin_id, hits, latency, "联网搜索插件完成一次搜索");
    let _ = state.request_log_tx.try_send(entry);
    respond(is_streaming, &msg_id, client_model, blocks, searches)
}

/// 一次「测试搜索」的结果 (设置页按钮)。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchTestResult {
    pub ok: bool,
    pub backend: &'static str,
    pub results: usize,
    pub latency_ms: u64,
    pub error: Option<String>,
    /// 前三条结果的标题与链接 (便于肉眼确认)
    pub samples: Vec<(String, String)>,
}

/// 测试用的请求体 (与 Claude Code 的 WebSearch 子请求同形)。
pub fn test_request(query: &str) -> Value {
    json!({
        "model": "model-search-test",
        "max_tokens": 4096,
        "stream": false,
        "system": [{ "type": "text", "text": "You run a web search for another Claude model. Search once, then reply with a brief summary of the results." }],
        "messages": [{ "role": "user", "content": format!("{CC_QUERY_PREFIX} {query}") }],
        "tools": [{ "type": "web_search_20250305", "name": "web_search", "max_uses": 1 }]
    })
}

/// 从一次搜索响应 (合成的或上游的 Anthropic JSON) 里数结果、取样本。
pub fn summarize_response(body: &Value) -> (usize, Option<String>, Vec<(String, String)>) {
    let mut count = 0;
    let mut error = None;
    let mut samples = Vec::new();
    for b in body.get("content").and_then(Value::as_array).into_iter().flatten() {
        if b.get("type").and_then(Value::as_str) != Some("web_search_tool_result") {
            continue;
        }
        match b.get("content") {
            Some(Value::Array(items)) => {
                count += items.len();
                for it in items.iter().take(3 - samples.len().min(3)) {
                    samples.push((
                        it.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
                        it.get("url").and_then(Value::as_str).unwrap_or_default().to_string(),
                    ));
                }
            }
            Some(other) => error = other.get("error_code").and_then(Value::as_str).map(str::to_string),
            None => {}
        }
    }
    if body.get("type").and_then(Value::as_str) == Some("error") || body.get("error").is_some() {
        error = error.or_else(|| {
            body.pointer("/error/message").and_then(Value::as_str).map(str::to_string).or(Some("error".into()))
        });
    }
    (count, error, samples)
}

/// 参数里的订阅都还在且可用 (启用前检查)。
pub fn params_subscription_ok(plugin: &LoadedSearch, rows: &[SubscriptionRow]) -> Result<(), String> {
    let id = plugin.param_str(plugin.plugin.key_param()).ok_or_else(|| "请先选择订阅".to_string())?;
    let row = rows.iter().find(|r| r.id.to_string() == id).ok_or_else(|| "选择的订阅不存在".to_string())?;
    check_key_subscription(plugin, row)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cc_body(query: &str) -> Value {
        json!({
            "model": "claude-haiku",
            "messages": [{ "role": "user", "content": format!("Perform a web search for the query: {query}") }],
            "tools": [{ "type": "web_search_20250305", "name": "web_search", "max_uses": 8,
                        "allowed_domains": ["docs.rs"], "blocked_domains": [] }]
        })
    }

    #[test]
    fn recognizes_only_single_web_search_tool_requests() {
        let b = cc_body("rust");
        let s = search_shape(RequestEntryKind::Messages, &b).unwrap();
        assert_eq!(s.tool_name, "web_search");
        assert_eq!(s.allowed_domains, vec!["docs.rs"]);
        assert!(search_shape(RequestEntryKind::Responses, &b).is_none());
        let mixed = json!({ "tools": [{ "type": "web_search_20250305", "name": "web_search" }, { "name": "Bash", "input_schema": {} }] });
        assert!(search_shape(RequestEntryKind::Messages, &mixed).is_none(), "主对话带全部工具, 不接管");
        let custom = json!({ "tools": [{ "name": "WebSearch", "input_schema": {} }] });
        assert!(search_shape(RequestEntryKind::Messages, &custom).is_none());
        assert!(search_shape(RequestEntryKind::Messages, &json!({})).is_none());
    }

    #[test]
    fn extracts_claude_code_query_and_short_freeform_text() {
        assert_eq!(extract_query(&cc_body("rust 1.90 release")).as_deref(), Some("rust 1.90 release"));
        let blocks = json!({ "messages": [{ "role": "user", "content": [{ "type": "text", "text": "  latest tokio version  " }] }] });
        assert_eq!(extract_query(&blocks).as_deref(), Some("latest tokio version"));
        let long = json!({ "messages": [{ "role": "user", "content": "x".repeat(500) }] });
        assert!(extract_query(&long).is_none());
        let empty = json!({ "messages": [{ "role": "user", "content": "Perform a web search for the query:   " }] });
        assert!(extract_query(&empty).is_none());
    }

    fn hits() -> Vec<SearchHit> {
        vec![
            SearchHit { title: "Rust 1.90".into(), url: "https://blog.rust-lang.org/a".into(), content: "Released on Sep 18".into(), page_age: Some("2025-09-18".into()) },
            SearchHit { title: "Docs".into(), url: "https://docs.rs/x".into(), content: String::new(), page_age: None },
        ]
    }

    #[test]
    fn blocks_follow_the_server_tool_shape() {
        let b = content_blocks("web_search", "srvtoolu_ccr_1", "rust", &Ok(hits()));
        assert_eq!(b.iter().map(|x| x["type"].as_str().unwrap()).collect::<Vec<_>>(), ["server_tool_use", "web_search_tool_result", "text"]);
        assert_eq!(b[1]["tool_use_id"], "srvtoolu_ccr_1");
        assert_eq!(b[1]["content"][0]["type"], "web_search_result");
        assert_eq!(b[1]["content"][0]["page_age"], "2025-09-18");
        assert!(!b[1]["content"][1]["encrypted_content"].as_str().unwrap().is_empty(), "正文为空也给非空 encrypted_content");
        assert!(b[2]["text"].as_str().unwrap().contains("Released on Sep 18"));
        let e = content_blocks("web_search", "srvtoolu_ccr_1", "rust", &Err("boom".into()));
        assert_eq!(e[1]["content"]["error_code"], "unavailable");
        assert!(e[2]["text"].as_str().unwrap().contains("boom"));
    }

    #[test]
    fn sse_is_a_well_formed_message_stream() {
        let blocks = content_blocks("web_search", "srvtoolu_ccr_1", "rust", &Ok(hits()));
        let raw = message_sse("msg_1", "model-search-x", &blocks, 1);
        let events: Vec<Value> = raw.lines().filter_map(|l| l.strip_prefix("data: ")).map(|d| serde_json::from_str(d).unwrap()).collect();
        let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(kinds.first(), Some(&"message_start"));
        assert_eq!(kinds.last(), Some(&"message_stop"));
        assert_eq!(kinds.iter().filter(|k| **k == "content_block_start").count(), 3);
        assert_eq!(kinds.iter().filter(|k| **k == "content_block_stop").count(), 3);
        // server_tool_use 的 input 经 input_json_delta 流出, 拼回去等于原 input
        let partial = events.iter().find(|e| e["delta"]["type"] == "input_json_delta").unwrap()["delta"]["partial_json"].as_str().unwrap().to_string();
        assert_eq!(serde_json::from_str::<Value>(&partial).unwrap(), json!({ "query": "rust" }));
        let delta = events.iter().find(|e| e["type"] == "message_delta").unwrap();
        assert_eq!(delta["usage"]["server_tool_use"]["web_search_requests"], 1);
        let json = message_json("msg_1", "m", blocks, 1);
        let (n, err, samples) = summarize_response(&json);
        assert_eq!((n, err), (2, None));
        assert_eq!(samples[0].1, "https://blog.rust-lang.org/a");
    }

    #[test]
    fn api_url_must_share_the_subscription_host() {
        let api = cc_router_plugin_spec::search_plugin::parse(include_str!("../../../examples/plugins/search-deepseek/search.json"))
            .unwrap()
            .0
            .api
            .unwrap();
        let mut row = SubscriptionRow::test_fixture("deepseek", "anthropic_endpoint");
        row.base_url = "https://api.deepseek.com/anthropic".into();
        assert_eq!(api_url_for(&api, &row).unwrap(), "https://api.deepseek.com/v1/tools/search");
        row.base_url = "https://relay.example.com/anthropic".into();
        assert!(api_url_for(&api, &row).is_err(), "域名不一致不发 Key");
        row.endpoint_id = "other".into();
        assert!(api_url_for(&api, &row).is_err());
    }
}
