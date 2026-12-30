//! 请求 pipeline（设计稿 §5.1 步骤 1-6 + 重试）。

use std::time::Instant;

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tauri::Emitter;
use tracing::{info, warn};
use uuid::Uuid;

use crate::error::AppResult;
use crate::observability::body_dump::{BodyDumpEntry, BodyDumpKind};
use crate::observability::events;
use crate::observability::request_log::{RequestLogEntry, RequestStatus};
use crate::provider::model::AuthType;
use crate::proxy::client_fingerprint::ClientContext;
use crate::proxy::tool_log::ToolLogFields;
use crate::proxy::forward;
use crate::proxy::gemini_dispatch;
use crate::proxy::gemini_interactions_dispatch;
use crate::proxy::openai_chat_completions_dispatch;
use crate::proxy::openai_responses_dispatch;
use crate::proxy::transform::gemini::{resolve_thinking_budget_with_source, GeminiExtras};
use crate::proxy::transform::gemini_interactions::{
    resolve_thinking_level_with_source, InteractionsExtras,
};
use crate::proxy::transform::openai::{
    detect_responses_dialect, resolve_reasoning_effort, OpenAiResponsesExtras,
};
use crate::proxy::transform::openai_chat_completions::ChatCompletionsExtras;
use crate::proxy::transform::openai_responses::CodexExtras;
use crate::proxy::handler::error_body;
use crate::proxy::oauth_dispatch::{
    self, OAuthDispatchError,
};
use crate::proxy::overloaded;
use crate::proxy::response_headers;
use crate::proxy::retry::{classify_response, ShouldRetry};
use crate::proxy::effort_log::{
    client_effort_of, gemini_effort_log, gemini_interactions_effort_log, kiro_effort_log,
    passthrough_effort_log, translation_effort_log,
};
use crate::proxy::sanitize::{
    force_anthropic_effort, inject_missing_thinking_placeholders,
    should_inject_thinking_placeholder, strip_foreign_thinking_blocks,
};
use crate::proxy::sse;
use crate::proxy::upstream;
use crate::state::AppState;
use crate::subscription::model::{SubscriptionRow, SubscriptionRuntime};
use crate::subscription::schedule::WallClock;
use crate::subscription::state_machine;
use crate::virtual_model::model::RouteTarget;
use crate::virtual_model::scheduler::{build_candidate_order, provides_slot_at};
use crate::virtual_model::{RoutingMode, VirtualModelName};

pub(crate) const ERROR_BODY_LIMIT: usize = 4096;

/// 翻译类 provider 在 yaml 未声明 reasoning 字段时的兜底 effort.
/// 与 openai-codex.yaml / google-ai-studio.yaml / openai.yaml 默认值保持一致。
const DEFAULT_REASONING_EFFORT: &str = "medium";

/// 从 provider yaml 读 (expose_reasoning, default_reasoning_effort), 缺失时落 (true, "medium").
/// codex/openai_responses/gemini 三个翻译类分支共用此兜底——保证未注册 provider 仍能默认 thinking 双向。
/// `pub(crate)`: `subscription::ping::probe_subscription` 探测时复用同一份兜底, 保证与真实 dispatch 一致。
pub(crate) fn provider_reasoning_defaults(
    state: &AppState,
    provider_id: &str,
) -> (bool, Option<String>) {
    state
        .providers()
        .get(provider_id)
        .map(|p| (p.expose_reasoning, p.default_reasoning_effort.clone()))
        .unwrap_or((true, Some(DEFAULT_REASONING_EFFORT.into())))
}

/// 取该虚拟模型对应槽位的 forced effort (订阅槽位级强制档位)。
///
/// `fallback` / `jev` 虚拟模型透传原始 model、不走 slot 映射 ([`VirtualModelName::slot`] 对 Fallback
/// 返回 Sonnet 只是为了满足签名), 因此**没有**对应槽位 → 恒 None, 让 fallback/jev 请求的 effort
/// 完全不被干预。抽成独立函数是为了让这条不变式可单测。
///
/// 槽位设了时段规则时, 命中规则自带的思考强度优先, 否则用槽位级的值 (见
/// [`SubscriptionRow::slot_effort_at`]); 与改写 model 用同一个 `clock`。
fn slot_forced_effort(
    row: &SubscriptionRow,
    vm_name: VirtualModelName,
    clock: WallClock,
) -> Option<String> {
    let slot = vm_name.four_slot()?;
    row.slot_effort_at(slot, clock).map(str::to_string)
}

/// 槽位此刻 (按时段规则求值后) 没有模型时的跳过原因, 503 摘要直接上屏。
const NO_SLOT_MODEL_NOW: &str = "此时段未配置模型";

/// 503 摘要里一条订阅的不可用原因。顺序: 限额 → 此时段未配置模型 (仅当状态本身可调度、
/// 只是四槽此刻没有模型) → 状态名。
pub(crate) fn unavailable_reason(
    g: &SubscriptionRuntime,
    vm: VirtualModelName,
    now: DateTime<Utc>,
    clock: WallClock,
) -> String {
    if let Some(p) = g.row.token_quotas.first_exceeded(&g.quota_usage, now) {
        return format!("已达 {} token 限额", p.label_zh());
    }
    if g.is_dispatchable(now) && !provides_slot_at(&g.row, &vm, clock) {
        return NO_SLOT_MODEL_NOW.to_string();
    }
    format!("{:?}", g.state)
}

/// 四槽虚拟模型此刻要发给该订阅的真实模型。`Ok(None)` = fallback / jev, 由调用方走原有改写逻辑;
/// `Err` = 此刻该槽位没有模型, 跳过这个候选 (scheduler 已按同一 `clock` 过滤, 这里兜调度之后
/// 订阅被编辑的窗口)。
pub(crate) fn candidate_model_or_skip(
    row: &SubscriptionRow,
    vm: VirtualModelName,
    clock: WallClock,
) -> Result<Option<String>, &'static str> {
    match vm.four_slot() {
        None => Ok(None),
        Some(slot) => row
            .slot_model_at(slot, clock)
            .map(|m| Some(m.to_string()))
            .ok_or(NO_SLOT_MODEL_NOW),
    }
}

/// 按 char_indices 找 UTF-8 边界, 避免切坏多字节字符
pub(crate) fn truncate_body(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let cut = text
        .char_indices()
        .take_while(|(idx, _)| *idx <= limit)
        .last()
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let mut out = text[..cut].to_string();
    out.push_str("...[truncated]");
    out
}

/// 路由尝试事件的 payload。`success` 为 `None` 时不带这个键 (started 事件)。抽出来是为了让
/// `tui_contract.rs` 用真实的构造函数锁住线上形状 (Task 7)。
pub(crate) fn route_attempt_payload(
    sub_id: Uuid,
    vm_name: VirtualModelName,
    upstream_model: Option<&str>,
    success: Option<bool>,
) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "subscription_id": sub_id.to_string(),
        "virtual_model": vm_name.as_str(),
    });
    if let Some(upstream_model) = upstream_model {
        payload["upstream_model"] = serde_json::Value::String(upstream_model.to_string());
    }
    if let Some(success) = success {
        payload["success"] = serde_json::Value::Bool(success);
    }
    payload
}

/// 开始事件额外带客户端与用途, 实时路由页据此让粒子从对应客户端出发、区分后台任务。
/// 结束事件不带: 页面以 `live_request` (请求日志条目) 作为完成信号, 它有完整数据。
pub(crate) fn emit_attempt_started(state: &AppState, sub_id: Uuid, vm_name: VirtualModelName, upstream_model: Option<&str>, ctx: &ClientContext) {
    let mut payload = route_attempt_payload(sub_id, vm_name, upstream_model, None);
    payload["client_tool"] = ctx.info.tool.map_or(serde_json::Value::Null, Into::into);
    payload["purpose"] = serde_json::to_value(ctx.tools.purpose.kind).unwrap_or_default();
    let _ = state.app_handle.emit("route_attempt_started", payload);
}

pub(crate) fn emit_attempt_finished(state: &AppState, sub_id: Uuid, vm_name: VirtualModelName, upstream_model: Option<&str>, success: bool) {
    let _ = state.app_handle.emit(
        "route_attempt_finished",
        route_attempt_payload(sub_id, vm_name, upstream_model, Some(success)),
    );
}

/// `model-jev` 只能经 `POST /v1/systemone` 调用。三个对话入口都汇到 [`dispatch`], 在这里拒一次即可;
/// chat / responses 入口会把这个 Anthropic 错误体翻译成各自的错误形状。
pub(crate) fn jev_only_via_systemone(vm_name: VirtualModelName) -> Option<Response> {
    vm_name.is_jev().then(|| {
        crate::proxy::handler::error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "model-jev 只能通过 POST /v1/systemone 调用",
        )
    })
}

