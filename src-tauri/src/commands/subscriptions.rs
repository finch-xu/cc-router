use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tauri::State;
use tokio::sync::RwLock;
use tracing::warn;
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::subscription::header_policy::HeaderPolicy;
use crate::provider::model::{
    AuthHeaderFormat, AuthType, EndpointProtocol, ModelDiscovery, SystemoneWire,
};
use crate::state::AppState;
use crate::subscription::{
    balance_discovery,
    model::{
        BalanceSnapshot, ModelCache, ModelInfo, ModelSlots, OAuthMetadata, SlotEfforts,
        SubscriptionDto, SubscriptionRow, SubscriptionRuntime, CUSTOM_GEMINI_INTERACTIONS_SOURCE_MARKER,
        CUSTOM_GEMINI_SOURCE_MARKER, CUSTOM_OPENAI_CHAT_SOURCE_MARKER, CUSTOM_OPENAI_SOURCE_MARKER,
        CUSTOM_SOURCE_MARKER, CUSTOM_SYSTEMONE_SOURCE_MARKER,
    },
    model_discovery, ping,
    quota::TokenQuotas,
    schedule::{validate_slot_schedules, SlotSchedules, WallClock},
    state_machine, store,
};

/// 自定义订阅的协议家族, 决定 cc-router 用哪条 dispatch 路径.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CustomProtocol {
    #[default]
    Anthropic,
    Gemini,
    /// OpenAI Responses (官方 / 兼容中转), 走 Anthropic ↔ Responses 翻译 + API key 鉴权.
    /// dispatch 走 [`crate::proxy::openai_responses_dispatch`].
    OpenaiResponses,
    /// OpenAI Chat Completions (官方 / DeepSeek / Together / Groq / Ollama / 各类 one-api 中转),
    /// 走 Anthropic ↔ Chat Completions 翻译 + API key 鉴权.
    /// dispatch 走 [`crate::proxy::openai_chat_completions_dispatch`].
    OpenaiChatCompletions,
    /// Google Gemini Interactions API (`/v1beta/interactions`, 新统一接口), 走 Anthropic ↔ Interactions
    /// step_list 翻译 + `auth_type=GeminiInteractionsApiKey` + `custom-gemini-interactions` provider_id.
    /// dispatch 走 [`crate::proxy::gemini_interactions_dispatch`].
    GeminiInteractions,
    /// System One 决策模型 (Jev / Clef), 原样透传, 只进 model-jev。
    /// dispatch 走 [`crate::proxy::systemone`], 不进 pipeline。
    Systemone,
}

impl CustomProtocol {
    fn auth_type(self) -> AuthType {
        match self {
            Self::Anthropic => AuthType::ApiKey,
            Self::Gemini => AuthType::GeminiApiKey,
            Self::OpenaiResponses => AuthType::OpenaiResponsesApiKey,
            Self::OpenaiChatCompletions => AuthType::OpenaiChatCompletionsApiKey,
            Self::GeminiInteractions => AuthType::GeminiInteractionsApiKey,
            Self::Systemone => AuthType::ApiKey,
        }
    }

    fn default_models_path(self) -> &'static str {
        model_discovery::default_models_path(self.auth_type())
    }
}

/// What a custom protocol writes into the subscription snapshot besides the user's own fields.
struct CustomProfile {
    marker: &'static str,
    auth_type: AuthType,
    icon: &'static str,
    discovery: ModelDiscovery,
    endpoint_protocol: EndpointProtocol,
}

fn custom_profile(protocol: CustomProtocol) -> CustomProfile {
    let discovery = |path: &str| ModelDiscovery { enabled: true, path: path.into(), ..ModelDiscovery::default() };
    let chat = |marker, auth_type, icon, discovery| CustomProfile {
        marker,
        auth_type,
        icon,
        discovery,
        endpoint_protocol: EndpointProtocol::Messages,
    };
    match protocol {
        // Gemini 端点通常都有 /v1beta/models, 默认启用自动发现; 失败时前端 manual fallback.
        CustomProtocol::Gemini => {
            chat(CUSTOM_GEMINI_SOURCE_MARKER, AuthType::GeminiApiKey, "google", discovery("/v1beta/models"))
        }
        // OpenAI 兼容 endpoint 普遍提供 /v1/models, 默认启用自动发现
        CustomProtocol::OpenaiResponses => {
            chat(CUSTOM_OPENAI_SOURCE_MARKER, AuthType::OpenaiResponsesApiKey, "openai", discovery("/v1/models"))
        }
        // OpenAI Chat Completions 兼容生态 (DeepSeek/Together/Groq 等) 普遍提供 /v1/models, 默认启用
        CustomProtocol::OpenaiChatCompletions => chat(
            CUSTOM_OPENAI_CHAT_SOURCE_MARKER,
            AuthType::OpenaiChatCompletionsApiKey,
            "openai",
            discovery("/v1/models"),
        ),
        // Gemini 端点 (含 Interactions) 都在 generativelanguage.googleapis.com, 复用 /v1beta/models 自动发现.
        CustomProtocol::GeminiInteractions => chat(
            CUSTOM_GEMINI_INTERACTIONS_SOURCE_MARKER,
            AuthType::GeminiInteractionsApiKey,
            "google",
            discovery("/v1beta/models"),
        ),
        // Anthropic 兼容中转的 base_url 形态最杂 (常带 /anthropic 之类 messages 专属前缀),
        // 刷新时走 model_discovery 的候选探测, 这里只登记协议默认路径。
        CustomProtocol::Anthropic => {
            chat(CUSTOM_SOURCE_MARKER, AuthType::ApiKey, "custom", discovery(protocol.default_models_path()))
        }
        // No usable model list on any known System One upstream; the Jev slot is required instead.
        CustomProtocol::Systemone => CustomProfile {
            marker: CUSTOM_SYSTEMONE_SOURCE_MARKER,
            auth_type: AuthType::ApiKey,
            icon: "custom",
            discovery: ModelDiscovery { enabled: false, ..ModelDiscovery::default() },
            endpoint_protocol: EndpointProtocol::Systemone,
        },
    }
}

/// 自定义 System One 订阅没有示例模型可回退, Jev 槽空时 model-jev 会把虚拟名原样发给上游。
pub(crate) fn require_jev_model(slots: &ModelSlots) -> AppResult<()> {
    if slots.jev_model().is_none() {
        return Err(AppError::BadRequest("自定义 System One 订阅必须填写 Jev 模型".into()));
    }
    Ok(())
}

/// systemone: only the trimmed Jev slot is kept (chat slots mean nothing there).
/// Chat protocols: the Jev slot is dropped (a leftover from switching protocols in the form).
pub(crate) fn normalize_custom_slots(protocol: CustomProtocol, slots: ModelSlots) -> AppResult<ModelSlots> {
    if protocol == CustomProtocol::Systemone {
        require_jev_model(&slots)?;
        return Ok(ModelSlots {
            fable: String::new(),
            opus: String::new(),
            sonnet: String::new(),
            haiku: String::new(),
            fallback: String::new(),
            jev: slots.jev.trim().to_string(),
        });
    }
    Ok(ModelSlots { jev: String::new(), ..slots })
}

/// 内置 systemone 订阅的 Jev 槽可空 (= 用端点示例模型); 只有自定义的必须有值。
fn jev_required_on_update(is_user_defined: bool, protocol: EndpointProtocol) -> bool {
    is_user_defined && protocol == EndpointProtocol::Systemone
}

