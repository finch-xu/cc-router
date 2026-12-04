//! POST /ui/api/cmd/{name}: 把 Tauri command 暴露成 HTTP.
//!
//! `#[tauri::command]` 不改变原函数, 这里拿 `AppHandle::state::<AppState>()` 造出
//! `State<'_, AppState>` 后直接调用原函数, 业务逻辑零复制.
//! 请求体 = 前端 `invoke(name, args)` 的 args 对象 (camelCase 键); 响应 = 返回值 JSON;
//! AppError 用现有 Serialize 实现输出 `{code, message}`, 与 Tauri 拒绝值同形.
//!
//! 加新 command 的规则: lib.rs::invoke_handler 加一行, 这里的 web_commands! 也加一行.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use tauri::Manager;

use crate::commands;
use crate::error::AppError;
use crate::state::AppState;

#[derive(Debug)]
pub enum DispatchError {
    Unknown,
    BadArgs(String),
    Serialize(String),
    Command(AppError),
    NotReady,
}

pub fn status_for(e: &AppError) -> StatusCode {
    match e {
        AppError::ProviderNotFound(_)
        | AppError::EndpointNotFound(_)
        | AppError::SubscriptionNotFound(_)
        | AppError::UnknownVirtualModel(_) => StatusCode::NOT_FOUND,
        AppError::BadRequest(_) => StatusCode::BAD_REQUEST,
        AppError::BadGateway(_) => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// 空 body 视为 `{}` (前端 invoke 无参数时); 非对象一律 400.
pub fn parse_body(body: &Bytes) -> Result<Value, String> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    if !v.is_object() {
        return Err("args must be a JSON object".to_string());
    }
    Ok(v)
}

/// 登记表. 语法: `name(arg: Type, ...) => <返回 AppResult<T: Serialize> 的表达式>`.
/// 表达式里可用三个调用方给定的标识符: `st` (State<'_, AppState>), `app` (AppHandle),
/// `args` (按行声明的参数结构体). 用调用方传入的 ident 是为了绕过 macro_rules 卫生性.
macro_rules! web_commands {
    (
        ($st:ident, $app:ident, $args:ident)
        $( $name:ident ( $( $arg:ident : $ty:ty ),* $(,)? ) => $body:expr ),* $(,)?
    ) => {
        pub const REGISTERED: &[&str] = &[ $( stringify!($name) ),* ];

        #[allow(unused_variables, clippy::redundant_closure_call)]
        pub async fn dispatch(
            name: &str,
            raw: Value,
            state: &AppState,
        ) -> Result<Value, DispatchError> {
            match name {
                $(
                    stringify!($name) => {
                        #[derive(serde::Deserialize)]
                        #[serde(rename_all = "camelCase")]
                        #[allow(dead_code)]
                        struct Args { $( $arg: $ty, )* }
                        let $args: Args = serde_json::from_value(raw)
                            .map_err(|e| DispatchError::BadArgs(e.to_string()))?;
                        let handle = state.app_handle.clone();
                        let $st: tauri::State<'_, AppState> = match handle.try_state::<AppState>() {
                            Some(s) => s,
                            None => return Err(DispatchError::NotReady),
                        };
                        let $app: tauri::AppHandle = state.app_handle.clone();
                        let out = $body;
                        match out {
                            Ok(v) => serde_json::to_value(v)
                                .map_err(|e| DispatchError::Serialize(e.to_string())),
                            Err(e) => Err(DispatchError::Command(e)),
                        }
                    }
                )*
                _ => Err(DispatchError::Unknown),
            }
        }
    };
}

use crate::commands::backup::ImportOptions;
use crate::commands::events::EventFilters;
use crate::commands::oauth::{CreateChatGptOAuthSubscriptionInput, CreateKiroSubscriptionInput};
use crate::commands::receipts::ReceiptRange;
use crate::commands::requests::RequestLogFilters;
use crate::commands::statistics::{BreakdownBy, StatsRange};
use crate::commands::subscriptions::{
    CreateSubscriptionInput, ProbeCustomModelsInput, SubscriptionPatch,
};
use crate::commands::virtual_models::{CustomVirtualModelDto, CustomVirtualModelInput, UpdateVirtualModelInput};
use crate::settings::model::SettingsPatch;
use crate::subscription::model::KiroDisguise;
use crate::subscription::quota::TokenQuotas;
use crate::subscription::schedule::SlotSchedules;