pub async fn dispatch(
    state: &AppState,
    model: &str,
    mut request_body: Value,
    client_headers: HeaderMap,
    is_streaming: bool,
    ctx: &ClientContext,
) -> AppResult<Response> {
    // 联网搜索插件 (spec 2026-11-28 §4): 客户端直接写 `model-<搜索插件 id>` 时只收搜索请求;
    // 有启用的搜索插件时, 搜索子请求在规则钩子之后被接管。
    let search_registry = state.search();
    let explicit_search = search_registry.by_vm_name(model).cloned();
    let search_shape = if explicit_search.is_some() || search_registry.has_active() {
        crate::proxy::search_fulfill::search_shape(ctx.entry_kind, &request_body)
    } else {
        None
    };
    if let (Some(p), None) = (&explicit_search, &search_shape) {
        return Ok(crate::proxy::handler::error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &format!("{} 只接收联网搜索请求 (tools 里只有一个 web_search 工具)", p.vm_name()),
        ));
    }

    let mut vm_config = {
        let models = state.virtual_models.read().await;
        let Some(config) = crate::virtual_model::model::VirtualModelConfig::resolve(&models, model) else {
            return Ok(overloaded::response(VirtualModelName::Fallback, &[]));
        };
        config.clone()
    };
    let mut vm_name = vm_config.name.clone();
    if let Some(resp) = jev_only_via_systemone(vm_name.clone()) {
        return Ok(resp);
    }

    // 规则插件: route 钩子 (改道 / 拒绝) + request 钩子 (改 Anthropic 形态的 body, 只应用一次)。
    // 任一插件求值出错只跳过该插件并记入 plugins_applied, 请求照常发出; reject 是唯一能让请求失败的动作。
    let ctx_with_plugins: Option<ClientContext> = {
        let rules = state.rules();
        if rules.is_empty() {
            None
        } else {
            let (weekday, minute) = crate::plugins::rules::local_weekday_minute();
            let facts = cc_router_plugin_spec::rules_engine::Facts {
                purpose: ctx.tools.purpose.kind.as_str(),
                purpose_guessed: ctx.tools.purpose.guessed,
                virtual_model: crate::plugins::rules::vm_short_name(&vm_name),
                client_tool: ctx.info.tool.unwrap_or("unknown"),
                entry: crate::plugins::rules::entry_rule_name(ctx.entry_kind),
                model,
                weekday,
                minute,
            };
            match rules.evaluate_pipeline(facts, &mut request_body) {
                crate::plugins::rules::PipelineRulesOutcome::Reject { message, .. } => {
                    return Ok(crate::proxy::handler::error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        &message,
                    ));
                }
                crate::plugins::rules::PipelineRulesOutcome::Continue { redirected_to, applied } => {
                    if let Some(target_vm) = redirected_to {
                        let models = state.virtual_models.read().await;
                        if let Some(cfg) = models.get(&target_vm) {
                            vm_config = cfg.clone();
                            vm_name = vm_config.name.clone();
                        }
                    }
                    crate::plugins::rules::serialize_applied(&applied).map(|json| ClientContext {
                        plugins_applied: Some(json),
                        ..ctx.clone()
                    })
                }
            }
        }
    };
    let ctx = ctx_with_plugins.as_ref().unwrap_or(ctx);

    let search_ctx: ClientContext;
    let ctx = match (search_shape, explicit_search.or_else(|| search_registry.active().cloned())) {
        (Some(shape), Some(plugin)) => {
            use cc_router_plugin_spec::search_plugin::BackendKind;
            if !plugin.is_active() {
                return Ok(crate::proxy::search_fulfill::failure_response(
                    &shape,
                    &request_body,
                    model,
                    is_streaming,
                    "联网搜索插件未启用或参数不完整",
                ));
            }
            match plugin.backend() {
                BackendKind::Api => {
                    return Ok(crate::proxy::search_fulfill::fulfill_api(
                        state,
                        &plugin,
                        &shape,
                        &request_body,
                        model,
                        is_streaming,
                        ctx,
                    )
                    .await);
                }
                BackendKind::Model => match crate::proxy::search_fulfill::model_route(state, &plugin, &mut request_body).await {
                    Ok(cfg) => {
                        vm_config = cfg;
                        vm_name = vm_config.name.clone();
                        search_ctx = crate::proxy::search_fulfill::with_applied(ctx, &plugin, None);
                        &search_ctx
                    }
                    Err(e) => {
                        tracing::warn!(plugin = %plugin.plugin_id, error = %e, "联网搜索插件无法转交模型");
                        return Ok(crate::proxy::search_fulfill::failure_response(&shape, &request_body, model, is_streaming, &e));
                    }
                },
            }
        }
        _ => ctx,
    };
    let is_fallback = vm_name.is_fallback();
    if vm_config.subscription_ids.is_empty() {
        return Ok(overloaded::response(vm_name.clone(), &[]));
    }

    let now_instant = Instant::now();
    let pinned: Option<RouteTarget> = match (vm_config.mode, ctx.session_key.as_deref()) {
        (RoutingMode::Sticky, Some(key)) => {
            let mut t = state
                .session_affinity
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            t.get(vm_name.clone(), key, now_instant)
        }
        _ => None,
    };
    // 本次请求的本地挂钟时刻只取这一次: 调度过滤、每个 attempt (含 retry) 的 model 改写与
    // 503 摘要都用它, 否则跨整点 / 半点的一瞬会出现「调度认为可用、改写时却没有模型」。
    let clock = WallClock::now();
    let subs_map = state.subscriptions.read().await.clone();
    let order = build_candidate_order(&vm_config, &subs_map, Utc::now(), clock, pinned.as_ref()).await;
    drop(subs_map);

    if order.candidate_ids.is_empty() {
        let subs_map = state.subscriptions.read().await;
        let mut summary = Vec::new();
        let now = Utc::now();
        for sub_id in &vm_config.unique_subscription_ids() {
            if let Some(rt) = subs_map.get(sub_id) {
                let g = rt.read().await;
                let reason = unavailable_reason(&g, vm_name.clone(), now, clock);
                summary.push(format!("- {}: {}", g.row.display_name, reason));
            }
        }
        state.notify.emit(crate::notify::NotifyEvent::RequestsAllFailed {
            virtual_model: vm_name.as_str().to_string(),
            count: 1,
        });
        return Ok(overloaded::response_with_summary(vm_name.clone(), &summary));
    }

    // 更新轮询索引（round_robin / sticky 未命中时；sticky 命中钉住返回 None 不前进）
    if let Some(idx) = order.chosen_index {
        let mut guard = state.virtual_models.write().await;
        if let Some(cfg) = guard.get_mut(&vm_name) {
            cfg.last_used_index = idx;
        }
    }

    let mut retry_count: u32 = 0;
    // 一次 dispatch 可能产生多个 attempt(每次 retry 一行日志)。每个 attempt 用独立 id,
    // 避免 PRIMARY KEY 冲突 + 让用户在 Logs 页能看到每次 retry 的具体错误。
    let dispatch_id = Uuid::new_v4();
    // 读一次 settings.debug_mode 给整个 dispatch 期间所有 attempt 共用,
    // 避免 attempt 循环里多次过 RwLock(单次 dispatch 期间 toggle 切换的窗口无实际价值)。
    let debug_mode = state.settings.read().await.debug_mode;
    // debug_mode 下每次 retry 写盘的 client body 字节序列, 单次 dispatch 内一致, 序列化一次复用。
    let client_bytes_cached: Option<Vec<u8>> = if debug_mode {
        Some(serde_json::to_vec(&request_body).unwrap_or_default())
    } else {
        None
    };

    // B: fallback 下因未配置兜底槽被跳过的翻译类订阅, 攒起来给 503 summary 用,
    // 否则「订阅明明 Available 却 503」无从排查。
    let mut skipped_no_fallback_slot: Vec<String> = Vec::new();
    // systemone 订阅误入对话路径 (历史数据兜底) 时跳过, 同样记入 503 summary。
    let mut skipped_wrong_protocol: Vec<String> = Vec::new();
    // 四槽此刻没有模型 (调度后订阅被编辑) 时跳过, 同样记入 503 summary。
    let mut skipped_no_slot_model: Vec<String> = Vec::new();
    // 透传路径上最近一次真实 attempt 的上游 4xx: 全部候选失败时原样回给客户端
    // (Claude Code 的能力拒绝重试要匹配上游原文), 而不是换成 503 摘要。
    // 每次真正发请求前清空, 所以只代表「最后一次尝试」。
    let mut last_upstream_error: Option<response_headers::UpstreamError> = None;

    // 本次请求已经真正发过请求的订阅。自定义模型里同一订阅可以绑多次 (不同上游模型, issue #80):
    // 前一次尝试若让它进入 429 / 401 / 冷却, 同一请求里不再拿它的另一个模型去撞;
    // 只是 5xx / 400 这类不改变可调度性的失败, 照常换它的下一个模型试。
    let mut attempted: Vec<Uuid> = Vec::new();

    for (position, sub_id) in order.candidates().collect::<Vec<_>>() {
        let attempt_id = Uuid::new_v4();
        // 路由高亮使用配置绑定, 不受协议翻译改写实际模型名影响。
        let upstream_model = vm_config.upstream_at(position);
        let rt = {
            let subs_map = state.subscriptions.read().await;
            subs_map.get(&sub_id).cloned()
        };
        let Some(rt) = rt else { continue };
        if attempted.contains(&sub_id) && !rt.read().await.is_dispatchable(Utc::now()) {
            info!(%sub_id, position, "repeated subscription became unavailable earlier in this request; skipped");
            continue;
        }

        // 运行时守卫: systemone 订阅不进对话路径 (写入 / 导入已拦, 这里兜历史数据)。
        {
            let g = rt.read().await;
            if !vm_name.accepts(g.row.endpoint_protocol) {
                warn!(%sub_id, display_name = %g.row.display_name, "systemone subscription skipped on chat path");
                skipped_wrong_protocol.push(g.row.display_name.clone());
                continue;
            }
        }

        // 四槽: 此刻生效模型 (时段规则 → 默认); 没有则跳过此候选, 不发请求不计 retry。
        let slot_model = {
            let g = rt.read().await;
            match candidate_model_or_skip(&g.row, vm_name.clone(), clock) {
                Ok(m) => m,
                Err(reason) => {
                    warn!(%sub_id, display_name = %g.row.display_name, reason, "candidate skipped: slot has no model at this time");
                    skipped_no_slot_model.push(g.row.display_name.clone());
                    continue;
                }
            }
        };

        // 从订阅 row snapshot 读取所有连接信息(snapshot 模型: 不再回查 state.providers)
        let (
            provider_id,
            endpoint_id,
            real_model,
            display_name,
            url,
            auth_header_name,
            auth_header_format,
            auth_header_value,
            api_key_raw,
            required_headers,
            required_tagged,
            source_hints,
            forward_headers,
            header_policy,
            auth_type,
            oauth_metadata,
            forced_effort,
            fallback_override,
        ) = {
            let guard = rt.read().await;
            // fallback: 订阅配置了兜底槽则改写为槽值, 否则透传原始 model;
            // 其他四个虚拟模型用上面按时段求出的生效模型。
            let fallback_override: Option<String> = if is_fallback {
                guard.row.model_slots.fallback_model().map(str::to_string)
            } else {
                None
            };
            let real_model = match upstream_model.map(str::to_owned).or(slot_model) {
                Some(m) => m,
                None => fallback_override
                    .clone()
                    .unwrap_or_else(|| model.to_string()),
            };
            // 订阅槽位级 forced effort: 用户给该订阅的该槽位固定了档位时, 丢弃客户端传入的
            // effort 强制使用它 (fallback 恒 None, 见 [`slot_forced_effort`])。
            let forced_effort = slot_forced_effort(&guard.row, vm_name.clone(), clock);
            (
                guard.row.provider_id.clone(),
                guard.row.endpoint_id.clone(),
                real_model,
                guard.row.display_name.clone(),
                guard.row.messages_url(),
                guard.row.auth_header_name.clone(),
                guard.row.auth_header_format.clone(),
                guard.row.auth_header_value(),
                guard.row.api_key.clone(),
                guard.row.resolved_required_headers(),
                guard.row.resolved_required_headers_tagged(),
                guard.row.source_hints(),
                guard.row.forward_headers.clone(),
                guard.row.header_policy.clone(),
                guard.row.auth_type,
                guard.row.oauth_metadata.clone(),
                forced_effort,
                fallback_override,
            )
        };
        let oauth_refresh_token = oauth_metadata.refresh_token.clone();
        let oauth_account_id = oauth_metadata.account_id.clone();

        // 翻译类 6 分支 (非 ApiKey) 与 fallback 透传互斥: 翻译层必须有确定的 model 改写目标。
        // 订阅配置了兜底槽 (fallback_override) 时改写目标存在, 正常参与 fallback;
        // 未配置则跳过此候选 (不发请求、不计 retry), 并记入 503 summary 供排查。
        if is_fallback
            && fallback_override.is_none()
            && !matches!(auth_type, AuthType::ApiKey)
        {
            warn!(
                %sub_id,
                %display_name,
                ?auth_type,
                "translation-type subscription skipped under fallback (no fallback slot configured)"
            );
            skipped_no_fallback_slot.push(display_name.clone());
            continue;
        }

        // sticky: 候选真正被交付请求时才钉 (含 retry 切下家; 不弹回); 放在所有「跳过不试」的
        // continue 之后
        if vm_config.mode == RoutingMode::Sticky {
            if let Some(key) = ctx.session_key.as_deref() {
                let mut t = state
                    .session_affinity
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let target = vm_config.target_at(position)
                    .unwrap_or(RouteTarget { subscription_id: sub_id, upstream_model: None });
                t.pin(vm_name.clone(), key, target, Instant::now());
            }
        }
        attempted.push(sub_id);
        last_upstream_error = None;
        // Per-attempt timing includes auth/HTTP header wait, not previous retries.
        let start = Instant::now();

        // ChatGPT OAuth 分支: 走独立的 dispatch + 翻译层 (proxy::oauth_dispatch).
        if matches!(auth_type, AuthType::ChatgptOauth) {
            // 改写 model 字段后给翻译层 (fallback 走到这里必然带兜底槽, real_model 已是槽值)
            let mut oauth_body = request_body.clone();
            oauth_body["model"] = Value::String(real_model.clone());

            let (yaml_expose_reasoning, yaml_default_effort) =
                provider_reasoning_defaults(state, &provider_id);
            // 本次 attempt 的思考强度三格 (纯观测, 与上面的 resolver 同参同源)
            let effort_log = translation_effort_log(
                &request_body,
                forced_effort.as_deref(),
                yaml_default_effort.as_deref(),
            );
            let codex_extras = CodexExtras {
                reasoning_effort: resolve_reasoning_effort(
                    &request_body,
                    forced_effort.as_deref(),
                    yaml_default_effort.as_deref(),
                ),
                expose_reasoning: yaml_expose_reasoning,
                prompt_cache_key: ctx
                    .session_key
                    .as_deref()
                    .map(crate::proxy::session_key::derive_prompt_cache_key),
            };

            emit_attempt_started(state, sub_id, vm_name.clone(), upstream_model, ctx);
            let mut upstream_capture = crate::proxy::header_log::UpstreamHeaderCapture::default();
            upstream_capture.dump = attempt_dump(state, attempt_id, client_bytes_cached.as_deref(), ctx, true);
            let dispatch_res = oauth_dispatch::dispatch_oauth_attempt(
                &state.http_client,
                state.chatgpt_oauth.clone(),
                sub_id,
                oauth_refresh_token,
                oauth_account_id,
                url.clone(),
                &oauth_body,
                is_streaming,
                forward_headers.clone(),
                client_headers.clone(),
                required_headers.clone(),
                codex_extras,
                &mut upstream_capture,
                ctx.log_headers,
            )
            .await;
            // 本 attempt 的 ctx 带上采集到的上游两组头, 之后所有日志行都从它取。
            let attempt_ctx = ctx.with_upstream_headers(upstream_capture, &source_hints, &client_headers, start);
            let ctx = &attempt_ctx;

            let total_ms = start.elapsed().as_millis() as u64;
            match dispatch_res {
                Ok(ok) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, true);
                    return Ok(oauth_dispatch::finalize_oauth_response(
                        ok,
                        vm_name.clone(),
                        attempt_id,
                        sub_id,
                        provider_id,
                        endpoint_id,
                        real_model,
                        display_name,
                        retry_count,
                        start,
                        state.request_log_tx.clone(),
                        state.event_log_tx.clone(),
                        state.db.clone(),
                        state.app_handle.clone(),
                        rt.clone(),
                        ctx.clone(),
                        effort_log.clone(),
                    ));
                }
                Err(err) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                    let (event, retryable) = match &err {
                        OAuthDispatchError::Auth(_) => (state_machine::Event::HttpStatus(401), false),
                        OAuthDispatchError::Upstream { status, .. } => {
                            let s = status.unwrap_or(502);
                            let retryable =
                                matches!(classify_response(s, None), ShouldRetry::Yes(_));
                            (state_machine::Event::HttpStatus(s), retryable)
                        }
                    };
                    let _ = state_machine::apply(
                        &state.db,
                        &state.app_handle,
                        &state.event_log_tx,
                        rt.clone(),
                        event,
                    )
                    .await;

                    let err_msg = match &err {
                        OAuthDispatchError::Auth(m) => m.clone(),
                        OAuthDispatchError::Upstream { message, .. } => message.clone(),
                    };
                    let entry = RequestLogEntry {
                        id: attempt_id,
                        timestamp_ms: chrono::Utc::now().timestamp_millis(),
                        virtual_model_name: vm_name.clone(),
                        subscription_id: sub_id,
                        provider_id: provider_id.clone(),
                        endpoint_id: endpoint_id.clone(),
                        real_model_name: real_model.clone(),
                        response_model_name: None,
                        is_streaming,
                        status: RequestStatus::Error,
                        http_status: match &err {
                            OAuthDispatchError::Upstream { status, .. } => *status,
                            _ => Some(401),
                        },
                        ttft_ms: None,
                        first_content_ms: None,
                        total_latency_ms: Some(total_ms),
                        upstream_input_tokens: None,
                        upstream_output_tokens: None,
                        upstream_cache_creation: None,
                        upstream_cache_read: None,
                        retry_count,
                        error_message: Some(err_msg.clone()),
                        upstream_response_body: Some(truncate_body(&err_msg, ERROR_BODY_LIMIT)),
                        monitor_session: ctx.monitor_session(),
                        trace_id: ctx.trace_id.clone(),
                        client_tool: ctx.info.tool,
                        client_user_agent: ctx.info.user_agent.clone(),
                        client_version: ctx.info.version.clone(),
                        client_ip: ctx.ip.clone(),
                        entry_kind: Some(ctx.entry_kind.as_str()),
                        downstream_http_version: ctx.http_version.clone(),
                        client_effort: effort_log.client.clone(),
                        effective_effort: effort_log.effective.clone(),
                        effort_source: effort_log.source,
                        upstream_effort: None,
                        tool_calls: ToolLogFields::request_only(&ctx.tools),
                        headers: ctx.header_log(),
                        net: ctx.net_log(),
                        plugins_applied: ctx.plugins_applied.clone(),
                    };
                    let _ = state.request_log_tx.try_send(entry);

                    if retryable {
                        retry_count += 1;
                        continue;
                    }
                    return Ok(oauth_dispatch::build_error_response(&err));
                }
            }
        }

        // Kiro OAuth 分支: 凭据走 AWS Builder ID OIDC 或 Kiro IDE JSON 文件,
        // 上游为 AWS CodeWhisperer (二进制 Event Stream), 协议完全独立, 与 codex 互不污染.
        //
        // 本分支刻意不读 forced_effort: CodeWhisperer 协议没有 reasoning 字段 (见 kiro.yaml
        // 的 expose_reasoning: false 与 kiro_codewhisperer.rs 丢弃客户端 thinking 块的注释)。
        // 即便订阅的 slot_efforts 里存了值也不读, 前端已把 Kiro 订阅的 effort 下拉灰掉。
        if matches!(auth_type, AuthType::KiroOauth) {
            // CodeWhisperer 协议没有 reasoning 字段 → effective/source 恒 None, 只记客户端值
            let effort_log = kiro_effort_log(&request_body);
            let mut kiro_body = request_body.clone();
            kiro_body["model"] = Value::String(real_model.clone());
            emit_attempt_started(state, sub_id, vm_name.clone(), upstream_model, ctx);
            let mut upstream_capture = crate::proxy::header_log::UpstreamHeaderCapture::default();
            upstream_capture.dump = attempt_dump(state, attempt_id, client_bytes_cached.as_deref(), ctx, true);
            let dispatch_res = oauth_dispatch::dispatch_kiro_attempt(
                &state.http_client,
                state.kiro_oauth.clone(),
                sub_id,
                oauth_metadata.clone(),
                url.clone(),
                &kiro_body,
                is_streaming,
                forward_headers.clone(),
                client_headers.clone(),
                required_headers.clone(),
                &mut upstream_capture,
                ctx.log_headers,
            )
            .await;
            // 本 attempt 的 ctx 带上采集到的上游两组头, 之后所有日志行都从它取。
            let attempt_ctx = ctx.with_upstream_headers(upstream_capture, &source_hints, &client_headers, start);
            let ctx = &attempt_ctx;

            let total_ms = start.elapsed().as_millis() as u64;
            match dispatch_res {
                Ok(ok) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, true);
                    return Ok(oauth_dispatch::finalize_kiro_response(
                        ok,
                        vm_name.clone(),
                        attempt_id,
                        sub_id,
                        provider_id,
                        endpoint_id,
                        real_model,
                        display_name,
                        retry_count,
                        start,
                        state.request_log_tx.clone(),
                        state.event_log_tx.clone(),
                        state.db.clone(),
                        state.app_handle.clone(),
                        rt.clone(),
                        ctx.clone(),
                        effort_log.clone(),
                    ));
                }
                Err(err) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                    let (event, retryable) = match &err {
                        OAuthDispatchError::Auth(_) => (state_machine::Event::HttpStatus(401), false),
                        OAuthDispatchError::Upstream { status, .. } => {
                            let s = status.unwrap_or(502);
                            let retryable =
                                matches!(classify_response(s, None), ShouldRetry::Yes(_));
                            (state_machine::Event::HttpStatus(s), retryable)
                        }
                    };
                    let _ = state_machine::apply(
                        &state.db,
                        &state.app_handle,
                        &state.event_log_tx,
                        rt.clone(),
                        event,
                    )
                    .await;

                    let err_msg = match &err {
                        OAuthDispatchError::Auth(m) => m.clone(),
                        OAuthDispatchError::Upstream { message, .. } => message.clone(),
                    };
                    let entry = RequestLogEntry {
                        id: attempt_id,
                        timestamp_ms: chrono::Utc::now().timestamp_millis(),
                        virtual_model_name: vm_name.clone(),
                        subscription_id: sub_id,
                        provider_id: provider_id.clone(),
                        endpoint_id: endpoint_id.clone(),
                        real_model_name: real_model.clone(),
                        response_model_name: None,
                        is_streaming,
                        status: RequestStatus::Error,
                        http_status: match &err {
                            OAuthDispatchError::Upstream { status, .. } => *status,
                            _ => Some(401),
                        },
                        ttft_ms: None,
                        first_content_ms: None,
                        total_latency_ms: Some(total_ms),
                        upstream_input_tokens: None,
                        upstream_output_tokens: None,
                        upstream_cache_creation: None,
                        upstream_cache_read: None,
                        retry_count,
                        error_message: Some(err_msg.clone()),
                        upstream_response_body: Some(truncate_body(&err_msg, ERROR_BODY_LIMIT)),
                        monitor_session: ctx.monitor_session(),
                        trace_id: ctx.trace_id.clone(),
                        client_tool: ctx.info.tool,
                        client_user_agent: ctx.info.user_agent.clone(),
                        client_version: ctx.info.version.clone(),
                        client_ip: ctx.ip.clone(),
                        entry_kind: Some(ctx.entry_kind.as_str()),
                        downstream_http_version: ctx.http_version.clone(),
                        client_effort: effort_log.client.clone(),
                        effective_effort: effort_log.effective.clone(),
                        effort_source: effort_log.source,
                        upstream_effort: None,
                        tool_calls: ToolLogFields::request_only(&ctx.tools),
                        headers: ctx.header_log(),
                        net: ctx.net_log(),
                        plugins_applied: ctx.plugins_applied.clone(),
                    };
                    let _ = state.request_log_tx.try_send(entry);

                    if retryable {
                        retry_count += 1;
                        continue;
                    }
                    return Ok(oauth_dispatch::build_error_response(&err));
                }
            }
        }

        // Gemini 分支: Google AI Studio API key + Gemini generateContent 协议翻译.
        // 与 OAuth 分支不同, auth 仍是 api_key (而非 OAuth token), 但响应/请求体走独立翻译路径
        // (Anthropic Messages ↔ Gemini contents/parts). model 嵌在 URL 路径里, 由 dispatch 层
        // 做 `{model}` 占位符替换 (fallback 走到这里必然带兜底槽, real_model 已是槽值).
        if matches!(auth_type, AuthType::GeminiApiKey) {
            let (yaml_expose_reasoning, yaml_default_effort) =
                provider_reasoning_defaults(state, &provider_id);
            // 思考强度: 日志必须复用 Gemini 自己的 resolver (层序与 resolve_reasoning_effort 不同),
            // 否则会记下一个从未发往上游的档位。
            let (thinking_budget, budget_source) = resolve_thinking_budget_with_source(
                &request_body,
                forced_effort.as_deref(),
                yaml_default_effort.as_deref(),
            );
            let effort_log = gemini_effort_log(&request_body, thinking_budget, budget_source);
            let gemini_extras = GeminiExtras {
                thinking_budget,
                include_thoughts: yaml_expose_reasoning,
            };

            emit_attempt_started(state, sub_id, vm_name.clone(), upstream_model, ctx);
            let mut upstream_capture = crate::proxy::header_log::UpstreamHeaderCapture::default();
            upstream_capture.dump = attempt_dump(state, attempt_id, client_bytes_cached.as_deref(), ctx, true);
            let dispatch_res = gemini_dispatch::dispatch_gemini_attempt(
                &state.http_client,
                auth_header_value.clone(),
                auth_header_name.clone(),
                url.clone(),
                real_model.clone(),
                &request_body,
                is_streaming,
                forward_headers.clone(),
                client_headers.clone(),
                required_headers.clone(),
                gemini_extras,
                &mut upstream_capture,
                ctx.log_headers,
                &api_key_raw,
            )
            .await;
            // 本 attempt 的 ctx 带上采集到的上游两组头, 之后所有日志行都从它取。
            let attempt_ctx = ctx.with_upstream_headers(upstream_capture, &source_hints, &client_headers, start);
            let ctx = &attempt_ctx;

            let total_ms = start.elapsed().as_millis() as u64;
            match dispatch_res {
                Ok(ok) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, true);
                    return Ok(gemini_dispatch::finalize_gemini_response(
                        ok,
                        vm_name.clone(),
                        attempt_id,
                        sub_id,
                        provider_id,
                        endpoint_id,
                        real_model,
                        display_name,
                        retry_count,
                        start,
                        state.request_log_tx.clone(),
                        state.event_log_tx.clone(),
                        state.db.clone(),
                        state.app_handle.clone(),
                        rt.clone(),
                        ctx.clone(),
                        effort_log.clone(),
                    ));
                }
                Err(err) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                    let (event, retryable) = match &err {
                        OAuthDispatchError::Auth(_) => (state_machine::Event::HttpStatus(401), false),
                        OAuthDispatchError::Upstream { status, .. } => {
                            let s = status.unwrap_or(502);
                            let retryable =
                                matches!(classify_response(s, None), ShouldRetry::Yes(_));
                            (state_machine::Event::HttpStatus(s), retryable)
                        }
                    };
                    let _ = state_machine::apply(
                        &state.db,
                        &state.app_handle,
                        &state.event_log_tx,
                        rt.clone(),
                        event,
                    )
                    .await;

                    let err_msg = match &err {
                        OAuthDispatchError::Auth(m) => m.clone(),
                        OAuthDispatchError::Upstream { message, .. } => message.clone(),
                    };
                    let entry = RequestLogEntry {
                        id: attempt_id,
                        timestamp_ms: chrono::Utc::now().timestamp_millis(),
                        virtual_model_name: vm_name.clone(),
                        subscription_id: sub_id,
                        provider_id: provider_id.clone(),
                        endpoint_id: endpoint_id.clone(),
                        real_model_name: real_model.clone(),
                        response_model_name: None,
                        is_streaming,
                        status: RequestStatus::Error,
                        http_status: match &err {
                            OAuthDispatchError::Upstream { status, .. } => *status,
                            _ => Some(401),
                        },
                        ttft_ms: None,
                        first_content_ms: None,
                        total_latency_ms: Some(total_ms),
                        upstream_input_tokens: None,
                        upstream_output_tokens: None,
                        upstream_cache_creation: None,
                        upstream_cache_read: None,
                        retry_count,
                        error_message: Some(err_msg.clone()),
                        upstream_response_body: Some(truncate_body(&err_msg, ERROR_BODY_LIMIT)),
                        monitor_session: ctx.monitor_session(),
                        trace_id: ctx.trace_id.clone(),
                        client_tool: ctx.info.tool,
                        client_user_agent: ctx.info.user_agent.clone(),
                        client_version: ctx.info.version.clone(),
                        client_ip: ctx.ip.clone(),
                        entry_kind: Some(ctx.entry_kind.as_str()),
                        downstream_http_version: ctx.http_version.clone(),
                        client_effort: effort_log.client.clone(),
                        effective_effort: effort_log.effective.clone(),
                        effort_source: effort_log.source,
                        upstream_effort: None,
                        tool_calls: ToolLogFields::request_only(&ctx.tools),
                        headers: ctx.header_log(),
                        net: ctx.net_log(),
                        plugins_applied: ctx.plugins_applied.clone(),
                    };
                    let _ = state.request_log_tx.try_send(entry);

                    if retryable {
                        retry_count += 1;
                        continue;
                    }
                    return Ok(oauth_dispatch::build_error_response(&err));
                }
            }
        }

        // Gemini Interactions 分支: Google 新 /v1beta/interactions 接口 + 协议翻译 (与旧 generateContent
        // 完全不同的请求/响应形态). model 在 body 里 (不嵌 URL), URL 固定.
        if matches!(auth_type, AuthType::GeminiInteractionsApiKey) {
            let (yaml_expose_reasoning, yaml_default_effort) =
                provider_reasoning_defaults(state, &provider_id);
            // 思考强度: 同上, 日志复用 Interactions 自己的 resolver (层序又与 generateContent 不同)。
            let (thinking_level, level_source) = resolve_thinking_level_with_source(
                &request_body,
                forced_effort.as_deref(),
                yaml_default_effort.as_deref(),
            );
            let effort_log = gemini_interactions_effort_log(
                &request_body,
                thinking_level.as_deref(),
                level_source,
            );
            let interactions_extras = InteractionsExtras {
                thinking_level,
                include_thoughts: yaml_expose_reasoning,
            };

            // debug_mode 下给 dispatch + finalize 共用同一 channel; 关时传 None 零成本。
            let dump_tx = if debug_mode {
                Some(state.body_dump_tx.clone())
            } else {
                None
            };

            emit_attempt_started(state, sub_id, vm_name.clone(), upstream_model, ctx);
            let mut upstream_capture = crate::proxy::header_log::UpstreamHeaderCapture::default();
            // 这条 dispatch 自己落客户端体与出站 / 响应体, 这里只补翻译前的入站体。
            let _ = attempt_dump(state, attempt_id, client_bytes_cached.as_deref(), ctx, false);
            let dispatch_res = gemini_interactions_dispatch::dispatch_gemini_interactions_attempt(
                &state.http_client,
                auth_header_value.clone(),
                auth_header_name.clone(),
                url.clone(),
                real_model.clone(),
                &request_body,
                is_streaming,
                forward_headers.clone(),
                client_headers.clone(),
                required_headers.clone(),
                interactions_extras,
                attempt_id,
                dump_tx.clone(),
                &mut upstream_capture,
                ctx.log_headers,
                &api_key_raw,
            )
            .await;
            // 本 attempt 的 ctx 带上采集到的上游两组头, 之后所有日志行都从它取。
            let attempt_ctx = ctx.with_upstream_headers(upstream_capture, &source_hints, &client_headers, start);
            let ctx = &attempt_ctx;

            let total_ms = start.elapsed().as_millis() as u64;
            match dispatch_res {
                Ok(ok) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, true);
                    return Ok(gemini_interactions_dispatch::finalize_gemini_interactions_response(
                        ok,
                        vm_name.clone(),
                        attempt_id,
                        sub_id,
                        provider_id,
                        endpoint_id,
                        real_model,
                        display_name,
                        retry_count,
                        start,
                        state.request_log_tx.clone(),
                        state.event_log_tx.clone(),
                        state.db.clone(),
                        state.app_handle.clone(),
                        rt.clone(),
                        ctx.clone(),
                        effort_log.clone(),
                        dump_tx,
                    ));
                }
                Err(err) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                    let (event, retryable) = match &err {
                        OAuthDispatchError::Auth(_) => (state_machine::Event::HttpStatus(401), false),
                        OAuthDispatchError::Upstream { status, .. } => {
                            let s = status.unwrap_or(502);
                            let retryable =
                                matches!(classify_response(s, None), ShouldRetry::Yes(_));
                            (state_machine::Event::HttpStatus(s), retryable)
                        }
                    };
                    let _ = state_machine::apply(
                        &state.db,
                        &state.app_handle,
                        &state.event_log_tx,
                        rt.clone(),
                        event,
                    )
                    .await;

                    let err_msg = match &err {
                        OAuthDispatchError::Auth(m) => m.clone(),
                        OAuthDispatchError::Upstream { message, .. } => message.clone(),
                    };
                    let entry = RequestLogEntry {
                        id: attempt_id,
                        timestamp_ms: chrono::Utc::now().timestamp_millis(),
                        virtual_model_name: vm_name.clone(),
                        subscription_id: sub_id,
                        provider_id: provider_id.clone(),
                        endpoint_id: endpoint_id.clone(),
                        real_model_name: real_model.clone(),
                        response_model_name: None,
                        is_streaming,
                        status: RequestStatus::Error,
                        http_status: match &err {
                            OAuthDispatchError::Upstream { status, .. } => *status,
                            _ => Some(401),
                        },
                        ttft_ms: None,
                        first_content_ms: None,
                        total_latency_ms: Some(total_ms),
                        upstream_input_tokens: None,
                        upstream_output_tokens: None,
                        upstream_cache_creation: None,
                        upstream_cache_read: None,
                        retry_count,
                        error_message: Some(err_msg.clone()),
                        upstream_response_body: Some(truncate_body(&err_msg, ERROR_BODY_LIMIT)),
                        monitor_session: ctx.monitor_session(),
                        trace_id: ctx.trace_id.clone(),
                        client_tool: ctx.info.tool,
                        client_user_agent: ctx.info.user_agent.clone(),
                        client_version: ctx.info.version.clone(),
                        client_ip: ctx.ip.clone(),
                        entry_kind: Some(ctx.entry_kind.as_str()),
                        downstream_http_version: ctx.http_version.clone(),
                        client_effort: effort_log.client.clone(),
                        effective_effort: effort_log.effective.clone(),
                        effort_source: effort_log.source,
                        upstream_effort: None,
                        tool_calls: ToolLogFields::request_only(&ctx.tools),
                        headers: ctx.header_log(),
                        net: ctx.net_log(),
                        plugins_applied: ctx.plugins_applied.clone(),
                    };
                    let _ = state.request_log_tx.try_send(entry);

                    if retryable {
                        retry_count += 1;
                        continue;
                    }
                    return Ok(oauth_dispatch::build_error_response(&err));
                }
            }
        }

        // OpenAI Responses (API key) 分支: 走独立的 dispatch + 翻译层 (proxy::openai_responses_dispatch).
        // 客户端 stream 决定上游 stream; reasoning 双向支持.
        if matches!(auth_type, AuthType::OpenaiResponsesApiKey) {
            // 自定义路径 (provider_id == custom-openai) 未注册到 providers map,
            // 走 provider_reasoning_defaults 兜底 (expose=true + medium effort)。
            let (yaml_expose_reasoning, yaml_default_effort) =
                provider_reasoning_defaults(state, &provider_id);
            // 本次 attempt 的思考强度三格 (纯观测, 与上面的 resolver 同参同源)
            let effort_log = translation_effort_log(
                &request_body,
                forced_effort.as_deref(),
                yaml_default_effort.as_deref(),
            );

            // model 改写到 slot 真实模型名 (与 codex / gemini 分支一致)
            let mut openai_body = request_body.clone();
            openai_body["model"] = Value::String(real_model.clone());

            let extras = OpenAiResponsesExtras {
                reasoning_effort: resolve_reasoning_effort(
                    &request_body,
                    forced_effort.as_deref(),
                    yaml_default_effort.as_deref(),
                ),
                expose_reasoning: yaml_expose_reasoning,
                // DeepSeek /v1/responses 走独立方言 (明文 reasoning + placeholder 注入),
                // 由订阅 URL / 真实模型名识别 —— custom-openai 无 yaml 可挂配置
                dialect: detect_responses_dialect(&url, &real_model),
                prompt_cache_key: ctx
                    .session_key
                    .as_deref()
                    .map(crate::proxy::session_key::derive_prompt_cache_key),
            };

            emit_attempt_started(state, sub_id, vm_name.clone(), upstream_model, ctx);
            let mut upstream_capture = crate::proxy::header_log::UpstreamHeaderCapture::default();
            upstream_capture.dump = attempt_dump(state, attempt_id, client_bytes_cached.as_deref(), ctx, true);
            let dispatch_res = openai_responses_dispatch::dispatch_openai_responses_attempt(
                &state.http_client,
                api_key_raw.clone(),
                auth_header_name.clone(),
                auth_header_format.clone(),
                url.clone(),
                &openai_body,
                is_streaming,
                forward_headers.clone(),
                client_headers.clone(),
                required_headers.clone(),
                extras,
                &mut upstream_capture,
                ctx.log_headers,
            )
            .await;
            // 本 attempt 的 ctx 带上采集到的上游两组头, 之后所有日志行都从它取。
            let attempt_ctx = ctx.with_upstream_headers(upstream_capture, &source_hints, &client_headers, start);
            let ctx = &attempt_ctx;

            let total_ms = start.elapsed().as_millis() as u64;
            match dispatch_res {
                Ok(ok) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, true);
                    return Ok(openai_responses_dispatch::finalize_openai_responses(
                        ok,
                        vm_name.clone(),
                        attempt_id,
                        sub_id,
                        provider_id,
                        endpoint_id,
                        real_model,
                        display_name,
                        retry_count,
                        start,
                        state.request_log_tx.clone(),
                        state.event_log_tx.clone(),
                        state.db.clone(),
                        state.app_handle.clone(),
                        rt.clone(),
                        ctx.clone(),
                        effort_log.clone(),
                    ));
                }
                Err(err) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                    let (event, retryable) = match &err {
                        OAuthDispatchError::Auth(_) => (state_machine::Event::HttpStatus(401), false),
                        OAuthDispatchError::Upstream { status, .. } => {
                            let s = status.unwrap_or(502);
                            let retryable =
                                matches!(classify_response(s, None), ShouldRetry::Yes(_));
                            (state_machine::Event::HttpStatus(s), retryable)
                        }
                    };
                    let _ = state_machine::apply(
                        &state.db,
                        &state.app_handle,
                        &state.event_log_tx,
                        rt.clone(),
                        event,
                    )
                    .await;

                    let err_msg = match &err {
                        OAuthDispatchError::Auth(m) => m.clone(),
                        OAuthDispatchError::Upstream { message, .. } => message.clone(),
                    };
                    let entry = RequestLogEntry {
                        id: attempt_id,
                        timestamp_ms: chrono::Utc::now().timestamp_millis(),
                        virtual_model_name: vm_name.clone(),
                        subscription_id: sub_id,
                        provider_id: provider_id.clone(),
                        endpoint_id: endpoint_id.clone(),
                        real_model_name: real_model.clone(),
                        response_model_name: None,
                        is_streaming,
                        status: RequestStatus::Error,
                        http_status: match &err {
                            OAuthDispatchError::Upstream { status, .. } => *status,
                            _ => Some(401),
                        },
                        ttft_ms: None,
                        first_content_ms: None,
                        total_latency_ms: Some(total_ms),
                        upstream_input_tokens: None,
                        upstream_output_tokens: None,
                        upstream_cache_creation: None,
                        upstream_cache_read: None,
                        retry_count,
                        error_message: Some(err_msg.clone()),
                        upstream_response_body: Some(truncate_body(&err_msg, ERROR_BODY_LIMIT)),
                        monitor_session: ctx.monitor_session(),
                        trace_id: ctx.trace_id.clone(),
                        client_tool: ctx.info.tool,
                        client_user_agent: ctx.info.user_agent.clone(),
                        client_version: ctx.info.version.clone(),
                        client_ip: ctx.ip.clone(),
                        entry_kind: Some(ctx.entry_kind.as_str()),
                        downstream_http_version: ctx.http_version.clone(),
                        client_effort: effort_log.client.clone(),
                        effective_effort: effort_log.effective.clone(),
                        effort_source: effort_log.source,
                        upstream_effort: None,
                        tool_calls: ToolLogFields::request_only(&ctx.tools),
                        headers: ctx.header_log(),
                        net: ctx.net_log(),
                        plugins_applied: ctx.plugins_applied.clone(),
                    };
                    let _ = state.request_log_tx.try_send(entry);

                    if retryable {
                        retry_count += 1;
                        continue;
                    }
                    return Ok(oauth_dispatch::build_error_response(&err));
                }
            }
        }

        // OpenAI Chat Completions (API key) 分支: 走独立的 dispatch + 翻译层
        // (proxy::openai_chat_completions_dispatch). 与 OpenaiResponsesApiKey 并列, 都是 OpenAI
        // 协议家族但 SSE 状态机不同 (chat completions 是 delta.{content,tool_calls[i]} 增量,
        // responses 是 output_item.added 事件). 覆盖 DeepSeek/Together/Groq/Ollama 等兼容生态.
        if matches!(auth_type, AuthType::OpenaiChatCompletionsApiKey) {
            let (yaml_expose_reasoning, yaml_default_effort) =
                provider_reasoning_defaults(state, &provider_id);
            // 本次 attempt 的思考强度三格 (纯观测, 与上面的 resolver 同参同源)
            let effort_log = translation_effort_log(
                &request_body,
                forced_effort.as_deref(),
                yaml_default_effort.as_deref(),
            );

            let mut chat_body = request_body.clone();
            chat_body["model"] = Value::String(real_model.clone());

            let extras = ChatCompletionsExtras {
                reasoning_effort: resolve_reasoning_effort(
                    &request_body,
                    forced_effort.as_deref(),
                    yaml_default_effort.as_deref(),
                ),
                expose_reasoning: yaml_expose_reasoning,
            };

            emit_attempt_started(state, sub_id, vm_name.clone(), upstream_model, ctx);
            let mut upstream_capture = crate::proxy::header_log::UpstreamHeaderCapture::default();
            upstream_capture.dump = attempt_dump(state, attempt_id, client_bytes_cached.as_deref(), ctx, true);
            let dispatch_res =
                openai_chat_completions_dispatch::dispatch_openai_chat_completions_attempt(
                    &state.http_client,
                    api_key_raw.clone(),
                    auth_header_name.clone(),
                    auth_header_format.clone(),
                    url.clone(),
                    &chat_body,
                    is_streaming,
                    forward_headers.clone(),
                    client_headers.clone(),
                    required_headers.clone(),
                    extras,
                &mut upstream_capture,
                ctx.log_headers,
            )
                .await;
            // 本 attempt 的 ctx 带上采集到的上游两组头, 之后所有日志行都从它取。
            let attempt_ctx = ctx.with_upstream_headers(upstream_capture, &source_hints, &client_headers, start);
            let ctx = &attempt_ctx;

            let total_ms = start.elapsed().as_millis() as u64;
            match dispatch_res {
                Ok(ok) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, true);
                    return Ok(
                        openai_chat_completions_dispatch::finalize_openai_chat_completions(
                            ok,
                            vm_name.clone(),
                            attempt_id,
                            sub_id,
                            provider_id,
                            endpoint_id,
                            real_model,
                            display_name,
                            retry_count,
                            start,
                            state.request_log_tx.clone(),
                            state.event_log_tx.clone(),
                            state.db.clone(),
                            state.app_handle.clone(),
                            rt.clone(),
                            ctx.clone(),
                            effort_log.clone(),
                        ),
                    );
                }
                Err(err) => {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                    let (event, retryable) = match &err {
                        OAuthDispatchError::Auth(_) => {
                            (state_machine::Event::HttpStatus(401), false)
                        }
                        OAuthDispatchError::Upstream { status, .. } => {
                            let s = status.unwrap_or(502);
                            let retryable =
                                matches!(classify_response(s, None), ShouldRetry::Yes(_));
                            (state_machine::Event::HttpStatus(s), retryable)
                        }
                    };
                    let _ = state_machine::apply(
                        &state.db,
                        &state.app_handle,
                        &state.event_log_tx,
                        rt.clone(),
                        event,
                    )
                    .await;

                    let err_msg = match &err {
                        OAuthDispatchError::Auth(m) => m.clone(),
                        OAuthDispatchError::Upstream { message, .. } => message.clone(),
                    };
                    let entry = RequestLogEntry {
                        id: attempt_id,
                        timestamp_ms: chrono::Utc::now().timestamp_millis(),
                        virtual_model_name: vm_name.clone(),
                        subscription_id: sub_id,
                        provider_id: provider_id.clone(),
                        endpoint_id: endpoint_id.clone(),
                        real_model_name: real_model.clone(),
                        response_model_name: None,
                        is_streaming,
                        status: RequestStatus::Error,
                        http_status: match &err {
                            OAuthDispatchError::Upstream { status, .. } => *status,
                            _ => Some(401),
                        },
                        ttft_ms: None,
                        first_content_ms: None,
                        total_latency_ms: Some(total_ms),
                        upstream_input_tokens: None,
                        upstream_output_tokens: None,
                        upstream_cache_creation: None,
                        upstream_cache_read: None,
                        retry_count,
                        error_message: Some(err_msg.clone()),
                        upstream_response_body: Some(truncate_body(&err_msg, ERROR_BODY_LIMIT)),
                        monitor_session: ctx.monitor_session(),
                        trace_id: ctx.trace_id.clone(),
                        client_tool: ctx.info.tool,
                        client_user_agent: ctx.info.user_agent.clone(),
                        client_version: ctx.info.version.clone(),
                        client_ip: ctx.ip.clone(),
                        entry_kind: Some(ctx.entry_kind.as_str()),
                        downstream_http_version: ctx.http_version.clone(),
                        client_effort: effort_log.client.clone(),
                        effective_effort: effort_log.effective.clone(),
                        effort_source: effort_log.source,
                        upstream_effort: None,
                        tool_calls: ToolLogFields::request_only(&ctx.tools),
                        headers: ctx.header_log(),
                        net: ctx.net_log(),
                        plugins_applied: ctx.plugins_applied.clone(),
                    };
                    let _ = state.request_log_tx.try_send(entry);

                    if retryable {
                        retry_count += 1;
                        continue;
                    }
                    return Ok(oauth_dispatch::build_error_response(&err));
                }
            }
        }

        // fallback 未配置兜底槽时透传原始 model; 配置了兜底槽或非 fallback 时改写 model
        // (real_model 已在 snapshot 处算好: 兜底槽值或 slot 映射值)。
        //
        // 透传分支 (Anthropic 协议: anthropic/zhipu/deepseek/xiaomi/moonshot/minimax/alibaba 等)
        // 都走这一段, 上游不认 cc-router 自家翻译层 (openai_responses/gemini) 包装的 thinking
        // signature, 必须先剥离, 否则多 provider 轮询下会触发上游 400 "thinking/reasoning_content
        // must be passed back to the API"。详见 [`strip_foreign_thinking_blocks`].
        let (serialized_body, effort_log) = {
            let mut upstream_body = request_body.clone();
            if !is_fallback || fallback_override.is_some() {
                upstream_body["model"] = Value::String(real_model.clone());
            }
            // 订阅槽位级 forced effort 双写 (output_config.effort + thinking.effort).
            // 透传分支没有协议翻译层, 用户设定只能直接改写出站 body。forced_effort 在 snapshot
            // 时已按 is_fallback 归零, 故此处不必再判。规则见 [`force_anthropic_effort`].
            let effort_written = match forced_effort.as_deref() {
                Some(e) => force_anthropic_effort(&mut upstream_body, e),
                None => 0,
            };
            // deepseek 系上游判定 (内置 provider 按 yaml 显式 opt-in; custom 订阅无 yaml,
            // 按 URL/模型名启发式, 见 [`should_inject_thinking_placeholder`]) —— 同时决定
            // 第一道的明文解包与第二道的 placeholder 注入。
            let is_deepseek_like = should_inject_thinking_placeholder(
                state
                    .providers()
                    .get(&provider_id)
                    .map(|p| p.inject_missing_thinking_placeholder),
                &url,
                &real_model,
            );
            // 第一道: drop cc-router 翻译层 (openai_responses/gemini) 包装的 thinking blocks;
            // deepseek 系上游对 openai_responses 明文变体改为解包保文本 (清空 signature)。
            let (dropped_foreign, unwrapped_plaintext) =
                strip_foreign_thinking_blocks(&mut upstream_body, is_deepseek_like);
            // 第二道: 给缺 thinking 的 assistant 消息补空 placeholder. DeepSeek 要求每个含
            // tool_use 的 assistant 消息必须有 thinking block 开头, 否则 400.
            let injected = if is_deepseek_like {
                inject_missing_thinking_placeholders(&mut upstream_body)
            } else {
                0
            };
            // forced_effort 一起打进日志: 用户设了档位但 effort_written == 0 时 (客户端显式
            // thinking.type=disabled), 能直接从 Logs 页看出为什么没生效。
            if dropped_foreign > 0 || unwrapped_plaintext > 0 || injected > 0 || forced_effort.is_some() {
                info!(
                    %attempt_id,
                    %sub_id,
                    %provider_id,
                    dropped_foreign,
                    unwrapped_plaintext,
                    injected,
                    effort_written,
                    forced_effort = ?forced_effort,
                    "sanitized thinking blocks before anthropic passthrough"
                );
            }
            // 透传分支没有翻译层也没有 yaml 默认: slot 真写进 body (effort_written > 0) 才算
            // slot 生效, 否则客户端的值原样出站。
            let effort_log = passthrough_effort_log(
                client_effort_of(&request_body),
                forced_effort.as_deref(),
                effort_written,
            );
            (serde_json::to_vec(&upstream_body)?, effort_log)
        };

        // 调试模式: 把客户端原始请求体 + cc-router 改写后的出站请求体写盘.
        // channel 满时 try_send 失败也不影响主路径.
        if debug_mode {
            let _ = attempt_dump(state, attempt_id, client_bytes_cached.as_deref(), ctx, true);
            let _ = state.body_dump_tx.try_send(BodyDumpEntry::new(
                attempt_id,
                BodyDumpKind::UpstreamRequest,
                serialized_body.clone(),
            ));
        }

        // 出站头组装 (forward → required → auth → content-type, 后插覆盖):
        // 按订阅的 header_policy 转发客户端头, 硬禁止集与优先级见 proxy/forward.rs。
        let outbound = forward::build_anthropic_passthrough_headers(
            &client_headers,
            &header_policy,
            &forward_headers,
            &required_tagged,
            &auth_header_name,
            &auth_header_value,
        );
        let upstream_headers = outbound.to_reqwest();

        info!(
            %dispatch_id,
            %attempt_id,
            %sub_id,
            %display_name,
            %real_model,
            url = %url,
            "forwarding to upstream"
        );

        emit_attempt_started(state, sub_id, vm_name.clone(), upstream_model, ctx);

        let mut upstream_capture = crate::proxy::header_log::UpstreamHeaderCapture {
            request: crate::proxy::header_log::capture_tagged(
                &outbound.sent,
                ctx.log_headers,
                &[api_key_raw.as_str()],
            ),
            response: None,
            net: None,
            // 透传路径自己落盘 (上方与 sse::stream_response), 不经这里
            dump: None,
        };
        let (upstream_result, net) = upstream::send_timed(
            &state.http_client,
            &url,
            serialized_body,
            upstream_headers,
            is_streaming,
        )
        .await;
        upstream_capture.net = Some(net);
        if let Ok(r) = &upstream_result {
            upstream_capture.response = crate::proxy::header_log::serialize(r.headers(), ctx.log_headers);
        }
        // 本 attempt 的 ctx 带上采集到的上游两组头, 之后所有日志行 (含流式 sse) 都从它取。
        let attempt_ctx = ctx.with_upstream_headers(upstream_capture, &source_hints, &client_headers, start);
        let ctx = &attempt_ctx;

        let total_ms = start.elapsed().as_millis() as u64;
        match upstream_result {
            Ok(upstream::UpstreamResponse::NonStreaming {
                status,
                headers: resp_headers,
                body: resp_body,
                body_text,
            }) => {
                emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, status.is_success());
                // 调试模式: dump 上游真实响应体. 优先 body_text(原始字节, 错误路径有),
                // 其次 resp_body 序列化(成功路径 JSON Value).
                if debug_mode {
                    let bytes = body_text
                        .as_ref()
                        .map(|s| s.as_bytes().to_vec())
                        .unwrap_or_else(|| serde_json::to_vec(&resp_body).unwrap_or_default());
                    let _ = state.body_dump_tx.try_send(BodyDumpEntry::new(
                        attempt_id,
                        BodyDumpKind::UpstreamResponse,
                        bytes,
                    ));
                }
                let should_retry = classify_response(status.as_u16(), None);
                // 状态机事件
                let event = match should_retry {
                    ShouldRetry::Yes(_) => state_machine::Event::HttpStatus(status.as_u16()),
                    ShouldRetry::No => {
                        if status.is_success() {
                            state_machine::Event::RequestSucceeded
                        } else {
                            state_machine::Event::HttpStatus(status.as_u16())
                        }
                    }
                };
                let _ = state_machine::apply(
                    &state.db,
                    &state.app_handle,
                    &state.event_log_tx,
                    rt.clone(),
                    event,
                )
                .await;

                let is_success = status.is_success();
                let response_model_name = resp_body
                    .get("model")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());

                let tool_calls = if is_success {
                    let mut tally = crate::proxy::tool_log::ToolUseTally::default();
                    tally.observe_message(&resp_body);
                    tally.fields(&ctx.tools)
                } else {
                    ToolLogFields::request_only(&ctx.tools)
                };

                let (req_status, error_message, upstream_body_log) = if is_success {
                    (RequestStatus::Success, None, None)
                } else {
                    (
                        RequestStatus::Error,
                        Some(format!("HTTP {}", status.as_u16())),
                        body_text.as_deref().map(|s| truncate_body(s, ERROR_BODY_LIMIT)),
                    )
                };

                // 改写响应 model 字段（§5.4）：真实名 → 虚拟名; fallback 且配置了兜底槽时
                // 回显客户端原始请求名 (保持「响应 model = 请求 model」不变量);
                // fallback 纯透传不改写。
                let final_body = if is_success && !is_fallback {
                    rewrite_response_model(resp_body, vm_name.as_str())
                } else if is_success && fallback_override.is_some() {
                    rewrite_response_model(resp_body, model)
                } else {
                    resp_body
                };

                let entry = RequestLogEntry {
                    id: attempt_id,
                    timestamp_ms: chrono::Utc::now().timestamp_millis(),
                    virtual_model_name: vm_name.clone(),
                    subscription_id: sub_id,
                    provider_id: provider_id.clone(),
                    endpoint_id: endpoint_id.clone(),
                    real_model_name: real_model.clone(),
                    response_model_name,
                    is_streaming: false,
                    status: req_status,
                    http_status: Some(status.as_u16()),
                    ttft_ms: None,
                    first_content_ms: None,
                    total_latency_ms: Some(total_ms),
                    upstream_input_tokens: extract_usage(&final_body, "input_tokens"),
                    upstream_output_tokens: extract_usage(&final_body, "output_tokens"),
                    upstream_cache_creation: extract_usage(&final_body, "cache_creation_input_tokens"),
                    upstream_cache_read: extract_usage(&final_body, "cache_read_input_tokens"),
                    retry_count,
                    error_message: error_message.clone(),
                    upstream_response_body: upstream_body_log,
                    monitor_session: ctx.monitor_session(),
                    trace_id: ctx.trace_id.clone(),
                    client_tool: ctx.info.tool,
                    client_user_agent: ctx.info.user_agent.clone(),
                    client_version: ctx.info.version.clone(),
                    client_ip: ctx.ip.clone(),
                    entry_kind: Some(ctx.entry_kind.as_str()),
                    downstream_http_version: ctx.http_version.clone(),
                    client_effort: effort_log.client.clone(),
                    effective_effort: effort_log.effective.clone(),
                    effort_source: effort_log.source,
                    upstream_effort: None,
                    tool_calls,
                    headers: ctx.header_log(),
                    net: ctx.net_log(),
                        plugins_applied: ctx.plugins_applied.clone(),
                };
                let _ = state.request_log_tx.try_send(entry);

                if let ShouldRetry::Yes(_) = should_retry {
                    if response_headers::UpstreamError::is_replayable(status) {
                        last_upstream_error = Some(response_headers::UpstreamError {
                            status,
                            headers: resp_headers.clone(),
                            body: Bytes::from(body_text.clone().unwrap_or_default()),
                        });
                    }
                    retry_count += 1;
                    continue;
                }

                if !is_success {
                    // 错误体原样字节回传, 不走 JSON 重序列化 (非 JSON 错误体会被
                    // upstream::send 包成 {"raw": ..}, 原文会丢)。
                    return Ok(response_headers::UpstreamError {
                        status,
                        headers: resp_headers,
                        body: Bytes::from(body_text.unwrap_or_default()),
                    }
                    .into_response());
                }
                return Ok(build_non_streaming_response(status, resp_headers, final_body));
            }
            Ok(upstream::UpstreamResponse::Streaming {
                status,
                headers: resp_headers,
                stream,
            }) => {
                // 流式：若非 2xx 按非流式错误处理
                if !status.is_success() {
                    emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                    let event = state_machine::Event::HttpStatus(status.as_u16());
                    let _ = state_machine::apply(
                        &state.db,
                        &state.app_handle,
                        &state.event_log_tx,
                        rt.clone(),
                        event,
                    )
                    .await;
                    if matches!(
                        classify_response(status.as_u16(), None),
                        ShouldRetry::Yes(_)
                    ) {
                        retry_count += 1;
                        continue;
                    } else {
                        // upstream::send 只把 2xx 包成 Streaming, 这里理论上走不到;
                        // 兜底仍按透传语义回上游状态码与响应头。
                        return Ok(response_headers::UpstreamError {
                            status,
                            headers: resp_headers,
                            body: Bytes::new(),
                        }
                        .into_response());
                    }
                }

                // 智谱等上游用 200 + `event: error` 表达限流; 不 peek 会被透传成假成功.
                let peek = sse::peek_first_event(stream).await;
                let total_ms = start.elapsed().as_millis() as u64;
                match peek {
                    sse::PeekResult::UpstreamError {
                        code,
                        message,
                        raw_bytes,
                    } => {
                        // 仅对智谱按已知 1308 / 5h 文案判长冷却; 其他 provider 一律视为短期速率限制.
                        let is_quota_exhausted = provider_id == "zhipu"
                            && sse::classify_zhipu_sse_error(code.as_deref(), message.as_deref());
                        emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                        let _ = state_machine::apply(
                            &state.db,
                            &state.app_handle,
                            &state.event_log_tx,
                            rt.clone(),
                            state_machine::Event::UpstreamSseError { is_quota_exhausted },
                        )
                        .await;

                        let err_summary = format!(
                            "{}: {}",
                            code.as_deref().unwrap_or("?"),
                            message.as_deref().unwrap_or("(no message)")
                        );

                        if debug_mode {
                            let _ = state.body_dump_tx.try_send(BodyDumpEntry::new(
                                attempt_id,
                                BodyDumpKind::UpstreamResponse,
                                raw_bytes.to_vec(),
                            ));
                        }

                        let entry = RequestLogEntry {
                            id: attempt_id,
                            timestamp_ms: chrono::Utc::now().timestamp_millis(),
                            virtual_model_name: vm_name.clone(),
                            subscription_id: sub_id,
                            provider_id: provider_id.clone(),
                            endpoint_id: endpoint_id.clone(),
                            real_model_name: real_model.clone(),
                            response_model_name: None,
                            is_streaming: true,
                            status: RequestStatus::Error,
                            // HTTP 仍然是 200, 但语义层是错误; error_message 区分
                            http_status: Some(200),
                            ttft_ms: None,
                            first_content_ms: None,
                            total_latency_ms: Some(total_ms),
                            upstream_input_tokens: None,
                            upstream_output_tokens: None,
                            upstream_cache_creation: None,
                            upstream_cache_read: None,
                            retry_count,
                            error_message: Some(format!("SSE error {}", err_summary)),
                            upstream_response_body: Some(truncate_body(
                                &String::from_utf8_lossy(&raw_bytes),
                                ERROR_BODY_LIMIT,
                            )),
                            monitor_session: ctx.monitor_session(),
                            trace_id: ctx.trace_id.clone(),
                            client_tool: ctx.info.tool,
                            client_user_agent: ctx.info.user_agent.clone(),
                            client_version: ctx.info.version.clone(),
                            client_ip: ctx.ip.clone(),
                            entry_kind: Some(ctx.entry_kind.as_str()),
                            downstream_http_version: ctx.http_version.clone(),
                            client_effort: effort_log.client.clone(),
                            effective_effort: effort_log.effective.clone(),
                            effort_source: effort_log.source,
                            upstream_effort: None,
                            tool_calls: ToolLogFields::request_only(&ctx.tools),
                            headers: ctx.header_log(),
                            net: ctx.net_log(),
                        plugins_applied: ctx.plugins_applied.clone(),
                        };
                        let _ = state.request_log_tx.try_send(entry);

                        retry_count += 1;
                        continue;
                    }
                    sse::PeekResult::Network(e) => {
                        emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                        warn!(?e, "upstream stream error during lookahead");
                        let _ = state_machine::apply(
                            &state.db,
                            &state.app_handle,
                            &state.event_log_tx,
                            rt.clone(),
                            state_machine::Event::NetworkError,
                        )
                        .await;
                        let err_msg = format!("流首 lookahead 网络错误: {}", upstream::describe_error(&e));
                        let entry = RequestLogEntry {
                            id: attempt_id,
                            timestamp_ms: chrono::Utc::now().timestamp_millis(),
                            virtual_model_name: vm_name.clone(),
                            subscription_id: sub_id,
                            provider_id: provider_id.clone(),
                            endpoint_id: endpoint_id.clone(),
                            real_model_name: real_model.clone(),
                            response_model_name: None,
                            is_streaming: true,
                            status: RequestStatus::Error,
                            http_status: Some(200),
                            ttft_ms: None,
                            first_content_ms: None,
                            total_latency_ms: Some(total_ms),
                            upstream_input_tokens: None,
                            upstream_output_tokens: None,
                            upstream_cache_creation: None,
                            upstream_cache_read: None,
                            retry_count,
                            error_message: Some(err_msg.clone()),
                            upstream_response_body: None,
                            monitor_session: ctx.monitor_session(),
                            trace_id: ctx.trace_id.clone(),
                            client_tool: ctx.info.tool,
                            client_user_agent: ctx.info.user_agent.clone(),
                            client_version: ctx.info.version.clone(),
                            client_ip: ctx.ip.clone(),
                            entry_kind: Some(ctx.entry_kind.as_str()),
                            downstream_http_version: ctx.http_version.clone(),
                            client_effort: effort_log.client.clone(),
                            effective_effort: effort_log.effective.clone(),
                            effort_source: effort_log.source,
                            upstream_effort: None,
                            tool_calls: ToolLogFields::request_only(&ctx.tools),
                            headers: ctx.header_log(),
                            net: ctx.net_log(),
                        plugins_applied: ctx.plugins_applied.clone(),
                        };
                        let _ = state.request_log_tx.try_send(entry);
                        retry_count += 1;
                        continue;
                    }
                    sse::PeekResult::Malformed(bytes) => {
                        // 罕见: 上游返了 SSE Content-Type 但流首格式不对 / 提前结束.
                        // 保守: 标 NetworkError + retry 切下家, body_dump 留证.
                        emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                        warn!(
                            "stream first event malformed (len={}), retrying",
                            bytes.len()
                        );
                        let _ = state_machine::apply(
                            &state.db,
                            &state.app_handle,
                            &state.event_log_tx,
                            rt.clone(),
                            state_machine::Event::NetworkError,
                        )
                        .await;
                        if debug_mode && !bytes.is_empty() {
                            let _ = state.body_dump_tx.try_send(BodyDumpEntry::new(
                                attempt_id,
                                BodyDumpKind::UpstreamResponse,
                                bytes.to_vec(),
                            ));
                        }
                        retry_count += 1;
                        continue;
                    }
                    sse::PeekResult::Ok {
                        stream,
                        first_byte_at,
                    } => {
                        emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, true);
                        let _ = state_machine::apply(
                            &state.db,
                            &state.app_handle,
                            &state.event_log_tx,
                            rt.clone(),
                            state_machine::Event::RequestSucceeded,
                        )
                        .await;

                        let log_tx = state.request_log_tx.clone();
                        let event_tx = state.event_log_tx.clone();
                        let dump_tx = if debug_mode {
                            Some(state.body_dump_tx.clone())
                        } else {
                            None
                        };
                        // message.model 改写目标: 非 fallback → 虚拟名; fallback 且配置了
                        // 兜底槽 → 客户端原始 model; fallback 纯透传 → None 不改写。
                        let virtual_name_override = if !is_fallback {
                            Some(vm_name.as_str().to_string())
                        } else if fallback_override.is_some() {
                            Some(model.to_string())
                        } else {
                            None
                        };
                        let response = sse::stream_response(
                            resp_headers,
                            stream,
                            vm_name.clone(),
                            attempt_id,
                            sub_id,
                            provider_id,
                            endpoint_id,
                            real_model,
                            display_name,
                            retry_count,
                            start,
                            log_tx,
                            event_tx,
                            state.db.clone(),
                            state.app_handle.clone(),
                            rt.clone(),
                            dump_tx,
                            Some(first_byte_at),
                            ctx.clone(),
                            effort_log.clone(),
                            virtual_name_override,
                        );
                        return Ok(response);
                    }
                }
            }
            Err(upstream::UpstreamError::Reqwest(e)) => {
                emit_attempt_finished(state, sub_id, vm_name.clone(), upstream_model, false);
                warn!(?e, "upstream network error");
                let _ = state_machine::apply(
                    &state.db,
                    &state.app_handle,
                    &state.event_log_tx,
                    rt.clone(),
                    state_machine::Event::NetworkError,
                )
                .await;

                let err_msg = format!("网络错误: {}", upstream::describe_error(&e));
                let entry = RequestLogEntry {
                    id: attempt_id,
                    timestamp_ms: chrono::Utc::now().timestamp_millis(),
                    virtual_model_name: vm_name.clone(),
                    subscription_id: sub_id,
                    provider_id: provider_id.clone(),
                    endpoint_id: endpoint_id.clone(),
                    real_model_name: real_model.clone(),
                    response_model_name: None,
                    is_streaming,
                    status: RequestStatus::Error,
                    http_status: None,
                    ttft_ms: None,
                    first_content_ms: None,
                    total_latency_ms: Some(total_ms),
                    upstream_input_tokens: None,
                    upstream_output_tokens: None,
                    upstream_cache_creation: None,
                    upstream_cache_read: None,
                    retry_count,
                    error_message: Some(err_msg.clone()),
                    upstream_response_body: None,
                    monitor_session: ctx.monitor_session(),
                    trace_id: ctx.trace_id.clone(),
                    client_tool: ctx.info.tool,
                    client_user_agent: ctx.info.user_agent.clone(),
                    client_version: ctx.info.version.clone(),
                    client_ip: ctx.ip.clone(),
                    entry_kind: Some(ctx.entry_kind.as_str()),
                    downstream_http_version: ctx.http_version.clone(),
                    client_effort: effort_log.client.clone(),
                    effective_effort: effort_log.effective.clone(),
                    effort_source: effort_log.source,
                    upstream_effort: None,
                    tool_calls: ToolLogFields::request_only(&ctx.tools),
                    headers: ctx.header_log(),
                    net: ctx.net_log(),
                        plugins_applied: ctx.plugins_applied.clone(),
                };
                let _ = state.request_log_tx.try_send(entry);

                retry_count += 1;
                continue;
            }
        }
    }

    // 所有候选都失败: 最后一次尝试是透传路径上游 4xx → 原样回给客户端。
    if let Some(e) = last_upstream_error {
        return Ok(e.into_response());
    }
    let subs_map = state.subscriptions.read().await;
    let mut summary = Vec::new();
    let mut cooldowns_ms: Vec<i64> = Vec::new();
    let now = Utc::now();
    for sub_id in &vm_config.unique_subscription_ids() {
        if let Some(rt) = subs_map.get(sub_id) {
            let g = rt.read().await;
            if let Some(until) = g.cooldown_until {
                cooldowns_ms.push((until - now).num_milliseconds());
            }
            // fallback 下因未配置兜底槽被跳过的翻译类订阅: 状态显示 Available 却没被使用,
            // 不注明的话用户无从排查「明明可用为什么 503」。
            if skipped_wrong_protocol.contains(&g.row.display_name) {
                summary.push(format!("- {}: System One 订阅, 只能用于 model-jev", g.row.display_name));
            } else if skipped_no_fallback_slot.contains(&g.row.display_name) {
                summary.push(format!(
                    "- {}: 未配置兜底模型, fallback 下已跳过",
                    g.row.display_name
                ));
            } else if skipped_no_slot_model.contains(&g.row.display_name) {
                summary.push(format!("- {}: {}", g.row.display_name, NO_SLOT_MODEL_NOW));
            } else {
                // 被调度过滤掉、没被尝试的订阅 (限额 / 此时段无模型) 也要说清原因, 不能只显示状态名。
                let reason = unavailable_reason(&g, vm_name.clone(), now, clock);
                summary.push(format!("- {}: {}", g.row.display_name, reason));
            }
        }
    }
    drop(subs_map);

    events::record_system_error(
        &state.event_log_tx,
        format!("虚拟模型 {} 全部候选不可用", vm_name.as_str()),
        Some(serde_json::json!({
            "virtual_model": vm_name.as_str(),
            "dispatch_id": dispatch_id.to_string(),
            "candidates": summary,
        })),
    );

    state.notify.emit(crate::notify::NotifyEvent::RequestsAllFailed {
        virtual_model: vm_name.as_str().to_string(),
        count: 1,
    });

    let mut resp = overloaded::response_with_summary(vm_name.clone(), &summary);
    response_headers::set_retry_after(resp.headers_mut(), response_headers::retry_after_secs(cooldowns_ms));
    Ok(resp)
}