/// 创建订阅时的 source 区分: 内置 yaml 模板 vs 用户自定义。
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CreateSource {
    /// 标准路径: 后端从 yaml 模板 snapshot 连接信息进订阅 row。
    FromTemplate {
        provider_id: String,
        endpoint_id: String,
        /// Values for the provider's `url_params` (spec §3.2). Missing = empty.
        #[serde(default)]
        url_params: BTreeMap<String, String>,
    },
    /// 自定义路径: 用户在表单里填完整连接信息。
    /// `protocol` 缺省 → Anthropic 透传; `Gemini` → `auth_type=GeminiApiKey` + `custom-gemini` provider_id.
    Custom {
        provider_display_name: String,
        base_url: String,
        messages_path: String,
        auth_header_name: String,
        auth_header_format: AuthHeaderFormat,
        #[serde(default)]
        protocol: CustomProtocol,
        /// 表单里「获取模型列表」实际打通的完整地址 (`probe_custom_models` 的返回值)。
        /// 有值则写进 snapshot 的 `model_discovery.url`, 之后刷新不必再猜; 用户没点过就是 None。
        #[serde(default)]
        models_url: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
pub struct CreateSubscriptionInput {
    pub display_name: String,
    pub api_key: String,
    pub model_slots: ModelSlots,
    pub source: CreateSource,
    // 刻意不含 slot_efforts: 新建订阅一律全 auto (DB 列 DEFAULT '{}'), 用户创建后进编辑页再设。
    // 新建向导是两步非事务流程, 不往里再加表单字段。
}

/// 订阅槽位级 effort 允许的档位. 刻意不含 `minimal`:
/// minimal 是 OpenAI 系专有档 (Anthropic 官方 effort 只有 low/medium/high/xhigh/max),
/// 而槽位 effort 是跨全部 dispatch 路径的统一设置 —— 暴露一个在 Anthropic 透传 /
/// Gemini interactions 上必须偷偷降级的档位等于假装支持。需要 minimal 的 OpenAI 用户仍可走
/// provider yaml `default_reasoning_effort` 或客户端 body `extra_body.reasoning_effort`。
///
/// 与 `providers/_schema.json` 里 6 值 enum 的不对称是有意的: 那个 enum 约束 provider yaml
/// 默认值 (provider 作者清楚自家协议), 本白名单约束用户在 UI 选的跨协议统一值。
/// `pub(crate)` (而不是私有) 只是为了让 `tui_contract.rs` 的
/// `tui_effort_choices_equal_the_backend_allowlist` 能核对 TUI 侧的 `EFFORT_CHOICES` 常量仍然
/// 逐字相同——这是本 Task 唯一允许的后端改动, 不改变任何行为。
pub(crate) const ALLOWED_SLOT_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// 内置订阅换端点时协议不许变: 对话 ↔ System One 互换会绕过虚拟模型的绑定隔离。
pub(crate) fn protocol_switch_rejection(
    from: EndpointProtocol,
    to: EndpointProtocol,
) -> Option<&'static str> {
    (from != to).then_some("切换端点不能改变协议类型 (对话 ↔ System One), 请新建订阅")
}

/// 校验 patch 里的槽位 effort 都在白名单内 (空/缺失 = auto, 合法)。
/// 显式列四个槽位而不是遍历: 将来给 ModelSlots 加槽位时这里会因缺字段而被注意到。
pub(crate) fn validate_slot_efforts(e: &SlotEfforts) -> AppResult<()> {
    for (slot, v) in [
        ("fable", &e.fable),
        ("opus", &e.opus),
        ("sonnet", &e.sonnet),
        ("haiku", &e.haiku),
    ] {
        let Some(level) = v.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        if !ALLOWED_SLOT_EFFORTS.contains(&level) {
            return Err(AppError::BadRequest(format!(
                "槽位 {slot} 的思考档位 \"{level}\" 无效, 可选: auto / {}",
                ALLOWED_SLOT_EFFORTS.join(" / ")
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize, Default)]
pub struct SubscriptionPatch {
    pub display_name: Option<String>,
    pub model_slots: Option<ModelSlots>,
    /// 每槽位 reasoning effort 覆盖. 整块替换 (与 model_slots 一致, 无 per-slot patch)。
    /// 字段缺失 = auto, 即透传客户端请求携带的 effort。
    pub slot_efforts: Option<SlotEfforts>,
    /// 客户端请求头透传策略。仅 Anthropic 透传路径 (auth_type=api_key) 消费;
    /// 内置/自定义订阅均可改 (不属于 connection 信息)。
    pub header_policy: Option<HeaderPolicy>,
    /// 用户自定义出站头, 整块替换。内置/自定义订阅均可改, yaml 重拍不覆盖。
    pub extra_headers: Option<BTreeMap<String, String>>,
    /// 内置订阅: 切到同 provider 的另一个 endpoint, 后端 re-snapshot base_url/messages_path。
    /// 自定义订阅传该字段会被拒绝。
    pub endpoint_id: Option<String>,
    /// 内置订阅: 改 url_params (与 endpoint_id 一起或单独), 后端用 yaml 模板整体重新快照。
    /// 与 row 里现有值合并 (patch 覆盖)。自定义订阅传该字段会被拒绝。
    pub url_params: Option<BTreeMap<String, String>>,
    /// 自定义订阅: 改连接信息。内置订阅传该字段会被拒绝。
    pub connection: Option<ConnectionPatch>,
    /// 包月 / 按量 (只影响计价插件的费用口径)
    #[serde(default)]
    pub billing: Option<crate::subscription::model::Billing>,
}

#[derive(Debug, Deserialize)]
pub struct ConnectionPatch {
    pub base_url: Option<String>,
    pub messages_path: Option<String>,
    pub auth_header_name: Option<String>,
    pub auth_header_format: Option<AuthHeaderFormat>,
    pub provider_display_name: Option<String>,
    /// 额外出站 header。整块替换 (与 model_slots / slot_efforts 一致):
    /// Some(map) = 覆盖为 map (空 map = 清空), None = 不改。
    pub required_headers: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Serialize)]
pub struct TestConnectionResult {
    pub ok: bool,
    pub message: String,
    /// 上游 HTTP 状态码; 网络错误时为 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    /// 实际用于测试的 model 名(从 slots 或 example_models 兜底选出)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_used: Option<String>,
    /// 测试通过且触发了状态机复活 → true。
    pub state_reset: bool,
    /// `message` 是 cc-router 固定文案时的结构化形式 (桌面端按界面语言显示)。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<ping::ProbeNote>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RefreshModelListResult {
    Auto {
        models: Vec<ModelInfo>,
        fetched_at: i64,
    },
    ManualFallback {
        reason: String,
    },
}

async fn collect_references(state: &AppState) -> std::collections::HashMap<Uuid, Vec<String>> {
    let mut out: std::collections::HashMap<Uuid, Vec<String>> = std::collections::HashMap::new();
    let vms = state.virtual_models.read().await;
    for vm in vms.values() {
        // 自定义模型里同一订阅可绑多次, 引用方只列一次。
        for sub_id in &vm.unique_subscription_ids() {
            out.entry(*sub_id)
                .or_default()
                .push(vm.name.as_str().to_string());
        }
    }
    out
}

#[tauri::command]
pub async fn list_subscriptions(state: State<'_, AppState>) -> AppResult<Vec<SubscriptionDto>> {
    let refs = collect_references(&state).await;
    let subs = state.subscriptions.read().await;
    let mut out = Vec::with_capacity(subs.len());
    for (id, rt) in subs.iter() {
        let guard = rt.read().await;
        let referenced = refs.get(id).cloned().unwrap_or_default();
        out.push(SubscriptionDto::from_runtime(&guard, referenced, &state.providers()));
    }
    out.sort_by(|a, b| a.display_name.cmp(&b.display_name));
    Ok(out)
}

#[tauri::command]
pub async fn get_subscription(
    state: State<'_, AppState>,
    id: String,
) -> AppResult<SubscriptionDto> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    let referenced = referenced_by_names(&state, &id).await;
    let subs = state.subscriptions.read().await;
    let rt = subs
        .get(&id)
        .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?;
    let guard = rt.read().await;
    Ok(SubscriptionDto::from_runtime(&guard, referenced, &state.providers()))
}

#[tauri::command]
pub async fn create_subscription(
    state: State<'_, AppState>,
    input: CreateSubscriptionInput,
) -> AppResult<SubscriptionDto> {
    let id = Uuid::new_v4();
    let now = Utc::now();

    // 根据 source 拼出 row 的 snapshot 字段
    let row = match input.source {
        CreateSource::FromTemplate {
            provider_id,
            endpoint_id,
            url_params,
        } => {
            let registry = state.providers();
            let provider = registry
                .get(&provider_id)
                .ok_or_else(|| AppError::ProviderNotFound(provider_id.clone()))?;
            if !registry.is_selectable(&provider_id) {
                return Err(AppError::BadRequest("这个厂商插件已停用, 请先在插件页启用".into()));
            }
            let endpoint = provider
                .endpoint(&endpoint_id)
                .ok_or_else(|| AppError::EndpointNotFound(endpoint_id.clone()))?;
            let snap = crate::subscription::snapshot::snapshot_connection(provider, endpoint, &url_params)
                .map_err(AppError::BadRequest)?;
            SubscriptionRow {
                id,
                provider_id: provider_id.clone(),
                endpoint_id: endpoint_id.clone(),
                display_name: input.display_name,
                api_key: input.api_key,
                auth_type: provider.auth.auth_type,
                oauth_metadata: OAuthMetadata::default(),
                model_slots: input.model_slots,
                slot_efforts: SlotEfforts::default(),
                slot_schedules: Default::default(),
                billing: Default::default(),
                token_quotas: TokenQuotas::default(),
                enabled: true,
                is_auth_failed: false,
                last_error_message: None,
                created_at: now,
                updated_at: now,
                base_url: snap.base_url,
                messages_path: snap.messages_path,
                auth_header_name: provider.auth.header_name.clone(),
                auth_header_format: provider.auth.header_format.clone(),
                required_headers: snap.required_headers,
                forward_headers: provider.forward_headers.clone(),
                header_policy: HeaderPolicy::default_for_provider(&provider_id),
                extra_headers: BTreeMap::new(),
                endpoint_protocol: snap.endpoint_protocol,
                url_params: snap.url_params,
                systemone_wire: snap.systemone_wire,
                model_discovery: snap.model_discovery,
                balance_discovery: provider.balance_discovery.clone(),
                provider_display_name: provider.display_name.zh.clone(),
                provider_icon: provider.icon.clone().unwrap_or_default(),
                is_user_defined: false,
            }
        }
        CreateSource::Custom {
            provider_display_name,
            base_url,
            messages_path,
            auth_header_name,
            auth_header_format,
            protocol,
            models_url,
        } => {
            validate_base_url(&base_url)?;
            validate_messages_path(&messages_path)?;
            let models_url = models_url.filter(|u| !u.trim().is_empty());
            if let Some(u) = models_url.as_deref() {
                validate_base_url(u)?;
            }
            let is_gemini = protocol == CustomProtocol::Gemini;
            if is_gemini {
                validate_gemini_messages_path(&messages_path)?;
            }
            // Interactions API 的 model 在 body 里, messages_path 是固定 /v1beta/interactions,
            // 不需要 (也不应有) {model} 占位符 — 与旧 generateContent 的 Gemini 分支区别。
            let profile = custom_profile(protocol);
            let model_slots = normalize_custom_slots(protocol, input.model_slots)?;
            // 表单里探测成功过 → 直接记下打通的地址, 优先于 base_url + path 拼接。
            // System One 没有模型列表, 前端也不会传; 万一传了也不记。
            let discovery = match models_url {
                Some(url) if profile.discovery.enabled => ModelDiscovery { enabled: true, url: Some(url), ..profile.discovery },
                _ => profile.discovery,
            };
            SubscriptionRow {
                id,
                provider_id: profile.marker.to_string(),
                endpoint_id: profile.marker.to_string(),
                display_name: input.display_name,
                api_key: input.api_key,
                auth_type: profile.auth_type,
                oauth_metadata: OAuthMetadata::default(),
                model_slots,
                slot_efforts: SlotEfforts::default(),
                slot_schedules: Default::default(),
                billing: Default::default(),
                token_quotas: TokenQuotas::default(),
                enabled: true,
                is_auth_failed: false,
                last_error_message: None,
                created_at: now,
                updated_at: now,
                base_url,
                messages_path,
                auth_header_name,
                auth_header_format,
                required_headers: BTreeMap::new(),
                forward_headers: Vec::new(),
                header_policy: HeaderPolicy::none(),
                extra_headers: BTreeMap::new(),
                endpoint_protocol: profile.endpoint_protocol,
                url_params: BTreeMap::new(),
                systemone_wire: SystemoneWire::Standard,
                model_discovery: discovery,
                balance_discovery: None,
                provider_display_name,
                provider_icon: profile.icon.to_string(),
                is_user_defined: true,
            }
        }
    };

    insert_subscription(&state, row).await
}

#[tauri::command]
pub async fn clone_subscription(
    state: State<'_, AppState>,
    id: String,
    display_name: String,
) -> AppResult<SubscriptionDto> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("Invalid subscription ID".into()))?;
    let display_name = display_name.trim();
    if display_name.is_empty() || display_name.chars().count() > 80 {
        return Err(AppError::BadRequest("Enter a subscription name of 1–80 characters".into()));
    }
    let source = state.subscriptions.read().await.get(&id).cloned()
        .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?;
    let row = duplicate_subscription_row(&source.read().await.row, display_name, Utc::now())?;
    insert_subscription(&state, row).await
}

fn duplicate_subscription_row(
    source: &SubscriptionRow,
    display_name: &str,
    now: chrono::DateTime<Utc>,
) -> AppResult<SubscriptionRow> {
    let mut row = source.clone();
    if matches!(row.auth_type, AuthType::ChatgptOauth | AuthType::KiroOauth) {
        return Err(AppError::BadRequest("OAuth subscriptions require separate authorization".into()));
    }
    row.id = Uuid::new_v4();
    row.display_name = display_name.to_owned();
    row.created_at = now;
    row.updated_at = now;
    row.oauth_metadata = OAuthMetadata::default();
    row.is_auth_failed = false;
    row.last_error_message = None;
    Ok(row)
}

async fn insert_subscription(state: &AppState, row: SubscriptionRow) -> AppResult<SubscriptionDto> {
    let id = row.id;
    store::insert(&state.db, &row).await?;

    let rt = Arc::new(RwLock::new(SubscriptionRuntime::from_row(row)));
    {
        let mut subs = state.subscriptions.write().await;
        subs.insert(id, rt.clone());
    }

    let guard = rt.read().await;
    Ok(SubscriptionDto::from_runtime(&guard, vec![], &state.providers()))
}

#[tauri::command]
pub async fn update_subscription(
    state: State<'_, AppState>,
    id: String,
    patch: SubscriptionPatch,
) -> AppResult<SubscriptionDto> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    let rt = {
        let subs = state.subscriptions.read().await;
        subs.get(&id)
            .cloned()
            .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?
    };

    // 先做所有校验/反查 (不持锁), 失败时不会留下半应用的内存修改。
    if let Some(p) = patch.header_policy.as_ref() {
        p.validate().map_err(AppError::BadRequest)?;
    }
    if let Some(extra) = patch.extra_headers.as_ref() {
        // 鉴权头名: connection patch 改了就按新值比 (与 required_headers 校验口径一致)。
        let (auth_name, auth_type) = {
            let g = rt.read().await;
            (g.row.auth_header_name.clone(), g.row.auth_type)
        };
        let auth_name = patch
            .connection
            .as_ref()
            .and_then(|c| c.auth_header_name.clone())
            .unwrap_or(auth_name);
        validate_extra_headers(extra, &auth_name, auth_type)?;
    }
    if (patch.endpoint_id.is_some() || patch.url_params.is_some()) && patch.connection.is_some() {
        return Err(AppError::BadRequest(
            "endpoint_id / url_params 与 connection patch 不能同时存在".into(),
        ));
    }
    // model_discovery / required_headers 也跟着 yaml 重拍: 内置订阅的这些只来自 yaml
    // (不像自定义订阅会写回探测结果), 老快照可能带着写死的旧域名 url, 切到别的区域后会拿新区域的
    // Key 去查旧域名。
    let resnapshot = if patch.endpoint_id.is_some() || patch.url_params.is_some() {
        let (is_user_defined, provider_id, current_endpoint, current_protocol, mut params) = {
            let g = rt.read().await;
            (
                g.row.is_user_defined,
                g.row.provider_id.clone(),
                g.row.endpoint_id.clone(),
                g.row.endpoint_protocol,
                g.row.url_params.clone(),
            )
        };
        if is_user_defined {
            return Err(AppError::BadRequest(
                "自定义订阅不支持切 endpoint / url_params, 请用 connection patch 改连接信息".into(),
            ));
        }
        let registry = state.providers();
        let provider = registry
            .get(&provider_id)
            .ok_or_else(|| AppError::ProviderNotFound(provider_id.clone()))?;
        let endpoint_id = patch.endpoint_id.clone().unwrap_or(current_endpoint);
        let endpoint = provider
            .endpoint(&endpoint_id)
            .ok_or_else(|| AppError::EndpointNotFound(endpoint_id.clone()))?;
        if let Some(msg) = protocol_switch_rejection(current_protocol, endpoint.protocol) {
            return Err(AppError::BadRequest(msg.into()));
        }
        if let Some(over) = patch.url_params.as_ref() {
            params.extend(over.clone());
        }
        let snap = crate::subscription::snapshot::snapshot_connection(provider, endpoint, &params)
            .map_err(AppError::BadRequest)?;
        Some((endpoint_id, snap))
    } else {
        None
    };
    if let Some(conn) = patch.connection.as_ref() {
        let is_user_defined = rt.read().await.row.is_user_defined;
        if !is_user_defined {
            return Err(AppError::BadRequest(
                "内置订阅不能改连接信息, 请用 endpoint_id 切换 endpoint".into(),
            ));
        }
        if let Some(v) = conn.base_url.as_deref() {
            validate_base_url(v)?;
        }
        if let Some(v) = conn.messages_path.as_deref() {
            validate_messages_path(v)?;
        }
        if let Some(hs) = conn.required_headers.as_ref() {
            // 针对 patch 后生效的鉴权头名校验: conn 新值优先, 否则现有 row 值。
            let effective_auth_name = match conn.auth_header_name.clone() {
                Some(v) => v,
                None => rt.read().await.row.auth_header_name.clone(),
            };
            validate_required_headers(hs, &effective_auth_name)?;
        }
    }
    if let Some(slots) = patch.model_slots.as_ref() {
        let required = {
            let g = rt.read().await;
            jev_required_on_update(g.row.is_user_defined, g.row.endpoint_protocol)
        };
        if required {
            require_jev_model(slots)?;
        }
    }
    if let Some(efforts) = patch.slot_efforts.as_ref() {
        validate_slot_efforts(efforts)?;
    }

    {
        let mut guard = rt.write().await;
        // A probe using the previous connection/model/key snapshot cannot certify
        // settings applied while its network request is in flight.
        if patch.model_slots.is_some()
            || patch.slot_efforts.is_some()
            || patch.extra_headers.is_some()
            || resnapshot.is_some()
            || patch.connection.is_some()
        {
            guard.health_revision = guard.health_revision.wrapping_add(1);
        }
        if let Some(name) = patch.display_name {
            guard.row.display_name = name;
        }
        if let Some(slots) = patch.model_slots {
            guard.row.model_slots = slots;
        }
        if let Some(efforts) = patch.slot_efforts {
            guard.row.slot_efforts = efforts;
        }
        if let Some(v) = patch.header_policy {
            guard.row.header_policy = v;
        }
        if let Some(v) = patch.extra_headers {
            guard.row.extra_headers = v;
        }
        if let Some(v) = patch.billing {
            guard.row.billing = v;
        }
        if let Some((eid, snap)) = resnapshot {
            guard.row.endpoint_id = eid;
            guard.row.base_url = snap.base_url;
            guard.row.messages_path = snap.messages_path;
            guard.row.required_headers = snap.required_headers;
            guard.row.model_discovery = snap.model_discovery;
            guard.row.systemone_wire = snap.systemone_wire;
            guard.row.url_params = snap.url_params;
        }
        if let Some(conn) = patch.connection {
            if let Some(v) = conn.base_url {
                if v != guard.row.base_url {
                    // 记下的 models 地址是对旧 base_url 探测出来的, 换了 base 就作废,
                    // 下次刷新重新走候选探测。
                    guard.row.model_discovery.url = None;
                }
                guard.row.base_url = v;
            }
            if let Some(v) = conn.messages_path {
                guard.row.messages_path = v;
            }
            if let Some(v) = conn.auth_header_name {
                guard.row.auth_header_name = v;
            }
            if let Some(v) = conn.auth_header_format {
                guard.row.auth_header_format = v;
            }
            if let Some(v) = conn.provider_display_name {
                guard.row.provider_display_name = v;
            }
            if let Some(v) = conn.required_headers {
                guard.row.required_headers = v;
            }
        }

        guard.row.updated_at = Utc::now();
        store::update_row(&state.db, &guard.row).await?;
    }

    let refs = collect_references(&state).await;
    let guard = rt.read().await;
    let referenced = refs.get(&id).cloned().unwrap_or_default();
    Ok(SubscriptionDto::from_runtime(&guard, referenced, &state.providers()))
}