/// 网页 / TUI 通道上被拒绝的 command 的统一回复。
const DESKTOP_ONLY: &str = "此操作只能在桌面 app 里执行";

web_commands! {
    (st, app, args)
    // providers
    list_providers() => commands::providers::list_providers(st).await,
    // subscriptions
    list_subscriptions() => commands::subscriptions::list_subscriptions(st).await,
    get_subscription(id: String) => commands::subscriptions::get_subscription(st, args.id).await,
    clone_subscription(id: String, display_name: String) => commands::subscriptions::clone_subscription(st, args.id, args.display_name).await,
    create_subscription(input: CreateSubscriptionInput) => commands::subscriptions::create_subscription(st, args.input).await,
    preview_outbound_headers(subscription_id: String, header_policy: crate::subscription::header_policy::HeaderPolicy, headers: std::collections::BTreeMap<String, String>, auth_header_name: Option<String>, auth_header_format: Option<crate::provider::model::AuthHeaderFormat>) => commands::header_preview::preview_outbound_headers(st, args.subscription_id, args.header_policy, args.headers, args.auth_header_name, args.auth_header_format).await,
    update_subscription(id: String, patch: SubscriptionPatch) => commands::subscriptions::update_subscription(st, args.id, args.patch).await,
    preview_subscription_rebuild(id: String) => commands::subscriptions::preview_subscription_rebuild(st, args.id).await,
    rebuild_subscription_connection(id: String) => commands::subscriptions::rebuild_subscription_connection(st, args.id).await,
    update_subscription_key(id: String, new_key: String) => commands::subscriptions::update_subscription_key(st, args.id, args.new_key).await,
    delete_subscription(id: String) => commands::subscriptions::delete_subscription(st, args.id).await,
    set_subscription_enabled(id: String, enabled: bool) => commands::subscriptions::set_subscription_enabled(st, args.id, args.enabled).await,
    test_connection(id: String) => commands::subscriptions::test_connection(st, args.id).await,
    refresh_model_list(id: String) => commands::subscriptions::refresh_model_list(st, args.id).await,
    probe_custom_models(input: ProbeCustomModelsInput) => commands::subscriptions::probe_custom_models(st, args.input).await,
    refresh_subscription_balance(id: String) => commands::subscriptions::refresh_subscription_balance(st, args.id).await,
    update_token_quotas(id: String, quotas: TokenQuotas) => commands::subscriptions::update_token_quotas(st, args.id, args.quotas).await,
    update_slot_schedules(id: String, schedules: SlotSchedules) => commands::subscriptions::update_slot_schedules(st, args.id, args.schedules).await,
    get_host_clock() => commands::subscriptions::get_host_clock().await,
    reset_total_quota_usage(id: String) => commands::subscriptions::reset_total_quota_usage(st, args.id).await,
    // ChatGPT OAuth
    start_chatgpt_browser_flow() => commands::oauth::start_chatgpt_browser_flow(st).await,
    poll_chatgpt_browser_flow(flow_id: String) => commands::oauth::poll_chatgpt_browser_flow(st, args.flow_id).await,
    cancel_chatgpt_browser_flow(flow_id: Option<String>) => commands::oauth::cancel_chatgpt_browser_flow(st, args.flow_id).await,
    start_chatgpt_device_flow() => commands::oauth::start_chatgpt_device_flow(st).await,
    poll_chatgpt_device_code(device_code: String) => commands::oauth::poll_chatgpt_device_code(st, args.device_code).await,
    create_chatgpt_oauth_subscription(input: CreateChatGptOAuthSubscriptionInput) => commands::oauth::create_chatgpt_oauth_subscription(st, args.input).await,
    forget_chatgpt_oauth_cache(subscription_id: String) => commands::oauth::forget_chatgpt_oauth_cache(st, args.subscription_id).await,
    get_chatgpt_oauth_usage(subscription_id: String) => commands::oauth::get_chatgpt_oauth_usage(st, args.subscription_id).await,
    // Kiro
    import_kiro_credentials_from_file(path: String) => commands::oauth::import_kiro_credentials_from_file(st, args.path).await,
    import_kiro_credentials_from_text(json: String) => commands::oauth::import_kiro_credentials_from_text(st, args.json).await,
    start_kiro_device_flow(region: Option<String>) => commands::oauth::start_kiro_device_flow(st, args.region).await,
    poll_kiro_device_code(device_code: String) => commands::oauth::poll_kiro_device_code(st, args.device_code).await,
    create_kiro_subscription(input: CreateKiroSubscriptionInput) => commands::oauth::create_kiro_subscription(st, args.input).await,
    forget_kiro_oauth_cache(subscription_id: String) => commands::oauth::forget_kiro_oauth_cache(st, args.subscription_id).await,
    update_kiro_disguise_fields(subscription_id: String, disguise: KiroDisguise) => commands::oauth::update_kiro_disguise_fields(st, args.subscription_id, args.disguise).await,
    // virtual models
    list_custom_virtual_models() => commands::virtual_models::list_custom_virtual_models(st).await,
    create_custom_virtual_model(model: CustomVirtualModelDto) => commands::virtual_models::create_custom_virtual_model(st, args.model).await,
    update_custom_virtual_model(name: String, input: CustomVirtualModelInput) => commands::virtual_models::update_custom_virtual_model(st, args.name, args.input).await,
    delete_custom_virtual_model(name: String) => commands::virtual_models::delete_custom_virtual_model(st, args.name).await,
    list_virtual_models() => commands::virtual_models::list_virtual_models(st).await,
    update_virtual_model(name: String, input: UpdateVirtualModelInput) => commands::virtual_models::update_virtual_model(st, args.name, args.input).await,
    // request logs
    get_request_headers(id: String) => commands::requests::get_request_headers(st, args.id).await,
    get_request_detail(id: String) => commands::requests::get_request_detail(st, args.id).await,
    list_session_requests(session_id: String, around_ms: i64, radius: Option<u32>) => commands::requests::list_session_requests(st, args.session_id, args.around_ms, args.radius).await,
    get_request_facets(filters: Option<RequestLogFilters>) => commands::requests::get_request_facets(st, args.filters).await,
    get_request_neighbors(id: String, filters: Option<RequestLogFilters>) => commands::requests::get_request_neighbors(st, args.id, args.filters).await,
    list_requests(page: u32, page_size: u32, filters: Option<RequestLogFilters>) => commands::requests::list_requests(st, args.page, args.page_size, args.filters).await,
    export_requests_csv(path: String, filters: Option<RequestLogFilters>) => commands::requests::export_requests_csv(st, args.path, args.filters).await,
    export_requests_csv_text(filters: Option<RequestLogFilters>) => commands::requests::export_requests_csv_text(st, args.filters).await,
    list_supported_client_tools() => commands::requests::list_supported_client_tools().await,
    get_client_activity() => commands::requests::get_client_activity(st).await,
    get_live_requests(since_ms: Option<i64>) => crate::observability::live_feed::get_live_requests(app, st, args.since_ms).await,
    // statistics / receipts / events
    get_overall_stats(range: StatsRange) => commands::statistics::get_overall_stats(st, args.range).await,
    get_cost_summary(range: StatsRange) => commands::statistics::get_cost_summary(st, args.range).await,
    get_daily_series(range: StatsRange) => commands::statistics::get_daily_series(st, args.range).await,
    get_breakdown(range: StatsRange, by: BreakdownBy) => commands::statistics::get_breakdown(st, args.range, args.by).await,
    get_token_heatmap(days: u32) => commands::statistics::get_token_heatmap(st, args.days).await,
    get_tool_breakdown(range: StatsRange, limit: u32) => commands::statistics::get_tool_breakdown(st, args.range, args.limit).await,
    get_subscription_activity() => commands::statistics::get_subscription_activity(st).await,
    get_request_mix(range: StatsRange) => commands::statistics::get_request_mix(st, args.range).await,
    get_receipt_summary(range: ReceiptRange) => commands::receipts::get_receipt_summary(st, args.range).await,
    list_events(page: u32, page_size: u32, filters: Option<EventFilters>) => commands::events::list_events(st, args.page, args.page_size, args.filters).await,
    // settings / proxy
    get_settings() => commands::settings::get_settings(st).await,
    update_settings(patch: SettingsPatch) => commands::settings::update_settings(st, args.patch).await,
    generate_new_token() => commands::settings::generate_new_token(st).await,
    proxy_status() => commands::proxy::proxy_status(st).await,
    restart_proxy() => commands::proxy::restart_proxy(st).await,
    env_snippet() => commands::proxy::env_snippet(st).await,
    list_lan_addresses() => commands::proxy::list_lan_addresses().await,
    // release notes
    get_release_notes() => commands::release_notes::get_release_notes(st).await,
    mark_release_notes_seen() => commands::release_notes::mark_release_notes_seen(st).await,
    // plugins: 读已安装的两边都开放; 下载 / 安装 / 卸载会改宿主机文件, 只能在桌面窗口
    list_plugins() => commands::plugins::list_plugins(st).await,
    load_plugin(id: String) => commands::plugins::load_plugin(st, args.id).await,
    stage_plugin_from_github(link: String) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    stage_plugin_from_dir(path: String) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    install_staged_plugin(staging_id: String, community_sha256: Option<String>) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    discard_staged_plugin(staging_id: String) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    uninstall_plugin(id: String) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    // 启用会改变 app 行为 (厂商出现在列表里 / 以后的规则改请求), 只在桌面; 停用是安全方向, 两边都开放
    enable_plugin(id: String) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    disable_plugin(id: String) => commands::plugins::disable_plugin(st, args.id).await,
    set_plugin_params(id: String, params: serde_json::Map<String, Value>) => commands::plugins::set_plugin_params(st, args.id, args.params).await,
    test_notifier_plugin(id: String) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    list_notifier_deliveries(id: String) => commands::plugins::list_notifier_deliveries(st, args.id).await,
    list_plugin_virtual_models() => commands::plugins::list_plugin_virtual_models(st).await,
    test_search_plugin(id: String) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    test_desktop_notification() => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    reorder_plugins(plugin_type: String, ordered_ids: Vec<String>) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    dry_run_rules_plugin(id: String, params: Option<serde_json::Map<String, Value>>, limit: Option<u32>) => commands::plugins::dry_run_rules_plugin(st, args.id, args.params, args.limit).await,
    fetch_community_index() => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    // onboarding
    get_onboarding_state() => commands::onboarding::get_onboarding_state(st).await,
    complete_onboarding() => commands::onboarding::complete_onboarding(st).await,
    // app
    factory_reset() => commands::app::factory_reset(st, app).await,
    is_appimage_runtime() => Ok::<bool, AppError>(commands::app::is_appimage_runtime()),
    relaunch_app() => { commands::app::relaunch_app(app); Ok::<(), AppError>(()) },
    get_storage_stats() => commands::app::get_storage_stats(st).await,
    // debug
    open_debug_dump_dir() => commands::debug::open_debug_dump_dir(app).await,
    clear_debug_dumps() => commands::debug::clear_debug_dumps(app).await,
    list_request_dumps(id: String) => commands::debug::list_request_dumps(app, args.id).await,
    reveal_request_dump(id: String, kind: String) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    // updater
    check_for_update() => commands::updater::check_for_update(app, st).await,
    download_install_update() => commands::updater::download_install_update(app, st).await,
    // TLS
    tls_get_status() => commands::tls::tls_get_status(st).await,
    tls_get_ca_pem_path() => commands::tls::tls_get_ca_pem_path(st).await,
    tls_export_ca_zip() => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    tls_get_ca_zip_bytes() => commands::tls::tls_get_ca_zip_bytes(st).await,
    tls_regenerate_leaf() => commands::tls::tls_regenerate_leaf(st).await,
    // 配置导入导出。带密钥导出会把全部 API Key 写进文件, 网页界面从设计上读不到任何 Key, 所以只留桌面端。
    export_config() => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    export_config_text() => commands::backup::export_config_text(st).await,
    preview_config_import(text: String) => commands::backup::preview_config_import(st, args.text).await,
    apply_config_import(text: String, options: ImportOptions) => commands::backup::apply_config_import(st, args.text, args.options).await,
    // TUI
    tui_launch_info() => Ok::<_, AppError>(commands::tui::tui_launch_info().await),
    // 这两条只能从桌面窗口调用: 不能让局域网上的网页用户 (或 TUI) 在宿主机上弹系统授权框 / 改宿主机 PATH。
    // 两边的 command 集合必须一致 (registered_matches_generate_handler), 所以照常登记, 但函数体是拒绝桩。
    install_tui_command() => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    uninstall_tui_command() => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    // 托盘只属于桌面 app; 前端也只在桌面运行时才调它
    get_live_sessions() => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    session_monitor_status() => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    session_monitor_client_version(client: crate::session_monitor::Client) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    configure_session_monitor(client: crate::session_monitor::Client, action: crate::session_monitor::MonitorAction) => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    set_tray_update() => Err::<(), AppError>(AppError::BadRequest(DESKTOP_ONLY.into())),
    // Claude Code integration
    read_claude_code_settings() => commands::integrations::read_claude_code_settings(st).await,
    inspect_claude_code_settings() => commands::integrations::inspect_claude_code_settings(st).await,
    write_claude_code_settings(new_content: String) => commands::integrations::write_claude_code_settings(st, args.new_content).await,
}

