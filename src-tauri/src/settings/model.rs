use serde::{Deserialize, Serialize};

/// 代理监听协议组合。
/// - `Http`: 仅 HTTP (默认, 与历史行为一致)
/// - `Https`: 仅 HTTPS (用 cc-router 自签 CA 签发的 leaf 证书)
/// - `Both`: HTTP 和 HTTPS 双端口同时监听, 共享同一份 AppState
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    Http,
    Https,
    Both,
}

impl Default for ProxyMode {
    fn default() -> Self {
        Self::Http
    }
}

impl ProxyMode {
    pub fn includes_http(self) -> bool {
        matches!(self, Self::Http | Self::Both)
    }
    pub fn includes_https(self) -> bool {
        matches!(self, Self::Https | Self::Both)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// HTTP 端口 (仅在 proxy_mode 包含 Http 时使用). 字段名保留 `proxy_port`
    /// 兼容老 settings.json; HTTPS 单独由 `https_port` 控制.
    #[serde(default = "default_port")]
    pub proxy_port: u16,
    /// 代理监听协议组合, 默认仅 HTTP. 切换后点「重启代理服务」生效.
    #[serde(default)]
    pub proxy_mode: ProxyMode,
    /// HTTPS 端口 (仅在 proxy_mode 包含 Https 时使用). 默认 23457.
    #[serde(default = "default_https_port")]
    pub https_port: u16,
    /// 用户配置的额外 SAN (Subject Alternative Name) 列表. 每条字符串按 IpAddr::from_str 尝试解析:
    /// 成功 = IP SAN; 失败 = DnsName SAN (rcgen 进一步校验, 不合规的静默丢弃).
    /// 内置 localhost / 127.0.0.1 / ::1 永远在 SAN 列表里, 此 vec 是追加项.
    /// 改动后需「重新生成 leaf」, HTTPS 运行中立即热替换生效.
    #[serde(default)]
    pub tls_extra_sans: Vec<String>,
    /// true: 监听 0.0.0.0（局域网可访问）；false: 监听 127.0.0.1（仅本机）。
    #[serde(default)]
    pub listen_all: bool,
    /// HTTPS 端口是否启用 HTTP/2 (通过 TLS ALPN 协商). 默认 true.
    /// true: ServerConfig.alpn_protocols = ["h2","http/1.1"], 客户端按 ALPN 协商选 h2 或 h1.
    /// false: 不设 alpn_protocols, rustls 不返 ALPN extension, 双方退回 HTTP/1.1.
    /// 切换后点「重启代理服务」生效.
    #[serde(default = "default_https_enable_h2")]
    pub https_enable_h2: bool,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default = "default_retention")]
    pub log_retention_days: u32,
    #[serde(default = "default_db_limit")]
    pub db_size_limit_mb: u32,
    /// true: 代理校验 token;false: 完全放行
    #[serde(default = "default_auth_enabled")]
    pub auth_enabled: bool,
    /// 鉴权 token 明文。空字符串表示未生成,bootstrap 时会自动生成并 save。
    /// 客户端通过 `x-api-key` 或 `Authorization: Bearer <token>` 携带。
    #[serde(default)]
    pub auth_token: String,
    /// true: 代理为响应附加 CORS 头;false: 不附加(浏览器跨域调用会被拦截)
    #[serde(default = "default_cors_enabled")]
    pub cors_enabled: bool,
    /// CORS Access-Control-Allow-Origin 值,默认 `*` 放行所有来源。
    #[serde(default = "default_cors_origin")]
    pub cors_allow_origin: String,
    /// 前端 UI 语言偏好。"system" / "zh" / "en"。默认 system,
    /// system 模式下前端用 navigator.language 决定 zh 或 en。
    #[serde(default = "default_preferred_language")]
    pub preferred_language: String,
    /// 更新源选择: None=未设置(走 tauri.conf.json 默认 GitHub),
    /// Some("international")=国际(GitHub) / Some("china")=中国大陆(阿里云 OSS)。
    /// 首次启动后前端按 navigator.language 自动写入,之后用户 Settings 切换覆盖。
    #[serde(default)]
    pub update_source: Option<String>,
    /// 调试模式: 开启后每次出站 attempt 把客户端请求体 / cc-router 出站请求体 /
    /// 上游响应体三段写入 `<app_data_dir>/debug-dumps/` 下 .txt 文件,
    /// 用于排查协议适配类问题. 默认关闭(file IO 与磁盘占用代价).
    #[serde(default)]
    pub debug_mode: bool,
    /// 请求日志是否记录三组请求头 (凭据脱敏)。默认开, 每请求读, 不需要重启。
    #[serde(default = "default_log_request_headers")]
    pub log_request_headers: bool,
    /// 入站请求体上限 (MiB)。axum 默认 2 MiB 会让 Codex 多图 base64 请求 413
    /// (issue #41), 默认 32 对齐 Anthropic /v1/messages 官方请求上限。
    /// 改动后点「重启代理服务」生效 (router 构建时读取)。
    #[serde(default = "default_max_request_body_mb")]
    pub max_request_body_mb: u32,
    /// 是否在代理端口上提供网页管理界面 (/ui). 默认关闭.
    /// 中间件每请求读取, 开关不需要重启.
    #[serde(default)]
    pub web_ui_enabled: bool,
    /// 网页界面是否要求登录 (凭代理 auth_token). 默认开.
    /// 与代理的 `auth_enabled` 互相独立. 关闭后 /ui/api/* 跳过会话校验, 登录页不再出现.
    /// 仅在 web_ui_enabled=true 时有意义.
    #[serde(default = "default_web_ui_auth_enabled")]
    pub web_ui_auth_enabled: bool,
    /// 终端界面 (cc-router-tui) 是否允许经「本机通行」接入 /ui/api. 默认关.
    /// 中间件每请求读取, 开关不需要重启. 与 web_ui_enabled 互相独立.
    #[serde(default)]
    pub tui_enabled: bool,
    /// 导出用量小票时是否播放「小票机吐纸」动画. 默认开. 纯前端偏好, 后端不读.
    #[serde(default = "default_receipt_print_animation")]
    pub receipt_print_animation: bool,
    /// 启动时及之后每 12 小时是否自动检查新版本. 默认开 (老 settings.json 缺字段也视为开, 保持升级前行为).
    /// 关闭后只在用户手动检查 (更新页按钮 / 托盘「检查更新」) 时联网. 纯前端偏好, 后端不读.
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    /// 上次关闭「更新内容」弹窗时的 app 版本 (见 release_notes)。None = 从没有此功能的老版本升级上来,
    /// 或 settings.json 解析失败被重置; 全新安装由 settings::load_or_default 初始化为当前版本, 新用户不会被弹。
    /// 刻意不进 SettingsPatch: 只由 mark_release_notes_seen 写入当前版本。
    #[serde(default)]
    pub last_seen_release_notes: Option<String>,
    /// 内置系统桌面通知总开关 (设计 §7.5)。默认关: macOS 首次发送才触发系统授权, 不在启动时打扰。
    #[serde(default)]
    pub desktop_notifications_enabled: bool,
    /// 内置系统桌面通知勾选的事件名列表 (默认只勾 subscription.auth_failed / subscription.quota_reached / proxy.stopped)。
    #[serde(default = "default_desktop_notification_events")]
    pub desktop_notification_events: Vec<String>,
    /// 每日用量汇总的本地触发时间 (`HH:MM`), 桌面通知与通知插件共用。默认 `21:00`。
    #[serde(default = "default_daily_summary_time")]
    pub daily_summary_time: String,
}