/// 预览「按新描述重建连接」: 用当前注册表里的厂商描述重算连接快照, 列出与现有快照的差异。
#[tauri::command]
pub async fn preview_subscription_rebuild(
    state: State<'_, AppState>,
    id: String,
) -> AppResult<crate::subscription::rebuild::RebuildPreview> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    let rt = state
        .subscriptions
        .read()
        .await
        .get(&id)
        .cloned()
        .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?;
    let guard = rt.read().await;
    Ok(crate::subscription::rebuild::preview(&guard.row, &state.providers()))
}

/// 按当前厂商描述重建订阅的连接快照 (内置 yaml / 厂商插件更新后)。没有变化时原样返回。
#[tauri::command]
pub async fn rebuild_subscription_connection(state: State<'_, AppState>, id: String) -> AppResult<SubscriptionDto> {
    use crate::subscription::rebuild::{self, BlockedReason};
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    let rt = state
        .subscriptions
        .read()
        .await
        .get(&id)
        .cloned()
        .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?;
    let registry = state.providers();
    {
        let mut guard = rt.write().await;
        let (plan, changes) = rebuild::plan(&guard.row, &registry).map_err(|reason| {
            AppError::BadRequest(
                match reason {
                    BlockedReason::UserDefined => "自定义订阅请直接编辑连接信息",
                    BlockedReason::Oauth => "OAuth 订阅的连接由登录流程管理",
                    BlockedReason::ProviderMissing => "找不到这个订阅的厂商 (插件可能已卸载)",
                    BlockedReason::EndpointMissing => "新的厂商描述里没有这个端点了, 请改选端点",
                    BlockedReason::ParamsInvalid => "订阅填写的参数不符合新的厂商描述, 请在编辑页重新填写",
                    BlockedReason::AuthChanged => "新的厂商描述换了鉴权方式, 请新建订阅",
                    BlockedReason::ProtocolChanged => "新的厂商描述换了端点协议, 请新建订阅",
                }
                .into(),
            )
        })?;
        if !changes.is_empty() {
            rebuild::apply(&mut guard.row, plan);
            guard.health_revision = guard.health_revision.wrapping_add(1);
            guard.row.updated_at = Utc::now();
            store::update_row(&state.db, &guard.row).await?;
        }
    }
    let refs = collect_references(&state).await;
    let guard = rt.read().await;
    let referenced = refs.get(&id).cloned().unwrap_or_default();
    Ok(SubscriptionDto::from_runtime(&guard, referenced, &registry))
}