/// POST /ui/api/cmd/{name}
pub async fn dispatch_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    let raw = match parse_body(&body) {
        Ok(v) => v,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"code": "bad_args", "message": msg})),
            )
                .into_response()
        }
    };
    match dispatch(&name, raw, &state).await {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(DispatchError::Unknown) => (
            StatusCode::NOT_FOUND,
            Json(json!({"code": "unknown_command", "message": format!("unknown command: {name}")})),
        )
            .into_response(),
        Err(DispatchError::BadArgs(m)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"code": "bad_args", "message": m})),
        )
            .into_response(),
        Err(DispatchError::Serialize(m)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"code": "internal", "message": m})),
        )
            .into_response(),
        Err(DispatchError::Command(e)) => (status_for(&e), Json(e)).into_response(),
        Err(DispatchError::NotReady) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"code": "not_ready", "message": "app state not initialized"})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// 扫描 lib.rs 的 `generate_handler![...]` 登记表, 取每个 path 的最后一段
    /// (函数名), 与 web_commands! 生成的 REGISTERED 做集合对比。两边任何一边
    /// 漏登记都会在这里炸——网页 API 是否完整覆盖桌面 command 集合, 靠这个锁住。
    /// 「添加到 PATH」会在宿主机上弹授权框 / 改 PATH, 网页与 TUI 通道必须是拒绝桩:
    /// 登记行里不允许出现对真实实现的调用。扫源码是因为 `dispatch` 需要完整的 AppState 才能跑。
    #[test]
    fn host_mutating_tui_commands_are_refusal_stubs_here() {
        let src = include_str!("api.rs");
        // tls_export_ca_zip 同理: 写宿主机任意路径。
        for name in ["install_tui_command", "uninstall_tui_command", "tls_export_ca_zip"] {
            assert!(REGISTERED.contains(&name), "{name} 必须登记 (两边集合要一致)");
            let line = src
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("{name}()")))
                .unwrap_or_else(|| panic!("找不到 {name} 的登记行"));
            assert!(line.contains("DESKTOP_ONLY") && line.contains("Err::<"), "{name} 不是拒绝桩: {line}");
            assert!(!line.contains("commands::tui::"), "{name} 调到了真实实现: {line}");
        }
    }

    /// 插件的下载 / 安装 / 卸载会改宿主机文件 (app_data_dir/plugins), 网页 / TUI 通道必须是拒绝桩。
    #[test]
    fn host_mutating_plugin_commands_are_refusal_stubs_here() {
        let src = include_str!("api.rs");
        for name in [
            "stage_plugin_from_github",
            "stage_plugin_from_dir",
            "install_staged_plugin",
            "discard_staged_plugin",
            "uninstall_plugin",
            "fetch_community_index",
            "enable_plugin",
            "test_notifier_plugin",
            "test_search_plugin",
            "test_desktop_notification",
            "reorder_plugins",
        ] {
            assert!(REGISTERED.contains(&name), "{name} 必须登记 (两边集合要一致)");
            let line = src
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("{name}(")))
                .unwrap_or_else(|| panic!("找不到 {name} 的登记行"));
            assert!(line.contains("DESKTOP_ONLY") && line.contains("Err::<"), "{name} 不是拒绝桩: {line}");
            assert!(!line.contains("commands::plugins::"), "{name} 调到了真实实现: {line}");
        }
    }

    /// 带密钥导出会把全部 API Key 写进文件; 网页界面从设计上读不到任何 Key, 这个口子不能开。
    #[test]
    fn secret_export_is_a_refusal_stub_here() {
        let src = include_str!("api.rs");
        assert!(REGISTERED.contains(&"export_config"), "export_config 必须登记 (两边集合要一致)");
        let line = src
            .lines()
            .find(|l| l.trim_start().starts_with("export_config()"))
            .expect("找不到 export_config 的登记行");
        assert!(line.contains("DESKTOP_ONLY") && line.contains("Err::<"), "export_config 不是拒绝桩: {line}");
        assert!(!line.contains("commands::backup::"), "export_config 调到了真实实现: {line}");
    }

    #[test]
    fn registered_matches_generate_handler() {
        let lib_rs = include_str!("../../lib.rs");
        let start_marker = "generate_handler![";
        let start = lib_rs
            .find(start_marker)
            .expect("lib.rs 里找不到 generate_handler![")
            + start_marker.len();
        let rel_end = lib_rs[start..]
            .find(']')
            .expect("找不到 generate_handler! 的收尾 ]");
        let block = &lib_rs[start..start + rel_end];

        let from_lib_rs: BTreeSet<&str> = block
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|path| path.split("::").last().unwrap().trim())
            .collect();

        let from_registered: BTreeSet<&str> = REGISTERED.iter().copied().collect();

        let missing_in_registered: Vec<_> =
            from_lib_rs.difference(&from_registered).collect();
        let missing_in_lib_rs: Vec<_> = from_registered.difference(&from_lib_rs).collect();

        assert!(
            missing_in_registered.is_empty() && missing_in_lib_rs.is_empty(),
            "generate_handler! 与 web_commands! REGISTERED 不一致: \
             只在 lib.rs 里的 = {missing_in_registered:?}, 只在 REGISTERED 里的 = {missing_in_lib_rs:?}"
        );
    }

    #[test]
    fn registered_has_no_duplicates_and_covers_known_names() {
        let mut names: Vec<&str> = REGISTERED.to_vec();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "web_commands! 有重复条目");
        for must in [
            "list_providers",
            "update_subscription_key",
            "factory_reset",
            "relaunch_app",
            "download_install_update",
            "export_requests_csv_text",
            "tls_get_ca_zip_bytes",
            "list_lan_addresses",
        ] {
            assert!(names.contains(&must), "{must} 未登记");
        }
    }

    #[test]
    fn status_mapping() {
        assert_eq!(status_for(&AppError::SubscriptionNotFound("x".into())), StatusCode::NOT_FOUND);
        assert_eq!(status_for(&AppError::ProviderNotFound("x".into())), StatusCode::NOT_FOUND);
        assert_eq!(status_for(&AppError::BadRequest("x".into())), StatusCode::BAD_REQUEST);
        assert_eq!(status_for(&AppError::BadGateway("x".into())), StatusCode::BAD_GATEWAY);
        assert_eq!(status_for(&AppError::Internal("x".into())), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn camel_case_args_deserialize() {
        // 与 update_subscription_key(id, new_key) 的 Args 同构; 锁 camelCase 对齐
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Args {
            id: String,
            new_key: String,
        }
        let a: Args = serde_json::from_value(json!({"id": "s1", "newKey": "k"})).unwrap();
        assert_eq!(a.id, "s1");
        assert_eq!(a.new_key, "k");
        assert!(serde_json::from_value::<Args>(json!({"id": "s1", "new_key": "k"})).is_err());
    }

    #[test]
    fn parse_body_empty_is_object() {
        assert_eq!(parse_body(&Bytes::new()).unwrap(), json!({}));
        assert_eq!(parse_body(&Bytes::from_static(b"{\"a\":1}")).unwrap(), json!({"a": 1}));
        assert!(parse_body(&Bytes::from_static(b"not json")).is_err());
        assert!(parse_body(&Bytes::from_static(b"[1]")).is_err(), "args 必须是对象");
    }
}