fn default_port() -> u16 {
    23456
}
fn default_https_port() -> u16 {
    23457
}
fn default_retention() -> u32 {
    // 0 = 永久保留 (cleanup.rs 跳过删除)。小票/统计的原始数据都来自 requests 表,
    // 默认不清理; 用户可在 Settings 主动选 7/30/90 天。
    0
}
fn default_db_limit() -> u32 {
    500
}
fn default_auth_enabled() -> bool {
    true
}
fn default_cors_enabled() -> bool {
    true
}
fn default_cors_origin() -> String {
    "*".to_string()
}
fn default_preferred_language() -> String {
    "system".to_string()
}
fn default_https_enable_h2() -> bool {
    true
}
fn default_log_request_headers() -> bool {
    true
}
fn default_max_request_body_mb() -> u32 {
    128
}
fn default_web_ui_auth_enabled() -> bool {
    true
}
fn default_receipt_print_animation() -> bool {
    true
}
fn default_auto_check_updates() -> bool {
    true
}
fn default_desktop_notification_events() -> Vec<String> {
    vec![
        "subscription.auth_failed".to_string(),
        "subscription.quota_reached".to_string(),
        "proxy.stopped".to_string(),
    ]
}
fn default_daily_summary_time() -> String {
    "21:00".to_string()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            proxy_port: default_port(),
            proxy_mode: ProxyMode::default(),
            https_port: default_https_port(),
            tls_extra_sans: Vec::new(),
            listen_all: false,
            https_enable_h2: default_https_enable_h2(),
            autostart: false,
            log_retention_days: default_retention(),
            db_size_limit_mb: default_db_limit(),
            auth_enabled: default_auth_enabled(),
            auth_token: String::new(),
            cors_enabled: default_cors_enabled(),
            cors_allow_origin: default_cors_origin(),
            preferred_language: default_preferred_language(),
            update_source: None,
            debug_mode: false,
            log_request_headers: default_log_request_headers(),
            max_request_body_mb: default_max_request_body_mb(),
            web_ui_enabled: false,
            web_ui_auth_enabled: default_web_ui_auth_enabled(),
            tui_enabled: false,
            receipt_print_animation: default_receipt_print_animation(),
            auto_check_updates: default_auto_check_updates(),
            last_seen_release_notes: None,
            desktop_notifications_enabled: false,
            desktop_notification_events: default_desktop_notification_events(),
            daily_summary_time: default_daily_summary_time(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SettingsPatch {
    pub proxy_port: Option<u16>,
    pub proxy_mode: Option<ProxyMode>,
    pub https_port: Option<u16>,
    pub tls_extra_sans: Option<Vec<String>>,
    pub listen_all: Option<bool>,
    pub https_enable_h2: Option<bool>,
    pub autostart: Option<bool>,
    pub log_retention_days: Option<u32>,
    pub db_size_limit_mb: Option<u32>,
    pub auth_enabled: Option<bool>,
    pub cors_enabled: Option<bool>,
    pub cors_allow_origin: Option<String>,
    pub preferred_language: Option<String>,
    pub update_source: Option<String>,
    pub debug_mode: Option<bool>,
    pub log_request_headers: Option<bool>,
    pub max_request_body_mb: Option<u32>,
    pub web_ui_enabled: Option<bool>,
    pub web_ui_auth_enabled: Option<bool>,
    pub tui_enabled: Option<bool>,
    pub receipt_print_animation: Option<bool>,
    pub auto_check_updates: Option<bool>,
    pub desktop_notifications_enabled: Option<bool>,
    pub desktop_notification_events: Option<Vec<String>>,
    pub daily_summary_time: Option<String>,
}

impl Settings {
    pub fn apply_patch(&mut self, patch: SettingsPatch) {
        if let Some(p) = patch.proxy_port {
            self.proxy_port = p;
        }
        if let Some(p) = patch.proxy_mode {
            self.proxy_mode = p;
        }
        if let Some(p) = patch.https_port {
            self.https_port = p;
        }
        if let Some(p) = patch.tls_extra_sans {
            self.tls_extra_sans = p;
        }
        if let Some(p) = patch.listen_all {
            self.listen_all = p;
        }
        if let Some(p) = patch.https_enable_h2 {
            self.https_enable_h2 = p;
        }
        if let Some(p) = patch.autostart {
            self.autostart = p;
        }
        if let Some(p) = patch.log_retention_days {
            self.log_retention_days = p;
        }
        if let Some(p) = patch.db_size_limit_mb {
            self.db_size_limit_mb = p;
        }
        if let Some(p) = patch.auth_enabled {
            self.auth_enabled = p;
        }
        if let Some(p) = patch.cors_enabled {
            self.cors_enabled = p;
        }
        if let Some(p) = patch.cors_allow_origin {
            self.cors_allow_origin = p;
        }
        if let Some(p) = patch.preferred_language {
            self.preferred_language = p;
        }
        if let Some(p) = patch.update_source {
            self.update_source = Some(p);
        }
        if let Some(p) = patch.debug_mode {
            self.debug_mode = p;
        }
        if let Some(p) = patch.log_request_headers {
            self.log_request_headers = p;
        }
        if let Some(p) = patch.max_request_body_mb {
            self.max_request_body_mb = p;
        }
        if let Some(p) = patch.web_ui_enabled {
            self.web_ui_enabled = p;
        }
        if let Some(p) = patch.web_ui_auth_enabled {
            self.web_ui_auth_enabled = p;
        }
        if let Some(p) = patch.tui_enabled {
            self.tui_enabled = p;
        }
        if let Some(p) = patch.receipt_print_animation {
            self.receipt_print_animation = p;
        }
        if let Some(p) = patch.auto_check_updates {
            self.auto_check_updates = p;
        }
        if let Some(p) = patch.desktop_notifications_enabled {
            self.desktop_notifications_enabled = p;
        }
        if let Some(p) = patch.desktop_notification_events {
            self.desktop_notification_events = p;
        }
        if let Some(p) = patch.daily_summary_time {
            self.daily_summary_time = p;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_update_source_is_none() {
        assert!(Settings::default().update_source.is_none());
    }

    #[test]
    fn default_retention_is_forever() {
        // 0 = 永久保留 (cleanup.rs 的短路分支), 是刻意的默认值
        assert_eq!(Settings::default().log_retention_days, 0);
    }

    #[test]
    fn legacy_settings_json_with_removed_hide_dock_icon_still_loads() {
        // v3.4 及更早的 settings.json 里带 hide_dock_icon; 该字段已删除
        // (macOS 现在恒为 Accessory, 见 lib.rs::run)。Settings 没有 deny_unknown_fields,
        // 反序列化必须照常成功 —— 老用户升级不能因为一个残留键就整份配置重置。
        // 下次 save 时该键会被 to_string_pretty 全量覆写掉。
        // 给这个类型加 deny_unknown_fields 会直接打破这条约定。
        let raw = r#"{
            "proxy_port": 23456,
            "listen_all": false,
            "autostart": false,
            "log_retention_days": 30,
            "db_size_limit_mb": 500,
            "auth_enabled": true,
            "auth_token": "abc",
            "cors_enabled": true,
            "cors_allow_origin": "*",
            "preferred_language": "ja",
            "hide_dock_icon": true
        }"#;
        let s: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(s.preferred_language, "ja");
        assert_eq!(s.proxy_port, 23456);
    }

    #[test]
    fn legacy_settings_json_without_update_source_deserializes_to_none() {
        // 老版本 settings.json 里没有 update_source 字段,#[serde(default)] 应该填 None
        let raw = r#"{
            "proxy_port": 23456,
            "listen_all": false,
            "autostart": false,
            "log_retention_days": 30,
            "db_size_limit_mb": 500,
            "auth_enabled": true,
            "auth_token": "abc",
            "cors_enabled": true,
            "cors_allow_origin": "*",
            "preferred_language": "system"
        }"#;
        let s: Settings = serde_json::from_str(raw).unwrap();
        assert!(s.update_source.is_none());
    }

    #[test]
    fn default_max_request_body_mb_is_128() {
        // axum 默认 2MiB 会让 Codex 多图 base64 请求 413 (issue #41); 长会话 + 多图 + 大工具
        // 结果在 32MB 也会撞上限, 2026-11 起默认放宽到 128MB (下拉框的最大档)
        assert_eq!(Settings::default().max_request_body_mb, 128);
    }

    #[test]
    fn legacy_settings_json_without_max_request_body_mb_gets_default() {
        // 老版本 settings.json 没有该字段, #[serde(default)] 填当前默认值
        let raw = r#"{ "proxy_port": 23456 }"#;
        let s: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(s.max_request_body_mb, 128);
    }

    #[test]
    fn log_request_headers_defaults_true() {
        assert!(Settings::default().log_request_headers);
        let s: Settings = serde_json::from_str(r#"{ "proxy_port": 23456 }"#).unwrap();
        assert!(s.log_request_headers);
    }

    #[test]
    fn apply_patch_sets_log_request_headers() {
        let mut s = Settings::default();
        s.apply_patch(SettingsPatch { log_request_headers: Some(false), ..Default::default() });
        assert!(!s.log_request_headers);
    }

    #[test]
    fn apply_patch_sets_max_request_body_mb() {
        let mut s = Settings::default();
        s.apply_patch(SettingsPatch {
            max_request_body_mb: Some(8),
            ..Default::default()
        });
        assert_eq!(s.max_request_body_mb, 8);
    }

    #[test]
    fn apply_patch_sets_update_source() {
        let mut s = Settings::default();
        s.apply_patch(SettingsPatch {
            update_source: Some("china".into()),
            ..Default::default()
        });
        assert_eq!(s.update_source.as_deref(), Some("china"));
    }

    #[test]
    fn apply_patch_none_does_not_clear_update_source() {
        let mut s = Settings::default();
        s.update_source = Some("china".into());
        s.apply_patch(SettingsPatch::default()); // 全 None patch
        assert_eq!(s.update_source.as_deref(), Some("china"));
    }

    #[test]
    fn default_proxy_mode_is_http() {
        let s = Settings::default();
        assert_eq!(s.proxy_mode, ProxyMode::Http);
        assert_eq!(s.https_port, 23457);
    }

    #[test]
    fn legacy_settings_json_without_proxy_mode_deserializes_to_http() {
        // 老版本 settings.json 没 proxy_mode / https_port 字段
        let raw = r#"{
            "proxy_port": 23456,
            "listen_all": false,
            "autostart": false,
            "log_retention_days": 30,
            "db_size_limit_mb": 500,
            "auth_enabled": true,
            "auth_token": "abc",
            "cors_enabled": true,
            "cors_allow_origin": "*",
            "preferred_language": "system"
        }"#;
        let s: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(s.proxy_mode, ProxyMode::Http);
        assert_eq!(s.https_port, 23457);
    }

    #[test]
    fn proxy_mode_both_string_deserializes() {
        let raw = r#"{"proxy_port":23456,"proxy_mode":"both","https_port":23457,"listen_all":false,"autostart":false,"log_retention_days":30,"db_size_limit_mb":500,"auth_enabled":true,"auth_token":"","cors_enabled":true,"cors_allow_origin":"*","preferred_language":"system"}"#;
        let s: Settings = serde_json::from_str(raw).unwrap();
        assert_eq!(s.proxy_mode, ProxyMode::Both);
        assert!(s.proxy_mode.includes_http());
        assert!(s.proxy_mode.includes_https());
    }

    #[test]
    fn apply_patch_sets_proxy_mode_and_https_port() {
        let mut s = Settings::default();
        s.apply_patch(SettingsPatch {
            proxy_mode: Some(ProxyMode::Https),
            https_port: Some(24000),
            ..Default::default()
        });
        assert_eq!(s.proxy_mode, ProxyMode::Https);
        assert_eq!(s.https_port, 24000);
        // 未传的字段保持默认
        assert_eq!(s.proxy_port, 23456);
    }

    #[test]
    fn default_tls_extra_sans_is_empty() {
        assert!(Settings::default().tls_extra_sans.is_empty());
    }

    #[test]
    fn legacy_settings_json_without_tls_extra_sans_deserializes_to_empty() {
        let raw = r#"{
            "proxy_port": 23456, "proxy_mode": "http", "https_port": 23457,
            "listen_all": false, "autostart": false,
            "log_retention_days": 30, "db_size_limit_mb": 500,
            "auth_enabled": true, "auth_token": "",
            "cors_enabled": true, "cors_allow_origin": "*",
            "preferred_language": "system"
        }"#;
        let s: Settings = serde_json::from_str(raw).unwrap();
        assert!(s.tls_extra_sans.is_empty());
    }

    #[test]
    fn apply_patch_sets_tls_extra_sans() {
        let mut s = Settings::default();
        s.apply_patch(SettingsPatch {
            tls_extra_sans: Some(vec!["192.168.1.5".to_string(), "my-laptop.local".to_string()]),
            ..Default::default()
        });
        assert_eq!(
            s.tls_extra_sans,
            vec!["192.168.1.5".to_string(), "my-laptop.local".to_string()]
        );
    }

    #[test]
    fn default_https_enable_h2_is_true() {
        assert!(Settings::default().https_enable_h2);
    }

    #[test]
    fn legacy_settings_json_without_https_enable_h2_deserializes_to_true() {
        // 老用户的 settings.json 没有 https_enable_h2 字段, serde(default) 应该填 true.
        let raw = r#"{
            "proxy_port": 23456, "proxy_mode": "http", "https_port": 23457,
            "listen_all": false, "autostart": false,
            "log_retention_days": 30, "db_size_limit_mb": 500,
            "auth_enabled": true, "auth_token": "",
            "cors_enabled": true, "cors_allow_origin": "*",
            "preferred_language": "system"
        }"#;
        let s: Settings = serde_json::from_str(raw).unwrap();
        assert!(s.https_enable_h2);
    }

    #[test]
    fn apply_patch_sets_https_enable_h2() {
        let mut s = Settings::default();
        assert!(s.https_enable_h2);
        s.apply_patch(SettingsPatch {
            https_enable_h2: Some(false),
            ..Default::default()
        });
        assert!(!s.https_enable_h2);
        // 未传时不重置
        s.apply_patch(SettingsPatch::default());
        assert!(!s.https_enable_h2);
    }

    #[test]
    fn web_ui_defaults_off_and_auth_on() {
        let s = Settings::default();
        assert!(!s.web_ui_enabled, "网页界面默认关闭");
        assert!(s.web_ui_auth_enabled, "网页登录鉴权默认开启");
    }

    #[test]
    fn legacy_settings_json_without_web_ui_fields_uses_defaults() {
        let raw = r#"{"proxy_port": 23456}"#;
        let s: Settings = serde_json::from_str(raw).unwrap();
        assert!(!s.web_ui_enabled);
        assert!(s.web_ui_auth_enabled);
    }

    #[test]
    fn patch_applies_web_ui_fields() {
        let mut s = Settings::default();
        s.apply_patch(SettingsPatch {
            web_ui_enabled: Some(true),
            web_ui_auth_enabled: Some(false),
            ..Default::default()
        });
        assert!(s.web_ui_enabled);
        assert!(!s.web_ui_auth_enabled);
    }

    #[test]
    fn tui_enabled_defaults_to_false() {
        assert!(!Settings::default().tui_enabled);
    }

    #[test]
    fn legacy_settings_json_without_tui_enabled_loads_as_false() {
        // 老版本写出的 settings.json 没有这个字段, 升级后必须能读且保持关闭
        let s: Settings = serde_json::from_str(r#"{"proxy_port": 23456}"#).unwrap();
        assert!(!s.tui_enabled);
    }

    #[test]
    fn apply_patch_sets_tui_enabled() {
        let mut s = Settings::default();
        s.apply_patch(SettingsPatch {
            tui_enabled: Some(true),
            ..SettingsPatch::default()
        });
        assert!(s.tui_enabled);
        // 不带该字段的 patch 不应把它改回去
        s.apply_patch(SettingsPatch::default());
        assert!(s.tui_enabled);
    }

    #[test]
    fn legacy_settings_json_without_receipt_print_animation_loads_as_true() {
        // 老版本 settings.json 没有这个字段, 升级后动画默认开
        let s: Settings = serde_json::from_str(r#"{"proxy_port": 23456}"#).unwrap();
        assert!(s.receipt_print_animation);
        assert!(Settings::default().receipt_print_animation);
    }

    #[test]
    fn apply_patch_sets_receipt_print_animation() {
        let mut s = Settings::default();
        s.apply_patch(SettingsPatch {
            receipt_print_animation: Some(false),
            ..SettingsPatch::default()
        });
        assert!(!s.receipt_print_animation);
        s.apply_patch(SettingsPatch::default());
        assert!(!s.receipt_print_animation);
    }

    #[test]
    fn legacy_settings_json_without_auto_check_updates_loads_as_true() {
        // 老版本 settings.json 没有这个字段, 升级后仍然启动即查 (保持原行为)
        let s: Settings = serde_json::from_str(r#"{"proxy_port": 23456}"#).unwrap();
        assert!(s.auto_check_updates);
        assert!(Settings::default().auto_check_updates);
    }

    #[test]
    fn apply_patch_sets_auto_check_updates() {
        let mut s = Settings::default();
        s.apply_patch(SettingsPatch {
            auto_check_updates: Some(false),
            ..SettingsPatch::default()
        });
        assert!(!s.auto_check_updates);
        s.apply_patch(SettingsPatch::default());
        assert!(!s.auto_check_updates);
    }
}