#[tauri::command]
pub async fn update_subscription_key(
    state: State<'_, AppState>,
    id: String,
    new_key: String,
) -> AppResult<()> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;

    store::update_api_key(&state.db, &id, &new_key).await?;

    let rt = {
        let subs = state.subscriptions.read().await;
        subs.get(&id).cloned()
    };
    if let Some(rt) = rt {
        {
            let mut guard = rt.write().await;
            guard.row.api_key = new_key;
            guard.health_revision = guard.health_revision.wrapping_add(1);
            guard.row.is_auth_failed = false;
            guard.row.last_error_message = None;
            guard.last_error_message = None;
            guard.row.updated_at = Utc::now();
        }
        let _ = state_machine::apply(
            &state.db,
            &state.app_handle,
            &state.event_log_tx,
            rt,
            state_machine::Event::UserUpdateKey,
        )
        .await;
    }
    Ok(())
}

#[tauri::command]
pub async fn delete_subscription(state: State<'_, AppState>, id: String) -> AppResult<()> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    let _edit = state.route_edits.lock().await;
    store::delete(&state.db, &id).await?;
    {
        let mut subs = state.subscriptions.write().await;
        subs.remove(&id);
    }
    {
        let mut vms = state.virtual_models.write().await;
        for vm in vms.values_mut() {
            vm.remove_subscription(&id);
        }
    }
    state.chatgpt_oauth.forget(id).await;
    Ok(())
}