fn rewrite_response_model(mut body: Value, virtual_name: &str) -> Value {
    if body.get("model").is_some() {
        body["model"] = Value::String(virtual_name.to_string());
    }
    body
}

fn extract_usage(body: &Value, key: &str) -> Option<u32> {
    body.get("usage")
        .and_then(|u| u.get(key))
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
}

fn build_non_streaming_response(
    status: StatusCode,
    upstream_headers: reqwest::header::HeaderMap,
    body: Value,
) -> Response {
    let body_bytes = match serde_json::to_vec(&body) {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(error_body("internal_server_error", &e.to_string())),
            )
                .into_response();
        }
    };
    let mut response = Response::new(axum::body::Body::from(body_bytes));
    *response.status_mut() = status;
    let hdrs = response.headers_mut();
    response_headers::copy_passthrough_response_headers(&upstream_headers, hdrs);
    // body 已重新序列化成 JSON, content-type 固定为 JSON (上游可能没带或带了别的)。
    hdrs.insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}




/// 调试落盘 (debug_mode 开时 `client_bytes` 才是 Some): 本 attempt 的翻译前入站体 (若有) 与
/// 客户端 Anthropic 形态请求体 (`include_client`) 用 attempt_id 落盘, 并返回给翻译类 dispatch
/// 经 `UpstreamHeaderCapture::dump` 落出站 / 响应体用的目标。
fn attempt_dump(
    state: &AppState,
    attempt_id: Uuid,
    client_bytes: Option<&[u8]>,
    ctx: &ClientContext,
    include_client: bool,
) -> Option<crate::observability::body_dump::DumpTarget> {
    let client_bytes = client_bytes?;
    let target = crate::observability::body_dump::DumpTarget::new(state.body_dump_tx.clone(), attempt_id);
    if let Some((kind, raw)) = ctx.inbound_body_dump.as_ref() {
        target.send(*kind, raw.to_vec());
    }
    if include_client {
        target.send(BodyDumpKind::Client, client_bytes.to_vec());
    }
    Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscription::model::SlotEfforts;
    use crate::subscription::schedule::ScheduleRule;

    fn efforts_all_max() -> SlotEfforts {
        SlotEfforts {
            fable: Some("max".into()),
            opus: Some("max".into()),
            sonnet: Some("max".into()),
            haiku: Some("max".into()),
        }
    }

    fn row_with_efforts(se: SlotEfforts) -> SubscriptionRow {
        let mut row = SubscriptionRow::test_fixture("p", "e");
        row.slot_efforts = se;
        row
    }

    #[test]
    fn slot_forced_effort_reads_matching_slot() {
        let row = row_with_efforts(SlotEfforts {
            opus: Some("max".into()),
            ..Default::default()
        });
        assert_eq!(
            slot_forced_effort(&row, VirtualModelName::Opus, noon()),
            Some("max".to_string())
        );
        // 只设了 opus, sonnet 槽仍是 auto
        assert_eq!(slot_forced_effort(&row, VirtualModelName::Sonnet, noon()), None);
    }

    #[test]
    fn slot_forced_effort_is_none_for_fallback_and_jev() {
        let row = row_with_efforts(efforts_all_max());
        assert_eq!(slot_forced_effort(&row, VirtualModelName::Fallback, noon()), None);
        assert_eq!(slot_forced_effort(&row, VirtualModelName::Jev, noon()), None);
    }

    #[test]
    fn slot_forced_effort_covers_all_four_slots() {
        let row = row_with_efforts(efforts_all_max());
        for vm in [
            VirtualModelName::Fable,
            VirtualModelName::Opus,
            VirtualModelName::Sonnet,
            VirtualModelName::Haiku,
        ] {
            assert_eq!(slot_forced_effort(&row, vm, noon()), Some("max".to_string()));
        }
    }

    #[test]
    fn chat_entries_reject_model_jev() {
        let resp = jev_only_via_systemone(VirtualModelName::Jev).expect("model-jev 必须被拒");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(jev_only_via_systemone(VirtualModelName::Sonnet).is_none());
        assert!(jev_only_via_systemone(VirtualModelName::Fallback).is_none());
    }

    // ---------- slot time schedule ----------

    /// 命中的时段规则自带思考强度时优先; 规则不带 (跟随槽位) 或默认模型生效时用槽位级的值。
    #[test]
    fn slot_forced_effort_prefers_winning_rule_effort() {
        let mut row = night_only_opus_row();
        row.slot_efforts.opus = Some("low".into());
        row.slot_schedules.opus[0].effort = Some("max".into());
        assert_eq!(slot_forced_effort(&row, VirtualModelName::Opus, evening()), Some("max".to_string()));

        row.slot_schedules.opus[0].effort = None;
        assert_eq!(slot_forced_effort(&row, VirtualModelName::Opus, evening()), Some("low".to_string()));

        // 白天规则不命中: 默认模型生效 (若有), 用槽位级
        row.model_slots.opus = "day".into();
        row.slot_schedules.opus[0].effort = Some("max".into());
        assert_eq!(slot_forced_effort(&row, VirtualModelName::Opus, noon()), Some("low".to_string()));
    }

    fn noon() -> WallClock {
        WallClock { weekday: 3, minute: 12 * 60 }
    }

    fn evening() -> WallClock {
        WallClock { weekday: 3, minute: 20 * 60 }
    }

    /// Opus default blank + an every-day 18:00-08:00 rule resolving to "night".
    fn night_only_opus_row() -> SubscriptionRow {
        let mut row = SubscriptionRow::test_fixture("p", "e");
        row.model_slots.opus = String::new();
        row.slot_schedules.opus = vec![ScheduleRule {
            days: vec![1, 2, 3, 4, 5, 6, 7],
            start: "18:00".into(),
            end: "08:00".into(),
            model: "night".into(),
            effort: None,
        }];
        row
    }

    #[test]
    fn unavailable_reason_names_missing_slot_model() {
        let rt = SubscriptionRuntime::from_row(night_only_opus_row());
        assert_eq!(
            unavailable_reason(&rt, VirtualModelName::Opus, Utc::now(), noon()),
            "此时段未配置模型"
        );
        // other slots of the same subscription are fine -> plain state text
        assert_eq!(
            unavailable_reason(&rt, VirtualModelName::Sonnet, Utc::now(), noon()),
            format!("{:?}", rt.state)
        );
        // fallback never reports the four-slot reason
        assert_eq!(
            unavailable_reason(&rt, VirtualModelName::Fallback, Utc::now(), noon()),
            format!("{:?}", rt.state)
        );
    }

    #[test]
    fn unavailable_reason_prefers_quota_over_missing_slot_model() {
        use crate::subscription::quota::TokenQuotas;
        let mut row = night_only_opus_row();
        row.token_quotas = TokenQuotas { total: Some(100), ..Default::default() };
        let mut rt = SubscriptionRuntime::from_row(row);
        let now = Utc::now();
        rt.quota_usage.add(now, 100, 0, 0, 0);
        assert_eq!(
            unavailable_reason(&rt, VirtualModelName::Opus, now, noon()),
            "已达 累计 token 限额"
        );
    }

    #[test]
    fn unavailable_reason_disabled_subscription_reports_state_not_slot() {
        let mut row = night_only_opus_row();
        row.enabled = false;
        let mut rt = SubscriptionRuntime::from_row(row);
        rt.state = crate::subscription::model::SubscriptionState::Disabled;
        assert_eq!(
            unavailable_reason(&rt, VirtualModelName::Opus, Utc::now(), noon()),
            "Disabled"
        );
    }

    #[test]
    fn candidate_model_follows_schedule_for_four_slots() {
        let row = night_only_opus_row();
        assert_eq!(
            candidate_model_or_skip(&row, VirtualModelName::Opus, evening()),
            Ok(Some("night".to_string()))
        );
        assert_eq!(
            candidate_model_or_skip(&row, VirtualModelName::Opus, noon()),
            Err("此时段未配置模型")
        );
        // slot without rules keeps its default
        assert_eq!(
            candidate_model_or_skip(&row, VirtualModelName::Haiku, noon()),
            Ok(Some("c".to_string()))
        );
    }

    #[test]
    fn candidate_model_leaves_fallback_and_jev_to_existing_logic() {
        let mut row = night_only_opus_row();
        row.model_slots.sonnet = String::new();
        assert_eq!(candidate_model_or_skip(&row, VirtualModelName::Fallback, noon()), Ok(None));
        assert_eq!(candidate_model_or_skip(&row, VirtualModelName::Jev, noon()), Ok(None));
    }
}