#[tauri::command]
pub async fn set_subscription_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> AppResult<()> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;

    let rt = {
        let subs = state.subscriptions.read().await;
        subs.get(&id)
            .cloned()
            .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?
    };

    store::update_enabled(&state.db, &id, enabled).await?;
    {
        let mut guard = rt.write().await;
        guard.row.enabled = enabled;
        guard.health_revision = guard.health_revision.wrapping_add(1);
        guard.row.updated_at = Utc::now();
    }

    let event = if enabled {
        state_machine::Event::UserEnable
    } else {
        state_machine::Event::UserDisable
    };
    let _ = state_machine::apply(&state.db, &state.app_handle, &state.event_log_tx, rt, event).await;
    Ok(())
}

/// 测试一条订阅的真实可达性: 用最小 prompt 直接打 messages 端点。
///
/// snapshot 模型: 全部连接信息从订阅 row 自身字段读, 不再回查 state.providers。
#[tauri::command]
pub async fn test_connection(
    state: State<'_, AppState>,
    id: String,
) -> AppResult<TestConnectionResult> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    let rt = {
        let subs = state.subscriptions.read().await;
        subs.get(&id)
            .cloned()
            .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?
    };
    let row = {
        let g = rt.read().await;
        g.row.clone()
    };

    // 选模型与带的思考强度用同一时刻, 不会一个按半点前、一个按半点后
    let clock = crate::subscription::schedule::WallClock::now();
    let (model, slot) = match ping::pick_bound_test_model_at(&state, &row, clock).await {
        Some(m) => m,
        None => {
            let note = ping::ProbeNote::NoTestModel;
            return Ok(TestConnectionResult {
                ok: false,
                message: note.message(None),
                http_status: None,
                model_used: None,
                state_reset: false,
                note: Some(note),
            });
        }
    };

    let result = ping::probe_subscription(&state, &row, &model, slot, clock).await;

    let mut state_reset = false;
    if result.ok {
        match state_machine::apply(
            &state.db,
            &state.app_handle,
            &state.event_log_tx,
            rt.clone(),
            state_machine::Event::UserManualReset,
        )
        .await
        {
            Ok(_) => state_reset = true,
            Err(e) => warn!(?e, "UserManualReset apply 失败, 复活效果未生效"),
        }
    }
    Ok(TestConnectionResult {
        ok: result.ok,
        message: result.message,
        http_status: result.http_status,
        model_used: Some(model),
        state_reset,
        note: result.note,
    })
}

#[tauri::command]
pub async fn refresh_model_list(
    state: State<'_, AppState>,
    id: String,
) -> AppResult<RefreshModelListResult> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    let rt = {
        let subs = state.subscriptions.read().await;
        subs.get(&id)
            .cloned()
            .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?
    };
    let row = {
        let g = rt.read().await;
        g.row.clone()
    };
    // System One 订阅没有可用的模型列表 (实测), 且内置行会继承厂商级的 discovery 配置, 拉下来的是对话模型。
    if row.endpoint_protocol == crate::provider::model::EndpointProtocol::Systemone {
        return Err(AppError::BadRequest(
            "System One 订阅没有模型列表, 请手动填写 Jev 模型".into(),
        ));
    }

    // OAuth 订阅走独立的 chatgpt_models 路径 (端点 / 鉴权 / 响应格式都不同),
    // 其他 provider 走通用的 OpenAI /v1/models envelope.
    let result = if matches!(row.auth_type, AuthType::ChatgptOauth) {
        crate::oauth::chatgpt_models::fetch_and_cache(
            &state.db,
            &state.http_client,
            &state.chatgpt_oauth,
            &row,
        )
        .await
        .map(|cache| (cache, None))
    } else {
        model_discovery::fetch_and_cache(&state.db, &state.http_client, &row)
            .await
            .map(|(cache, url)| (cache, Some(url)))
    };

    match result {
        Ok((cache, worked_url)) => {
            let mut guard = rt.write().await;
            // 自定义订阅靠候选探测打通的地址写回 snapshot, 下次直接命中。
            // 只在与现值不同时落库; 失败不影响本次结果 (下次刷新会再探测一遍)。
            if let Some(url) = worked_url {
                if guard.row.is_user_defined
                    && guard.row.model_discovery.url.as_deref() != Some(url.as_str())
                {
                    guard.row.model_discovery.enabled = true;
                    guard.row.model_discovery.url = Some(url);
                    if let Err(e) = store::update_row(&state.db, &guard.row).await {
                        warn!(?e, "models 地址写回订阅失败");
                    }
                }
            }
            guard.model_cache = Some(ModelCache {
                fetched_at: cache.fetched_at,
                models: cache.models.clone(),
            });
            Ok(RefreshModelListResult::Auto {
                models: cache.models,
                fetched_at: cache.fetched_at.timestamp_millis(),
            })
        }
        Err(e) => Ok(RefreshModelListResult::ManualFallback {
            reason: e.to_string(),
        }),
    }
}

/// 新建自定义订阅的表单在**保存前**拉模型列表 (issue #44)。只发一次 GET, 不写库 ——
/// 刻意不复用内置向导「先落占位订阅再 refresh」的两步流程, 那会留下 `(pending)` 残留订阅。
#[derive(Debug, Deserialize)]
pub struct ProbeCustomModelsInput {
    pub base_url: String,
    pub auth_header_name: String,
    pub auth_header_format: AuthHeaderFormat,
    pub api_key: String,
    #[serde(default)]
    pub protocol: CustomProtocol,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProbeCustomModelsResult {
    Auto {
        models: Vec<ModelInfo>,
        /// 实际打通的完整地址, 前端保存时原样回传给 `CreateSource::Custom.models_url`。
        models_url: String,
    },
    ManualFallback {
        reason: String,
    },
}

#[tauri::command]
pub async fn probe_custom_models(
    state: State<'_, AppState>,
    input: ProbeCustomModelsInput,
) -> AppResult<ProbeCustomModelsResult> {
    let base_url = input.base_url.trim().to_string();
    validate_base_url(&base_url)?;
    if input.api_key.is_empty() {
        return Err(AppError::BadRequest("请先填写 API Key".into()));
    }
    if input.auth_header_name.trim().is_empty() {
        return Err(AppError::BadRequest("鉴权 header 名不能为空".into()));
    }

    let target = model_discovery::ProbeTarget {
        base_url,
        path: input.protocol.default_models_path().into(),
        auth_type: input.protocol.auth_type(),
        auth_header_name: input.auth_header_name,
        auth_header_value: input.auth_header_format.apply(&input.api_key),
        required_headers: BTreeMap::new(),
        envelope: None,
    }
    .with_custom_defaults();

    Ok(
        match model_discovery::probe(&state.http_client, &target).await {
            Ok(found) => ProbeCustomModelsResult::Auto {
                models: found.models,
                models_url: found.url,
            },
            Err(e) => ProbeCustomModelsResult::ManualFallback {
                reason: e.to_string(),
            },
        },
    )
}

/// 余额刷新结果. 前端按 kind 分发渲染.
///
/// - `success`: 成功拉到余额, 数据已写 DB + runtime, UI 同步更新
/// - `failed`: 网络/HTTP/解析失败, UI 显示 reason, 旧缓存值仍可见 (不擦)
/// - `unsupported`: provider yaml 没声明 balance_discovery, UI 不应展示余额卡片
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RefreshBalanceResult {
    Success {
        snapshot: BalanceSnapshot,
        fetched_at: i64,
    },
    Failed {
        reason: String,
    },
    Unsupported,
}

#[tauri::command]
pub async fn refresh_subscription_balance(
    state: State<'_, AppState>,
    id: String,
) -> AppResult<RefreshBalanceResult> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    let rt = {
        let subs = state.subscriptions.read().await;
        subs.get(&id)
            .cloned()
            .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?
    };
    let row = {
        let g = rt.read().await;
        g.row.clone()
    };

    // 早返 Unsupported, 避免发出空请求
    if row.balance_discovery.is_none() {
        return Ok(RefreshBalanceResult::Unsupported);
    }

    match balance_discovery::fetch_and_cache(&state.db, &state.http_client, &row).await {
        Ok(snapshot) => {
            let fetched_at = snapshot.fetched_at.timestamp_millis();
            // 写回 runtime, 下一次前端 list_subscriptions 就拿到新值
            {
                let mut guard = rt.write().await;
                guard.balance_cache = Some(snapshot.clone());
            }
            let low_entry = snapshot
                .entries
                .iter()
                .find(|e| matches!(e.severity, crate::subscription::model::BalanceSeverity::Critical))
                .or_else(|| {
                    snapshot
                        .entries
                        .iter()
                        .find(|e| matches!(e.severity, crate::subscription::model::BalanceSeverity::Low))
                });
            if let Some(entry) = low_entry {
                let provider_name = if row.provider_display_name.is_empty() {
                    row.provider_id.clone()
                } else {
                    row.provider_display_name.clone()
                };
                state
                    .notify
                    .emit(crate::notify::NotifyEvent::SubscriptionBalanceLow {
                        subscription_id: row.id.to_string(),
                        subscription_name: row.display_name.clone(),
                        provider_name,
                        remaining: entry.value_text.clone(),
                        unit: entry.unit.clone(),
                    });
            }
            Ok(RefreshBalanceResult::Success {
                snapshot,
                fetched_at,
            })
        }
        Err(e) => Ok(RefreshBalanceResult::Failed {
            reason: e.to_string(),
        }),
    }
}

pub(crate) fn validate_base_url(s: &str) -> AppResult<()> {
    if !(s.starts_with("http://") || s.starts_with("https://")) {
        return Err(AppError::BadRequest(
            "base_url 必须以 http:// 或 https:// 开头".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_messages_path(s: &str) -> AppResult<()> {
    if !s.starts_with('/') {
        return Err(AppError::BadRequest("messages_path 必须以 / 开头".into()));
    }
    Ok(())
}

/// Gemini generateContent 把 model 嵌在 URL 路径里, dispatch 层靠 `{model}` 占位符替换。
pub(crate) fn validate_gemini_messages_path(s: &str) -> AppResult<()> {
    if !s.contains("{model}") {
        return Err(AppError::BadRequest(
            "Gemini 兼容订阅的 messages_path 必须包含 {model} 占位符".into(),
        ));
    }
    Ok(())
}

/// 禁止用户自定义的保留头: 由 HTTP 栈/dispatch 层自动管理, 允许设置只会产生
/// 被覆盖的假象或破坏连接语义。以小写形式比较。
const RESERVED_HEADER_NAMES: &[&str] = &[
    "content-type",
    "content-length",
    "host",
    "transfer-encoding",
    "connection",
];
/// 额外 header 条数上限, 纯防御性 (真实网关场景 1~3 条)。
const MAX_REQUIRED_HEADERS: usize = 20;

/// 校验自定义订阅的额外出站 header。`auth_header_name` 须传「patch 后生效的」鉴权头名。
/// 用 reqwest::header::{HeaderName, HeaderValue} 解析 —— 与 dispatch 层七处注入点同类型,
/// 保证校验通过的 header 不会在出站时被静默跳过 (dispatch 对非法项是 if let Ok 静默 skip)。
/// Headers a translation dispatch sets itself for compliance / anti-abuse; user extra headers
/// must not override them (see CLAUDE.md「UA + originator 策略」).
fn dispatch_owned_headers(auth_type: AuthType) -> &'static [&'static str] {
    use crate::oauth::chatgpt::{CHATGPT_ACCOUNT_ID_HEADER, CODEX_ORIGINATOR_HEADER};
    use crate::oauth::kiro::{KIRO_AGENT_MODE_HEADER, KIRO_AMZ_UA_HEADER, KIRO_OPTOUT_HEADER};
    match auth_type {
        AuthType::ChatgptOauth => &[CODEX_ORIGINATOR_HEADER, "user-agent", CHATGPT_ACCOUNT_ID_HEADER, "openai-beta"],
        AuthType::KiroOauth => &["user-agent", KIRO_AMZ_UA_HEADER, KIRO_OPTOUT_HEADER, KIRO_AGENT_MODE_HEADER],
        _ => &[],
    }
}

/// 校验用户自定义出站头 (`extra_headers`, 所有订阅可编辑)。在 `validate_required_headers`
/// 的全部规则之上, 再拒绝该接入方式固定设置的合规头。
pub(crate) fn validate_extra_headers(
    headers: &BTreeMap<String, String>,
    auth_header_name: &str,
    auth_type: AuthType,
) -> AppResult<()> {
    validate_required_headers(headers, auth_header_name)?;
    let owned = dispatch_owned_headers(auth_type);
    for k in headers.keys() {
        if owned.iter().any(|o| o.eq_ignore_ascii_case(k)) {
            return Err(AppError::BadRequest(format!(
                "header \"{k}\" 由该厂商的接入方式固定设置, 不能自定义"
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_required_headers(
    headers: &BTreeMap<String, String>,
    auth_header_name: &str,
) -> AppResult<()> {
    use reqwest::header::{HeaderName, HeaderValue};

    if headers.len() > MAX_REQUIRED_HEADERS {
        return Err(AppError::BadRequest(format!(
            "额外 header 最多 {MAX_REQUIRED_HEADERS} 条 (当前 {} 条)",
            headers.len()
        )));
    }
    // dispatch 层空 auth 名回退 Authorization, 比较口径保持一致
    let auth_lower = if auth_header_name.is_empty() {
        "authorization".to_string()
    } else {
        auth_header_name.to_ascii_lowercase()
    };
    let mut seen = std::collections::HashSet::new();
    for (k, v) in headers {
        if k.trim().is_empty() {
            return Err(AppError::BadRequest("header 名不能为空".into()));
        }
        if HeaderName::try_from(k.as_str()).is_err() {
            return Err(AppError::BadRequest(format!(
                "header 名 \"{k}\" 含非法字符 (只允许字母、数字、连字符等 HTTP token 字符)"
            )));
        }
        let lower = k.to_ascii_lowercase();
        if RESERVED_HEADER_NAMES.contains(&lower.as_str()) {
            return Err(AppError::BadRequest(format!(
                "header \"{k}\" 是保留头, 由系统自动设置, 不能自定义"
            )));
        }
        if lower == auth_lower {
            return Err(AppError::BadRequest(format!(
                "header \"{k}\" 与鉴权 header 同名, 会覆盖鉴权信息, 请改用其他名称"
            )));
        }
        if !seen.insert(lower) {
            return Err(AppError::BadRequest(format!(
                "header \"{k}\" 与另一条仅大小写不同, 发送时会互相覆盖, 请合并为一条"
            )));
        }
        if v.trim().is_empty() {
            return Err(AppError::BadRequest(format!("header \"{k}\" 的值不能为空")));
        }
        if !v.is_ascii() {
            return Err(AppError::BadRequest(format!(
                "header \"{k}\" 的值含非 ASCII 字符 (如中文), HTTP header 值只能用可见 ASCII"
            )));
        }
        if HeaderValue::from_str(v).is_err() {
            return Err(AppError::BadRequest(format!(
                "header \"{k}\" 的值含非法字符 (不允许换行等控制字符)"
            )));
        }
    }
    Ok(())
}

/// 单个订阅被哪些虚拟模型引用. `collect_references` 的单条包装,
/// `get_subscription` / `update_token_quotas` / `reset_total_quota_usage` 共用.
async fn referenced_by_names(state: &AppState, id: &Uuid) -> Vec<String> {
    collect_references(state)
        .await
        .remove(id)
        .unwrap_or_default()
}

pub(crate) fn validate_token_quotas(q: &TokenQuotas) -> AppResult<()> {
    for p in crate::subscription::quota::ALL_PERIODS {
        if q.limit(p) == Some(0) {
            return Err(AppError::BadRequest(format!(
                "{} 限额必须大于 0 (不限请留空)",
                p.label_zh()
            )));
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn update_token_quotas(
    state: State<'_, AppState>,
    id: String,
    quotas: TokenQuotas,
) -> AppResult<SubscriptionDto> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    validate_token_quotas(&quotas)?;
    let rt = state
        .get_subscription(&id)
        .await
        .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?;
    let row_snapshot = {
        let mut g = rt.write().await;
        g.row.token_quotas = quotas;
        g.row.updated_at = Utc::now();
        g.row.clone()
    };
    store::update_row(&state.db, &row_snapshot).await?;
    let referenced_by = referenced_by_names(&state, &id).await;
    let guard = rt.read().await;
    Ok(SubscriptionDto::from_runtime(&guard, referenced_by, &state.providers()))
}

/// Shared by `update_slot_schedules` and backup import so both reject the same rows. Takes the
/// narrowest inputs both callers have (import works on an export struct, not a `SubscriptionRow`).
/// System One is checked first: its subscriptions have no slot-to-model mapping to schedule.
pub(crate) fn check_schedules_for(
    endpoint_protocol: EndpointProtocol,
    s: &SlotSchedules,
) -> AppResult<()> {
    if endpoint_protocol == EndpointProtocol::Systemone && !s.is_empty() {
        return Err(AppError::BadRequest("System One 订阅不支持分时段".into()));
    }
    validate_slot_schedules(s).map_err(AppError::BadRequest)
}

#[tauri::command]
pub async fn update_slot_schedules(
    state: State<'_, AppState>,
    id: String,
    schedules: SlotSchedules,
) -> AppResult<SubscriptionDto> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    let rt = state
        .get_subscription(&id)
        .await
        .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?;
    let row_snapshot = {
        let mut g = rt.write().await;
        check_schedules_for(g.row.endpoint_protocol, &schedules)?;
        g.row.slot_schedules = schedules;
        g.health_revision = g.health_revision.wrapping_add(1);
        g.row.updated_at = Utc::now();
        g.row.clone()
    };
    store::update_row(&state.db, &row_snapshot).await?;
    let referenced_by = referenced_by_names(&state, &id).await;
    let guard = rt.read().await;
    Ok(SubscriptionDto::from_runtime(&guard, referenced_by, &state.providers()))
}

/// The host machine's local wall clock, as the scheduler sees it. The web UI / TUI may run on
/// another machine, so they ask the host instead of reading their own clock.
#[derive(Debug, Serialize)]
pub struct HostClockDto {
    /// 1 = Monday .. 7 = Sunday.
    pub weekday: u8,
    /// Minutes since local midnight, 0..1440.
    pub minute: u16,
    pub epoch_ms: i64,
}

#[tauri::command]
pub async fn get_host_clock() -> AppResult<HostClockDto> {
    let now = WallClock::now();
    Ok(HostClockDto {
        weekday: now.weekday,
        minute: now.minute,
        epoch_ms: Utc::now().timestamp_millis(),
    })
}

#[tauri::command]
pub async fn reset_total_quota_usage(
    state: State<'_, AppState>,
    id: String,
) -> AppResult<SubscriptionDto> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("无效 id".into()))?;
    let rt = state
        .get_subscription(&id)
        .await
        .ok_or_else(|| AppError::SubscriptionNotFound(id.to_string()))?;
    let usage = {
        let mut g = rt.write().await;
        g.quota_usage.reset_total(Utc::now());
        g.quota_usage.clone()
    };
    store::save_quota_usage_snapshot(&state.db, &id, &usage).await?;
    let referenced_by = referenced_by_names(&state, &id).await;
    let guard = rt.read().await;
    Ok(SubscriptionDto::from_runtime(&guard, referenced_by, &state.providers()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_headers_reject_compliance_headers() {
        let h = |k: &str| hdrs(&[(k, "v")]);
        for k in ["originator", "User-Agent", "ChatGPT-Account-Id", "OpenAI-Beta"] {
            assert!(
                validate_extra_headers(&h(k), "Authorization", AuthType::ChatgptOauth).is_err(),
                "{k} must be rejected for codex"
            );
        }
        for k in ["user-agent", "x-amz-user-agent", "x-amzn-codewhisperer-optout", "x-amzn-kiro-agent-mode"] {
            assert!(
                validate_extra_headers(&h(k), "Authorization", AuthType::KiroOauth).is_err(),
                "{k} must be rejected for kiro"
            );
        }
        assert!(validate_extra_headers(&h("user-agent"), "x-api-key", AuthType::ApiKey).is_ok());
        assert!(validate_extra_headers(&h("X-Team"), "x-api-key", AuthType::ChatgptOauth).is_ok());
        assert!(validate_extra_headers(&h("X-API-Key"), "x-api-key", AuthType::ApiKey).is_err());
        assert!(validate_extra_headers(&h("host"), "x-api-key", AuthType::ApiKey).is_err());
    }

    fn hdrs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn empty_map_is_ok() {
        // 清空场景合法 (整块替换语义下空 map = 清空)
        assert!(validate_required_headers(&BTreeMap::new(), "Authorization").is_ok());
    }

    #[test]
    fn issue_35_case_x_dst_is_ok() {
        assert!(validate_required_headers(&hdrs(&[("X-DST", "eastus2")]), "Authorization").is_ok());
    }

    #[test]
    fn more_than_20_entries_rejected() {
        let m: BTreeMap<String, String> = (0..21)
            .map(|i| (format!("X-H-{i}"), "v".to_string()))
            .collect();
        let err = validate_required_headers(&m, "Authorization").unwrap_err();
        assert!(err.to_string().contains("20"));
    }

    #[test]
    fn empty_key_rejected() {
        assert!(validate_required_headers(&hdrs(&[("", "v")]), "Authorization").is_err());
        assert!(validate_required_headers(&hdrs(&[("  ", "v")]), "Authorization").is_err());
    }

    #[test]
    fn key_with_space_rejected() {
        assert!(validate_required_headers(&hdrs(&[("X DST", "v")]), "Authorization").is_err());
    }

    #[test]
    fn key_with_non_ascii_rejected() {
        assert!(validate_required_headers(&hdrs(&[("头名", "v")]), "Authorization").is_err());
    }

    #[test]
    fn reserved_header_rejected_case_insensitive() {
        assert!(
            validate_required_headers(&hdrs(&[("Content-Type", "v")]), "Authorization").is_err()
        );
        assert!(validate_required_headers(&hdrs(&[("HOST", "v")]), "Authorization").is_err());
    }

    #[test]
    fn same_name_as_auth_header_rejected() {
        let err = validate_required_headers(&hdrs(&[("authorization", "v")]), "Authorization")
            .unwrap_err();
        assert!(err.to_string().contains("鉴权"));
    }

    #[test]
    fn empty_auth_name_falls_back_to_authorization() {
        // dispatch 层空 auth 名回退 Authorization (openai_responses_dispatch.rs:128-132), 校验口径一致
        assert!(validate_required_headers(&hdrs(&[("Authorization", "v")]), "").is_err());
    }

    #[test]
    fn case_insensitive_duplicate_keys_rejected() {
        // BTreeMap 允许并存, 但 HeaderMap insert 大小写不敏感会互相覆盖
        assert!(
            validate_required_headers(&hdrs(&[("X-DST", "a"), ("x-dst", "b")]), "Authorization")
                .is_err()
        );
    }

    #[test]
    fn empty_value_rejected() {
        assert!(validate_required_headers(&hdrs(&[("X-DST", "")]), "Authorization").is_err());
        assert!(validate_required_headers(&hdrs(&[("X-DST", "  ")]), "Authorization").is_err());
    }

    #[test]
    fn non_ascii_value_rejected() {
        // 注意: HeaderValue::from_str 对 0x80+ 字节其实放行 (按 opaque bytes 发送),
        // 所以必须显式 is_ascii() 检查, 不能只靠解析
        assert!(validate_required_headers(&hdrs(&[("X-DST", "东区")]), "Authorization").is_err());
    }

    #[test]
    fn control_char_value_rejected() {
        assert!(validate_required_headers(&hdrs(&[("X-DST", "a\nb")]), "Authorization").is_err());
    }

    #[test]
    fn value_with_surrounding_spaces_ok() {
        // trim 仅用于判空, 非空值带空格放行、存原样
        assert!(
            validate_required_headers(&hdrs(&[("X-DST", " eastus2 ")]), "Authorization").is_ok()
        );
    }
    fn slots_with_jev(jev: &str) -> ModelSlots {
        ModelSlots {
            fable: "f".into(),
            opus: "o".into(),
            sonnet: "s".into(),
            haiku: "h".into(),
            fallback: "fb".into(),
            jev: jev.into(),
        }
    }

    #[test]
    fn systemone_profile_is_a_jev_only_api_key_subscription() {
        let p = custom_profile(CustomProtocol::Systemone);
        assert_eq!(p.marker, "custom-systemone");
        assert_eq!(p.auth_type, AuthType::ApiKey);
        assert_eq!(p.icon, "custom");
        assert_eq!(p.endpoint_protocol, EndpointProtocol::Systemone);
        assert!(!p.discovery.enabled, "System One 没有可用的模型列表");
        assert!(p.discovery.example_models.is_empty());
        assert!(p.discovery.url.is_none());
    }

    #[test]
    fn chat_profiles_keep_their_previous_values() {
        let cases = [
            (CustomProtocol::Anthropic, "custom", AuthType::ApiKey, "custom"),
            (CustomProtocol::Gemini, "custom-gemini", AuthType::GeminiApiKey, "google"),
            (CustomProtocol::OpenaiResponses, "custom-openai", AuthType::OpenaiResponsesApiKey, "openai"),
            (CustomProtocol::OpenaiChatCompletions, "custom-openai-chat", AuthType::OpenaiChatCompletionsApiKey, "openai"),
            (CustomProtocol::GeminiInteractions, "custom-gemini-interactions", AuthType::GeminiInteractionsApiKey, "google"),
        ];
        for (protocol, marker, auth, icon) in cases {
            let p = custom_profile(protocol);
            assert_eq!((p.marker, p.auth_type, p.icon), (marker, auth, icon), "{protocol:?}");
            assert_eq!(p.endpoint_protocol, EndpointProtocol::Messages, "{protocol:?}");
            assert!(p.discovery.enabled, "{protocol:?}");
        }
        assert_eq!(custom_profile(CustomProtocol::Gemini).discovery.path, "/v1beta/models");
        assert_eq!(custom_profile(CustomProtocol::OpenaiResponses).discovery.path, "/v1/models");
    }

    #[test]
    fn require_jev_model_rejects_empty_and_blank() {
        assert!(require_jev_model(&slots_with_jev("jev-latest")).is_ok());
        for bad in ["", "   ", "\t"] {
            let err = require_jev_model(&slots_with_jev(bad)).unwrap_err();
            assert!(err.to_string().contains("自定义 System One 订阅必须填写 Jev 模型"), "{bad:?} -> {err}");
        }
    }

    #[test]
    fn normalize_systemone_keeps_only_the_trimmed_jev_slot() {
        let out = normalize_custom_slots(CustomProtocol::Systemone, slots_with_jev("  jev-latest ")).unwrap();
        assert_eq!(out.jev, "jev-latest");
        for v in [&out.fable, &out.opus, &out.sonnet, &out.haiku, &out.fallback] {
            assert!(v.is_empty(), "对话槽对 systemone 订阅无意义, 应清空: {out:?}");
        }
        assert!(normalize_custom_slots(CustomProtocol::Systemone, slots_with_jev(" ")).is_err());
    }

    #[test]
    fn normalize_chat_protocol_drops_a_stale_jev_slot() {
        let out = normalize_custom_slots(CustomProtocol::Anthropic, slots_with_jev("jev-latest")).unwrap();
        assert_eq!(out.jev, "", "从 systemone 表单切过来时残留的 jev 槽不应落库");
        assert_eq!((out.fable.as_str(), out.opus.as_str(), out.fallback.as_str()), ("f", "o", "fb"));
    }

    #[test]
    fn update_rule_only_applies_to_user_defined_systemone() {
        assert!(jev_required_on_update(true, EndpointProtocol::Systemone));
        assert!(!jev_required_on_update(false, EndpointProtocol::Systemone), "内置 systemone: 槽空 = 用示例模型");
        assert!(!jev_required_on_update(true, EndpointProtocol::Messages));
    }

    #[test]
    fn systemone_wire_name_round_trips() {
        let p: CustomProtocol = serde_json::from_value(serde_json::json!("systemone")).unwrap();
        assert_eq!(p, CustomProtocol::Systemone);
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    #[test]
    fn switching_endpoint_cannot_change_protocol() {
        use crate::provider::model::EndpointProtocol::{Messages, Systemone};
        assert!(protocol_switch_rejection(Messages, Messages).is_none());
        assert!(protocol_switch_rejection(Systemone, Systemone).is_none());
        assert!(protocol_switch_rejection(Messages, Systemone).is_some());
        assert!(protocol_switch_rejection(Systemone, Messages).is_some());
    }

    fn rule(start: &str) -> crate::subscription::schedule::ScheduleRule {
        crate::subscription::schedule::ScheduleRule {
            days: vec![1],
            start: start.into(),
            end: "09:00".into(),
            model: "m".into(),
            effort: None,
        }
    }

    #[test]
    fn schedules_are_rejected_for_systemone_but_empty_is_fine() {
        let mut s = SlotSchedules::default();
        assert!(check_schedules_for(EndpointProtocol::Systemone, &s).is_ok());
        s.opus = vec![rule("08:00")];
        let err = check_schedules_for(EndpointProtocol::Systemone, &s).unwrap_err();
        assert!(err.to_string().contains("System One"), "{err}");
        assert!(check_schedules_for(EndpointProtocol::Messages, &s).is_ok());
    }

    #[test]
    fn schedules_with_bad_time_are_rejected_for_normal_rows() {
        let mut s = SlotSchedules::default();
        s.opus = vec![rule("08:15")];
        let err = check_schedules_for(EndpointProtocol::Messages, &s).unwrap_err();
        assert!(matches!(err, AppError::BadRequest(_)), "{err}");
    }

    #[test]
    fn systemone_check_runs_before_rule_validation() {
        let mut s = SlotSchedules::default();
        s.opus = vec![rule("08:15")];
        let err = check_schedules_for(EndpointProtocol::Systemone, &s).unwrap_err();
        assert!(err.to_string().contains("System One"), "{err}");
    }
}

#[cfg(test)]
mod clone_tests {
    use super::*;

    #[test]
    fn api_key_copy_keeps_config_and_resets_failure() {
        let mut source = SubscriptionRow::test_fixture("anthropic", "default");
        source.auth_type = AuthType::ApiKey;
        source.api_key = "test-key".into();
        source.enabled = false;
        source.is_auth_failed = true;
        source.last_error_message = Some("expired".into());
        let now = Utc::now();
        let copy = duplicate_subscription_row(&source, "Copy", now).unwrap();

        assert_ne!(copy.id, source.id);
        assert_eq!(copy.api_key, source.api_key);
        assert_eq!(copy.base_url, source.base_url);
        assert_eq!(copy.display_name, "Copy");
        assert_eq!(copy.created_at, now);
        assert!(!copy.enabled);
        assert!(!copy.is_auth_failed);
        assert!(copy.last_error_message.is_none());
        assert!(source.is_auth_failed);
        source.auth_type = AuthType::ChatgptOauth;
        assert!(duplicate_subscription_row(&source, "OAuth copy", now).is_err());
    }
}
