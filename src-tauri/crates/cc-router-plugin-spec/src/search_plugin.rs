//! 联网搜索插件 (`type: "search"`) 的格式与校验。设计: docs/superpowers/specs/2026-11-28-search-plugins-design.md §4。
//!
//! 插件接管 Claude Code 的 WebSearch 子请求 (`tools` 里只有一个 `web_search_*` 服务端工具), 两种做法:
//! - `api`: cc-router 调厂商的独立搜索 HTTP 接口, 再合成 Anthropic 响应;
//! - `model`: 把请求原样透传给用户选定的订阅 (上游自己在服务端搜索), 只改写 model / thinking。
//!
//! 安全边界: Key 只来自用户选的**订阅** (`type: "subscription"` 参数), 不允许插件自带密钥参数;
//! `api` 做法的 URL 必须是字面量 `https://`, 运行时还要求 URL 的 host 等于该订阅自己的 base_url host
//! (主 crate 检查), 所以订阅的 Key 只会发往它自己厂商的域名。

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::balance_json::{self, Seg};
use crate::check::{Issue, IssueCode};
use crate::notifier_plugin::parse_url_scheme_host;

pub const SEARCH_API: u64 = 1;

const MAX_PARAMS: usize = 12;
const MAX_BODY_FIELDS: usize = 16;
const MAX_ENDPOINTS: usize = 16;
pub const MAX_RESULTS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SearchParamKind {
    String,
    Number {
        #[serde(skip_serializing_if = "Option::is_none")]
        min: Option<i64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max: Option<i64>,
    },
    Bool,
    Enum {
        values: Vec<String>,
        /// 每个取值的上屏文字 (原样保留, 由界面本地化); 缺省时界面显示取值本身
        #[serde(skip_serializing_if = "Option::is_none")]
        value_labels: Option<Value>,
    },
    /// 用户选一条订阅 (值是订阅 id)。`providers` 为空 = 任意透传订阅。
    Subscription {
        #[serde(skip_serializing_if = "Vec::is_empty")]
        providers: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchParamDecl {
    pub id: String,
    #[serde(flatten)]
    pub kind: SearchParamKind,
    pub label: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

impl Eq for SearchParamDecl {}

/// 请求体里一个字段的取值来源。
#[derive(Debug, Clone, PartialEq)]
pub enum BodySource {
    /// 搜索词
    Query,
    /// 用户原问题 (拿不到时整个字段省略)
    Question,
    /// 已声明参数的值
    Param(String),
    /// 字面量
    Literal(Value),
}

#[derive(Debug, Clone, PartialEq)]
pub struct BodyField {
    pub source: BodySource,
    /// 字符串值按 Unicode 字符截断
    pub max_chars: Option<usize>,
    /// 值缺失时省略这个字段 (否则整次搜索失败)
    pub optional: bool,
}

/// 工具定义里的 `allowed_domains` 怎么传给上游。`blocked_domains` 一律由 cc-router 事后过滤。
#[derive(Debug, Clone, PartialEq)]
pub enum DomainFilter {
    /// 作为数组字段传 (最多 `max` 个, 多余的丢弃)
    Param { field: String, max: usize },
    /// 拼进搜索词, `template` 里的 `{domain}` 换成域名, 多个之间用空格
    QueryOperator { template: String },
}

/// 结果里某个文本的取法: 若干备选, 依次取第一个非空的。
#[derive(Debug, Clone, PartialEq)]
pub enum TextPick {
    Path(Vec<Seg>),
    /// 把数组 `array` 里每一项的 `item` 字段拼起来 (换行分隔), 截到 `max_chars`
    Join { array: Vec<Seg>, item: Vec<Seg>, max_chars: usize },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResponseSpec {
    pub results: Vec<Seg>,
    pub title: Vec<Seg>,
    pub url: Vec<Seg>,
    pub content: Vec<TextPick>,
    pub page_age: Option<Vec<Seg>>,
    /// 按这个数字字段从大到小排序
    pub sort_desc: Option<Vec<Seg>>,
    /// 这些状态码当作「没有结果」
    pub empty_on_status: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ApiBackend {
    /// `subscription` 参数 id
    pub key: String,
    /// 厂商 id → 端点 id → 搜索接口 URL (字面量 https)
    pub endpoints: BTreeMap<String, BTreeMap<String, String>>,
    pub auth_header: String,
    /// 含 `{api_key}` 的模板
    pub auth_format: String,
    pub body: Vec<(String, BodyField)>,
    pub domain_filter: Option<DomainFilter>,
    pub response: ResponseSpec,
}

impl ApiBackend {
    pub fn url_for(&self, provider_id: &str, endpoint_id: &str) -> Option<&str> {
        self.endpoints.get(provider_id)?.get(endpoint_id).map(String::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelBackend {
    /// `subscription` 参数 id
    pub key: String,
    /// `string` 参数 id: 发给上游的模型名
    pub model: String,
    /// `bool` 参数 id: 是否保留思考 (假 = 写 `thinking: disabled`); 缺省 = 不动
    pub thinking: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    Api,
    Model,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Model => "model",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchPlugin {
    pub params: Vec<SearchParamDecl>,
    pub api: Option<ApiBackend>,
    pub model: Option<ModelBackend>,
    /// 两种做法都声明时, 由这个 enum 参数 (取值恰为 api / model) 选
    pub mode_param: Option<String>,
}

impl SearchPlugin {
    /// 按用户参数决定本次用哪种做法。
    pub fn backend(&self, params: &Map<String, Value>) -> BackendKind {
        match (&self.api, &self.model, &self.mode_param) {
            (Some(_), Some(_), Some(p)) if params.get(p).and_then(Value::as_str) == Some("model") => BackendKind::Model,
            (Some(_), _, _) => BackendKind::Api,
            _ => BackendKind::Model,
        }
    }

    pub fn param(&self, id: &str) -> Option<&SearchParamDecl> {
        self.params.iter().find(|p| p.id == id)
    }

    /// Key 来源参数 (两种做法共用同一个, 校验保证)。
    pub fn key_param(&self) -> &str {
        self.api.as_ref().map(|a| a.key.as_str()).or(self.model.as_ref().map(|m| m.key.as_str())).unwrap_or("")
    }
}

/// 能力摘要: 会连哪些域名 (`api` 做法)、支持哪些做法、Key 可以来自哪些厂商 (空 = 任意透传订阅)。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchCapabilities {
    pub hosts: Vec<String>,
    pub backends: Vec<BackendKind>,
    pub key_providers: Vec<String>,
    pub params: Vec<SearchParamDecl>,
}

fn is_ident(s: &str) -> bool {
    !s.is_empty() && s.len() <= 40 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn is_provider_id(s: &str) -> bool {
    let plain = |x: &str| !x.is_empty() && x.len() <= 64 && x.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    match s.strip_prefix("plugin:") {
        Some(rest) => plain(rest),
        None => plain(s),
    }
}

pub fn check_search_param_value(kind: &SearchParamKind, v: &Value) -> Result<(), String> {
    match kind {
        SearchParamKind::String => {
            if v.as_str().is_some_and(|s| !s.trim().is_empty() && s.len() <= 200) {
                Ok(())
            } else {
                Err("non-empty string (max 200)".into())
            }
        }
        SearchParamKind::Number { min, max } => {
            let Some(n) = v.as_f64().filter(|n| n.is_finite() && n.fract() == 0.0) else {
                return Err("integer".into());
            };
            let n = n as i64;
            if min.is_some_and(|m| n < m) || max.is_some_and(|m| n > m) {
                return Err(format!("integer in {}..={}", min.map(|m| m.to_string()).unwrap_or_default(), max.map(|m| m.to_string()).unwrap_or_default()));
            }
            Ok(())
        }
        SearchParamKind::Bool => {
            if v.is_boolean() {
                Ok(())
            } else {
                Err("bool".into())
            }
        }
        SearchParamKind::Enum { values, .. } => {
            if v.as_str().is_some_and(|s| values.iter().any(|x| x == s)) {
                Ok(())
            } else {
                Err(values.join(" / "))
            }
        }
        SearchParamKind::Subscription { .. } => {
            // 订阅是否存在、厂商是否符合由主 crate 在保存 / 运行时查; 这里只看形状
            if v.as_str().is_some_and(|s| s.len() == 36 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')) {
                Ok(())
            } else {
                Err("subscription id".into())
            }
        }
    }
}

/// 用户参数 + 默认值 → 运行用的参数表。必填参数缺失或类型不对 → 问题列表。
pub fn resolve_search_params(decls: &[SearchParamDecl], user: &Map<String, Value>) -> Result<Map<String, Value>, Vec<Issue>> {
    let mut out = Map::new();
    let mut issues = Vec::new();
    for d in decls {
        match user.get(&d.id).filter(|v| !v.is_null()).or(d.default.as_ref()) {
            Some(v) => match check_search_param_value(&d.kind, v) {
                Ok(()) => {
                    out.insert(d.id.clone(), v.clone());
                }
                Err(e) => issues.push(Issue::new(d.id.clone(), IssueCode::InvalidValue).detail(e)),
            },
            None if d.optional => {}
            None => issues.push(Issue::new(d.id.clone(), IssueCode::Missing)),
        }
    }
    if issues.is_empty() {
        Ok(out)
    } else {
        Err(issues)
    }
}

fn path(at: &str, v: Option<&Value>, issues: &mut Vec<Issue>) -> Option<Vec<Seg>> {
    match v.and_then(Value::as_str) {
        Some(s) => match balance_json::parse_path(s) {
            Ok(p) => Some(p),
            Err(e) => {
                issues.push(Issue::new(at, IssueCode::InvalidValue).detail(e));
                None
            }
        },
        None => {
            issues.push(Issue::new(at, IssueCode::Missing).detail("JSON path like $.a.b"));
            None
        }
    }
}

pub fn parse(entry: &str) -> Result<(SearchPlugin, SearchCapabilities), Vec<Issue>> {
    let v: Value = serde_json::from_str(entry)
        .map_err(|e| vec![Issue::new("", IssueCode::InvalidValue).detail(format!("not valid JSON: {e}"))])?;
    let Some(obj) = v.as_object() else {
        return Err(vec![Issue::new("", IssueCode::InvalidType).detail("top level must be an object")]);
    };
    let mut issues = Vec::new();
    for k in obj.keys() {
        if !matches!(k.as_str(), "searchApi" | "params" | "backends" | "mode") {
            issues.push(Issue::new(k.clone(), IssueCode::UnknownKey));
        }
    }
    match obj.get("searchApi").and_then(Value::as_u64) {
        Some(SEARCH_API) => {}
        Some(n) if n > SEARCH_API => issues.push(Issue::new("searchApi", IssueCode::NeedsNewerApp).detail(n.to_string())),
        Some(_) => issues.push(Issue::new("searchApi", IssueCode::UnsupportedVersion)),
        None => issues.push(Issue::new("searchApi", IssueCode::Missing)),
    }
    let params = parse_params(obj.get("params"), &mut issues);

    let Some(backends) = obj.get("backends").and_then(Value::as_object) else {
        issues.push(Issue::new("backends", IssueCode::Missing).detail("object with api and/or model"));
        return Err(issues);
    };
    for k in backends.keys() {
        if !matches!(k.as_str(), "api" | "model") {
            issues.push(Issue::new(format!("backends.{k}"), IssueCode::UnknownKey).detail("api / model"));
        }
    }
    let api = backends.get("api").and_then(|b| parse_api(b, &params, &mut issues));
    let model = backends.get("model").and_then(|b| parse_model(b, &params, &mut issues));
    if backends.get("api").is_none() && backends.get("model").is_none() {
        issues.push(Issue::new("backends", IssueCode::Missing).detail("api and/or model"));
    }
    if let (Some(a), Some(m)) = (&api, &model) {
        if a.key != m.key {
            issues.push(Issue::new("backends.model.key", IssueCode::InvalidValue).detail("both backends must use the same subscription param"));
        }
    }

    let both = backends.contains_key("api") && backends.contains_key("model");
    let mode_param = match (obj.get("mode"), both) {
        (Some(Value::String(pid)), true) => match params.iter().find(|p| p.id == *pid) {
            Some(SearchParamDecl { kind: SearchParamKind::Enum { values, .. }, .. })
                if values.len() == 2 && values.iter().any(|v| v == "api") && values.iter().any(|v| v == "model") =>
            {
                Some(pid.clone())
            }
            _ => {
                issues.push(Issue::new("mode", IssueCode::InvalidValue).detail("enum param with values [api, model]"));
                None
            }
        },
        (None, true) => {
            issues.push(Issue::new("mode", IssueCode::Missing).detail("required when both backends are declared"));
            None
        }
        (Some(_), true) => {
            issues.push(Issue::new("mode", IssueCode::InvalidType).detail("param id string"));
            None
        }
        (Some(_), false) => {
            issues.push(Issue::new("mode", IssueCode::InvalidValue).detail("only allowed when both backends are declared"));
            None
        }
        (None, false) => None,
    };

    // 每个参数都要被用到 (防止插件要用户填没用的值)
    let mut used: Vec<&str> = Vec::new();
    if let Some(a) = &api {
        used.push(&a.key);
        for (_, f) in &a.body {
            if let BodySource::Param(p) = &f.source {
                used.push(p);
            }
        }
    }
    if let Some(m) = &model {
        used.push(&m.key);
        used.push(&m.model);
        if let Some(t) = &m.thinking {
            used.push(t);
        }
    }
    if let Some(p) = &mode_param {
        used.push(p);
    }
    for p in &params {
        if !used.contains(&p.id.as_str()) {
            issues.push(Issue::new(format!("params.{}", p.id), IssueCode::InvalidValue).detail("declared but not used"));
        }
    }

    if !issues.is_empty() {
        return Err(issues);
    }

    let mut hosts: Vec<String> = Vec::new();
    if let Some(a) = &api {
        for urls in a.endpoints.values() {
            for u in urls.values() {
                if let Some((_, h)) = parse_url_scheme_host(u) {
                    hosts.push(h);
                }
            }
        }
    }
    hosts.sort();
    hosts.dedup();
    let mut backends_out = Vec::new();
    if api.is_some() {
        backends_out.push(BackendKind::Api);
    }
    if model.is_some() {
        backends_out.push(BackendKind::Model);
    }
    let plugin = SearchPlugin { params: params.clone(), api, model, mode_param };
    let key_providers = match plugin.param(plugin.key_param()).map(|p| &p.kind) {
        Some(SearchParamKind::Subscription { providers }) => providers.clone(),
        _ => Vec::new(),
    };
    let caps = SearchCapabilities { hosts, backends: backends_out, key_providers, params };
    Ok((plugin, caps))
}

fn parse_params(v: Option<&Value>, issues: &mut Vec<Issue>) -> Vec<SearchParamDecl> {
    let Some(v) = v else { return Vec::new() };
    let Some(arr) = v.as_array() else {
        issues.push(Issue::new("params", IssueCode::InvalidType).detail("array"));
        return Vec::new();
    };
    if arr.len() > MAX_PARAMS {
        issues.push(Issue::new("params", IssueCode::TooMany).detail(format!("max {MAX_PARAMS}")));
        return Vec::new();
    }
    let mut out: Vec<SearchParamDecl> = Vec::new();
    for (i, p) in arr.iter().enumerate() {
        let at = |k: &str| format!("params[{i}].{k}");
        let Some(o) = p.as_object() else {
            issues.push(Issue::new(format!("params[{i}]"), IssueCode::InvalidType));
            continue;
        };
        let id = o.get("id").and_then(Value::as_str).unwrap_or("");
        if !is_ident(id) {
            issues.push(Issue::new(at("id"), IssueCode::InvalidValue).detail("[a-z0-9_-]{1,40}"));
            continue;
        }
        if out.iter().any(|d| d.id == id) {
            issues.push(Issue::new(at("id"), IssueCode::Duplicate).detail(id.to_string()));
            continue;
        }
        let int = |k: &str| o.get(k).and_then(Value::as_i64);
        let kind = match o.get("type").and_then(Value::as_str) {
            Some("string") => SearchParamKind::String,
            Some("number") => SearchParamKind::Number { min: int("min"), max: int("max") },
            Some("bool") => SearchParamKind::Bool,
            Some("enum") => {
                let values: Vec<String> = o
                    .get("values")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                if values.is_empty() || values.len() > 20 {
                    issues.push(Issue::new(at("values"), IssueCode::InvalidValue).detail("1..20 strings"));
                    continue;
                }
                let value_labels = match o.get("value_labels") {
                    None => None,
                    Some(Value::Object(m)) if m.keys().all(|k| values.contains(k)) => Some(Value::Object(m.clone())),
                    Some(_) => {
                        issues.push(Issue::new(at("value_labels"), IssueCode::InvalidValue).detail("object keyed by values"));
                        continue;
                    }
                };
                SearchParamKind::Enum { values, value_labels }
            }
            Some("subscription") => {
                let providers: Vec<String> = match o.get("providers") {
                    None => Vec::new(),
                    Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
                    Some(_) => {
                        issues.push(Issue::new(at("providers"), IssueCode::InvalidType).detail("array of provider ids"));
                        continue;
                    }
                };
                if providers.iter().any(|p| !is_provider_id(p)) {
                    issues.push(Issue::new(at("providers"), IssueCode::InvalidValue).detail("provider ids"));
                    continue;
                }
                SearchParamKind::Subscription { providers }
            }
            _ => {
                issues.push(Issue::new(at("type"), IssueCode::InvalidValue).detail("string / number / bool / enum / subscription"));
                continue;
            }
        };
        let label = match o.get("label") {
            Some(l @ Value::String(s)) if !s.is_empty() => l.clone(),
            Some(l @ Value::Object(m)) if !m.is_empty() && m.values().all(Value::is_string) => l.clone(),
            _ => {
                issues.push(Issue::new(at("label"), IssueCode::Missing));
                continue;
            }
        };
        let optional = o.get("optional").and_then(Value::as_bool).unwrap_or(false);
        let default = o.get("default").cloned();
        if let Some(d) = &default {
            if matches!(kind, SearchParamKind::Subscription { .. }) {
                issues.push(Issue::new(at("default"), IssueCode::InvalidValue).detail("subscription params cannot have a default"));
                continue;
            }
            if let Err(e) = check_search_param_value(&kind, d) {
                issues.push(Issue::new(at("default"), IssueCode::InvalidValue).detail(e));
                continue;
            }
        }
        out.push(SearchParamDecl { id: id.to_string(), kind, label, default, optional });
    }
    out
}

fn key_param(at: &str, v: Option<&Value>, params: &[SearchParamDecl], issues: &mut Vec<Issue>) -> Option<String> {
    let id = v.and_then(Value::as_str);
    match id.and_then(|id| params.iter().find(|p| p.id == id)) {
        Some(p) if matches!(p.kind, SearchParamKind::Subscription { .. }) && !p.optional => Some(p.id.clone()),
        _ => {
            issues.push(Issue::new(at, IssueCode::InvalidValue).detail("id of a required subscription param"));
            None
        }
    }
}

fn parse_api(v: &Value, params: &[SearchParamDecl], issues: &mut Vec<Issue>) -> Option<ApiBackend> {
    let Some(o) = v.as_object() else {
        issues.push(Issue::new("backends.api", IssueCode::InvalidType));
        return None;
    };
    for k in o.keys() {
        if !matches!(k.as_str(), "key" | "endpoints" | "auth" | "body" | "domain_filter" | "response") {
            issues.push(Issue::new(format!("backends.api.{k}"), IssueCode::UnknownKey));
        }
    }
    let key = key_param("backends.api.key", o.get("key"), params, issues);

    // endpoints: { provider: { endpoint: url } }
    let mut endpoints: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut n = 0;
    match o.get("endpoints").and_then(Value::as_object) {
        Some(m) if !m.is_empty() => {
            for (prov, eps) in m {
                let at = format!("backends.api.endpoints.{prov}");
                if !is_provider_id(prov) {
                    issues.push(Issue::new(&at, IssueCode::InvalidValue).detail("provider id"));
                    continue;
                }
                let Some(eps) = eps.as_object().filter(|e| !e.is_empty()) else {
                    issues.push(Issue::new(&at, IssueCode::InvalidType).detail("{ endpoint_id: url }"));
                    continue;
                };
                let mut inner = BTreeMap::new();
                for (ep, url) in eps {
                    n += 1;
                    let at = format!("{at}.{ep}");
                    let Some(url) = url.as_str() else {
                        issues.push(Issue::new(&at, IssueCode::InvalidType).detail("URL string"));
                        continue;
                    };
                    if url.contains('{') || url.contains('}') {
                        issues.push(Issue::new(&at, IssueCode::HostPlaceholder).detail("no placeholders in search URLs"));
                        continue;
                    }
                    match parse_url_scheme_host(url) {
                        Some(("https", _)) => {
                            inner.insert(ep.clone(), url.to_string());
                        }
                        Some(_) => issues.push(Issue::new(&at, IssueCode::InsecureUrl).detail("https:// only")),
                        None => issues.push(Issue::new(&at, IssueCode::InvalidValue).detail("not a valid URL")),
                    }
                }
                endpoints.insert(prov.clone(), inner);
            }
        }
        _ => issues.push(Issue::new("backends.api.endpoints", IssueCode::Missing).detail("{ provider: { endpoint: url } }")),
    }
    if n > MAX_ENDPOINTS {
        issues.push(Issue::new("backends.api.endpoints", IssueCode::TooMany).detail(format!("max {MAX_ENDPOINTS}")));
    }
    // 端点表里的厂商必须在 Key 参数允许的厂商之内
    if let Some(SearchParamKind::Subscription { providers }) = key.as_deref().and_then(|k| params.iter().find(|p| p.id == k)).map(|p| &p.kind) {
        for prov in endpoints.keys() {
            if !providers.is_empty() && !providers.contains(prov) {
                issues.push(Issue::new(format!("backends.api.endpoints.{prov}"), IssueCode::InvalidValue).detail("provider not allowed by the key param"));
            }
        }
        if providers.is_empty() {
            issues.push(Issue::new("backends.api.key", IssueCode::InvalidValue).detail("the key param of an api backend must list providers"));
        }
    }

    // auth
    let (auth_header, auth_format) = match o.get("auth").and_then(Value::as_object) {
        Some(a) => {
            let header = a.get("header").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            let format = a.get("format").and_then(Value::as_str).unwrap_or("").to_string();
            if header.is_empty() || header.len() > 64 || !header.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                issues.push(Issue::new("backends.api.auth.header", IssueCode::InvalidValue).detail("header name"));
            }
            if format.matches("{api_key}").count() != 1 || format.len() > 100 || format.contains(['\r', '\n']) {
                issues.push(Issue::new("backends.api.auth.format", IssueCode::InvalidValue).detail("must contain {api_key} once"));
            }
            (header, format)
        }
        None => ("authorization".to_string(), "Bearer {api_key}".to_string()),
    };

    // body
    let mut body = Vec::new();
    let mut has_query = false;
    match o.get("body").and_then(Value::as_object) {
        Some(m) if !m.is_empty() && m.len() <= MAX_BODY_FIELDS => {
            for (field, spec) in m {
                let at = format!("backends.api.body.{field}");
                let Some(s) = spec.as_object() else {
                    issues.push(Issue::new(&at, IssueCode::InvalidType).detail("{ from | value, max_chars?, optional? }"));
                    continue;
                };
                let source = match (s.get("from").and_then(Value::as_str), s.get("value")) {
                    (Some("query"), None) => {
                        has_query = true;
                        BodySource::Query
                    }
                    (Some("question"), None) => BodySource::Question,
                    (Some(f), None) if f.starts_with("params.") => {
                        let pid = &f["params.".len()..];
                        match params.iter().find(|p| p.id == pid) {
                            Some(p) if !matches!(p.kind, SearchParamKind::Subscription { .. }) => BodySource::Param(pid.to_string()),
                            _ => {
                                issues.push(Issue::new(&at, IssueCode::InvalidValue).detail(format!("unknown or unusable param {pid}")));
                                continue;
                            }
                        }
                    }
                    (None, Some(lit)) if !lit.is_null() => BodySource::Literal(lit.clone()),
                    _ => {
                        issues.push(Issue::new(&at, IssueCode::InvalidValue).detail("from: query / question / params.<id>, or value"));
                        continue;
                    }
                };
                let max_chars = match s.get("max_chars") {
                    None => None,
                    Some(n) => match n.as_u64() {
                        Some(n) if (1..=4096).contains(&n) => Some(n as usize),
                        _ => {
                            issues.push(Issue::new(format!("{at}.max_chars"), IssueCode::InvalidValue).detail("1..4096"));
                            continue;
                        }
                    },
                };
                let optional = s.get("optional").and_then(Value::as_bool).unwrap_or(false);
                body.push((field.clone(), BodyField { source, max_chars, optional }));
            }
        }
        _ => issues.push(Issue::new("backends.api.body", IssueCode::Missing).detail(format!("1..{MAX_BODY_FIELDS} fields"))),
    }
    if !has_query {
        issues.push(Issue::new("backends.api.body", IssueCode::Missing).detail("one field must take from: query"));
    }

    let domain_filter = match o.get("domain_filter") {
        None => None,
        Some(d) => match (d.get("mode").and_then(Value::as_str), d.as_object()) {
            (Some("param"), Some(m)) => {
                let field = m.get("field").and_then(Value::as_str).unwrap_or("").to_string();
                let max = m.get("max").and_then(Value::as_u64).unwrap_or(0) as usize;
                if field.is_empty() || !(1..=50).contains(&max) || body.iter().any(|(f, _)| *f == field) {
                    issues.push(Issue::new("backends.api.domain_filter", IssueCode::InvalidValue).detail("field (not a body field) and max 1..50"));
                    None
                } else {
                    Some(DomainFilter::Param { field, max })
                }
            }
            (Some("query_operator"), Some(m)) => {
                let template = m.get("template").and_then(Value::as_str).unwrap_or("").to_string();
                if template.matches("{domain}").count() != 1 || template.len() > 40 {
                    issues.push(Issue::new("backends.api.domain_filter.template", IssueCode::InvalidValue).detail("must contain {domain} once"));
                    None
                } else {
                    Some(DomainFilter::QueryOperator { template })
                }
            }
            _ => {
                issues.push(Issue::new("backends.api.domain_filter.mode", IssueCode::InvalidValue).detail("param / query_operator"));
                None
            }
        },
    };

    let response = parse_response(o.get("response"), issues);
    Some(ApiBackend { key: key?, endpoints, auth_header, auth_format, body, domain_filter, response: response? })
}

fn parse_response(v: Option<&Value>, issues: &mut Vec<Issue>) -> Option<ResponseSpec> {
    let Some(o) = v.and_then(Value::as_object) else {
        issues.push(Issue::new("backends.api.response", IssueCode::Missing));
        return None;
    };
    for k in o.keys() {
        if !matches!(k.as_str(), "results" | "title" | "url" | "content" | "page_age" | "sort_desc" | "empty_on_status") {
            issues.push(Issue::new(format!("backends.api.response.{k}"), IssueCode::UnknownKey));
        }
    }
    let results = path("backends.api.response.results", o.get("results"), issues);
    let title = path("backends.api.response.title", o.get("title"), issues);
    let url = path("backends.api.response.url", o.get("url"), issues);
    let page_age = o.get("page_age").and_then(|p| path("backends.api.response.page_age", Some(p), issues));
    let sort_desc = o.get("sort_desc").and_then(|p| path("backends.api.response.sort_desc", Some(p), issues));
    let mut content = Vec::new();
    let picks: Vec<&Value> = match o.get("content") {
        Some(Value::Array(a)) if !a.is_empty() && a.len() <= 4 => a.iter().collect(),
        Some(single @ (Value::String(_) | Value::Object(_))) => vec![single],
        _ => {
            issues.push(Issue::new("backends.api.response.content", IssueCode::Missing).detail("path, { join, item, max_chars } or a list of them"));
            Vec::new()
        }
    };
    for (i, p) in picks.into_iter().enumerate() {
        let at = format!("backends.api.response.content[{i}]");
        match p {
            Value::String(_) => {
                if let Some(s) = path(&at, Some(p), issues) {
                    content.push(TextPick::Path(s));
                }
            }
            Value::Object(m) => {
                let array = path(&format!("{at}.join"), m.get("join"), issues);
                let item = path(&format!("{at}.item"), m.get("item"), issues);
                let max_chars = m.get("max_chars").and_then(Value::as_u64).filter(|n| (1..=8000).contains(n));
                if max_chars.is_none() {
                    issues.push(Issue::new(format!("{at}.max_chars"), IssueCode::InvalidValue).detail("1..8000"));
                }
                if let (Some(array), Some(item), Some(max)) = (array, item, max_chars) {
                    content.push(TextPick::Join { array, item, max_chars: max as usize });
                }
            }
            _ => issues.push(Issue::new(&at, IssueCode::InvalidType)),
        }
    }
    let empty_on_status = match o.get("empty_on_status") {
        None => Vec::new(),
        Some(Value::Array(a)) => {
            let codes: Vec<u16> = a.iter().filter_map(Value::as_u64).filter(|c| (400..500).contains(c)).map(|c| c as u16).collect();
            if codes.len() != a.len() {
                issues.push(Issue::new("backends.api.response.empty_on_status", IssueCode::InvalidValue).detail("4xx status codes"));
            }
            codes
        }
        Some(_) => {
            issues.push(Issue::new("backends.api.response.empty_on_status", IssueCode::InvalidType));
            Vec::new()
        }
    };
    Some(ResponseSpec { results: results?, title: title?, url: url?, content, page_age, sort_desc, empty_on_status })
}

fn parse_model(v: &Value, params: &[SearchParamDecl], issues: &mut Vec<Issue>) -> Option<ModelBackend> {
    let Some(o) = v.as_object() else {
        issues.push(Issue::new("backends.model", IssueCode::InvalidType));
        return None;
    };
    for k in o.keys() {
        if !matches!(k.as_str(), "key" | "model" | "thinking") {
            issues.push(Issue::new(format!("backends.model.{k}"), IssueCode::UnknownKey));
        }
    }
    let key = key_param("backends.model.key", o.get("key"), params, issues);
    let model = match o.get("model").and_then(Value::as_str).and_then(|id| params.iter().find(|p| p.id == id)) {
        Some(p) if p.kind == SearchParamKind::String && !p.optional => Some(p.id.clone()),
        _ => {
            issues.push(Issue::new("backends.model.model", IssueCode::InvalidValue).detail("id of a required string param"));
            None
        }
    };
    let thinking = match o.get("thinking") {
        None => None,
        Some(v) => match v.as_str().and_then(|id| params.iter().find(|p| p.id == id)) {
            Some(p) if p.kind == SearchParamKind::Bool => Some(p.id.clone()),
            _ => {
                issues.push(Issue::new("backends.model.thinking", IssueCode::InvalidValue).detail("id of a bool param"));
                return None;
            }
        },
    };
    Some(ModelBackend { key: key?, model: model?, thinking })
}

// ---------------------------------------------------------------------------
// 运行时纯函数: 请求体组装、结果解析 (主 crate 只负责发送)
// ---------------------------------------------------------------------------

/// 一条搜索结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub content: String,
    pub page_age: Option<String>,
}

fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

/// 按 `api` 做法组装请求体。`query` 为空 → Err。
pub fn build_request_body(
    api: &ApiBackend,
    params: &Map<String, Value>,
    query: &str,
    question: Option<&str>,
    allowed_domains: &[String],
) -> Result<Value, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("empty query".into());
    }
    let mut q = query.to_string();
    let mut domain_field: Option<(String, Value)> = None;
    match &api.domain_filter {
        Some(DomainFilter::QueryOperator { template }) if !allowed_domains.is_empty() => {
            let ops: Vec<String> = allowed_domains.iter().take(5).map(|d| template.replace("{domain}", d)).collect();
            q = format!("{} {q}", ops.join(" "));
        }
        Some(DomainFilter::Param { field, max }) if !allowed_domains.is_empty() => {
            let list: Vec<Value> = allowed_domains.iter().take(*max).map(|d| Value::String(d.clone())).collect();
            domain_field = Some((field.clone(), Value::Array(list)));
        }
        _ => {}
    }
    let mut out = Map::new();
    for (field, spec) in &api.body {
        let raw: Option<Value> = match &spec.source {
            BodySource::Query => Some(Value::String(q.clone())),
            BodySource::Question => question.filter(|s| !s.trim().is_empty()).map(|s| Value::String(s.trim().to_string())),
            BodySource::Param(p) => params.get(p).cloned(),
            BodySource::Literal(v) => Some(v.clone()),
        };
        let value = match (raw, spec.max_chars) {
            (Some(Value::String(s)), Some(max)) => Some(Value::String(truncate_chars(&s, max))),
            (v, _) => v,
        };
        match value {
            Some(v) => {
                out.insert(field.clone(), v);
            }
            None if spec.optional => {}
            None => return Err(format!("missing value for body field {field}")),
        }
    }
    if let Some((f, v)) = domain_field {
        out.insert(f, v);
    }
    Ok(Value::Object(out))
}

fn as_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn pick_text(item: &Value, picks: &[TextPick]) -> String {
    for p in picks {
        let got = match p {
            TextPick::Path(segs) => balance_json::eval(item, segs).and_then(as_text),
            TextPick::Join { array, item: inner, max_chars } => balance_json::eval(item, array).and_then(Value::as_array).and_then(|arr| {
                let joined: Vec<String> = arr.iter().filter_map(|x| balance_json::eval(x, inner).and_then(as_text)).collect();
                (!joined.is_empty()).then(|| truncate_chars(&joined.join("\n"), *max_chars))
            }),
        };
        if let Some(t) = got {
            return t;
        }
    }
    String::new()
}

fn host_of(url: &str) -> Option<String> {
    parse_url_scheme_host(url).map(|(_, h)| h)
}

fn domain_matches(host: &str, domain: &str) -> bool {
    let d = domain.trim().trim_start_matches("*.").trim_start_matches('.').to_ascii_lowercase();
    !d.is_empty() && (host == d || host.ends_with(&format!(".{d}")))
}

/// 解析上游 JSON 成结果列表: 排序 → 过滤 `blocked_domains` (以及上游没照办的 `allowed_domains`) → 截到 `limit` 条。
/// 没有 http(s) URL 的结果丢弃。
pub fn parse_results(spec: &ResponseSpec, body: &Value, allowed: &[String], blocked: &[String], limit: usize) -> Vec<SearchHit> {
    let Some(arr) = balance_json::eval(body, &spec.results).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut items: Vec<&Value> = arr.iter().collect();
    if let Some(sort) = &spec.sort_desc {
        let score = |v: &Value| balance_json::eval(v, sort).and_then(balance_json::number).unwrap_or(f64::MIN);
        items.sort_by(|a, b| score(b).partial_cmp(&score(a)).unwrap_or(std::cmp::Ordering::Equal));
    }
    let mut out = Vec::new();
    for item in items {
        let Some(url) = balance_json::eval(item, &spec.url).and_then(as_text) else { continue };
        let Some(host) = host_of(&url).filter(|_| url.starts_with("https://") || url.starts_with("http://")) else { continue };
        if blocked.iter().any(|d| domain_matches(&host, d)) {
            continue;
        }
        if !allowed.is_empty() && !allowed.iter().any(|d| domain_matches(&host, d)) {
            continue;
        }
        let title = balance_json::eval(item, &spec.title).and_then(as_text).unwrap_or_else(|| host.clone());
        out.push(SearchHit {
            title: truncate_chars(&title, 300),
            url: truncate_chars(&url, 2000),
            content: truncate_chars(&pick_text(item, &spec.content), 2000),
            page_age: spec.page_age.as_ref().and_then(|p| balance_json::eval(item, p)).and_then(as_text),
        });
        if out.len() >= limit.min(MAX_RESULTS) {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn deepseek() -> Value {
        json!({
            "searchApi": 1,
            "params": [
                { "id": "key", "type": "subscription", "providers": ["deepseek"], "label": "Key" },
                { "id": "mode", "type": "enum", "values": ["api", "model"], "default": "api", "label": "Mode",
                  "value_labels": { "api": { "zh": "搜索 API" }, "model": "Model" } },
                { "id": "count", "type": "number", "min": 1, "max": 50, "default": 10, "label": "Count" },
                { "id": "model", "type": "string", "default": "deepseek-flash", "label": "Model" },
                { "id": "thinking", "type": "bool", "default": false, "label": "Thinking" }
            ],
            "mode": "mode",
            "backends": {
                "api": {
                    "key": "key",
                    "endpoints": { "deepseek": { "anthropic_endpoint": "https://api.deepseek.com/v1/tools/search" } },
                    "auth": { "header": "Authorization", "format": "Bearer {api_key}" },
                    "body": {
                        "query": { "from": "query", "max_chars": 128 },
                        "ori_question": { "from": "question", "max_chars": 128, "optional": true },
                        "count": { "from": "params.count" }
                    },
                    "domain_filter": { "mode": "query_operator", "template": "site:{domain}" },
                    "response": {
                        "results": "$.results", "title": "$.title", "url": "$.url",
                        "content": ["$.summary", "$.snippet"], "page_age": "$.date",
                        "sort_desc": "$.rerank_score", "empty_on_status": [404]
                    }
                },
                "model": { "key": "key", "model": "model", "thinking": "thinking" }
            }
        })
    }

    fn parse_v(v: &Value) -> Result<(SearchPlugin, SearchCapabilities), Vec<Issue>> {
        parse(&v.to_string())
    }

    #[test]
    fn deepseek_example_parses_with_capabilities() {
        let (p, caps) = parse_v(&deepseek()).unwrap();
        assert_eq!(caps.hosts, vec!["api.deepseek.com"]);
        assert_eq!(caps.backends, vec![BackendKind::Api, BackendKind::Model]);
        assert_eq!(caps.key_providers, vec!["deepseek"]);
        let mut params = Map::new();
        assert_eq!(p.backend(&params), BackendKind::Api);
        params.insert("mode".into(), json!("model"));
        assert_eq!(p.backend(&params), BackendKind::Model);
        assert_eq!(p.api.as_ref().unwrap().url_for("deepseek", "anthropic_endpoint"), Some("https://api.deepseek.com/v1/tools/search"));
        assert_eq!(p.api.as_ref().unwrap().auth_header, "authorization");
    }

    #[test]
    fn rejects_unsafe_or_incomplete_plugins() {
        let codes = |v: Value| parse_v(&v).unwrap_err().into_iter().map(|i| (i.path, i.code)).collect::<Vec<_>>();

        let mut v = deepseek();
        v["backends"]["api"]["endpoints"]["deepseek"]["anthropic_endpoint"] = json!("http://api.deepseek.com/search");
        assert!(codes(v).iter().any(|(_, c)| *c == IssueCode::InsecureUrl));

        let mut v = deepseek();
        v["backends"]["api"]["endpoints"]["deepseek"]["anthropic_endpoint"] = json!("https://{x}.example.com/search");
        assert!(codes(v).iter().any(|(_, c)| *c == IssueCode::HostPlaceholder));

        // 端点表里的厂商超出 Key 参数允许的范围
        let mut v = deepseek();
        v["backends"]["api"]["endpoints"]["moonshot"] = json!({ "cn_endpoint": "https://api.moonshot.cn/v1/tools/search" });
        assert!(codes(v).iter().any(|(p, _)| p == "backends.api.endpoints.moonshot"));

        // 两种做法都有却没有 mode
        let mut v = deepseek();
        v.as_object_mut().unwrap().remove("mode");
        assert!(codes(v).iter().any(|(p, c)| p == "mode" && *c == IssueCode::Missing));

        // 订阅参数不能有默认值; 不认识的顶层键; 更高的 searchApi
        let mut v = deepseek();
        v["params"][0]["default"] = json!("00000000-0000-0000-0000-000000000000");
        v["extra"] = json!(1);
        v["searchApi"] = json!(2);
        let c = codes(v);
        assert!(c.iter().any(|(p, _)| p == "params[0].default"));
        assert!(c.iter().any(|(p, c)| p == "extra" && *c == IssueCode::UnknownKey));
        assert!(c.iter().any(|(_, c)| *c == IssueCode::NeedsNewerApp));

        // 声明了没用到的参数
        let mut v = deepseek();
        v["params"].as_array_mut().unwrap().push(json!({ "id": "unused", "type": "bool", "label": "x" }));
        assert!(codes(v).iter().any(|(p, _)| p == "params.unused"));

        // 请求体里没有搜索词
        let mut v = deepseek();
        v["backends"]["api"]["body"]["query"] = json!({ "value": "fixed" });
        assert!(codes(v).iter().any(|(p, c)| p == "backends.api.body" && *c == IssueCode::Missing));

        // auth 模板必须恰好含一次 {api_key}
        let mut v = deepseek();
        v["backends"]["api"]["auth"]["format"] = json!("Bearer");
        assert!(codes(v).iter().any(|(p, _)| p == "backends.api.auth.format"));
    }

    #[test]
    fn model_only_plugin_allows_any_subscription() {
        let v = json!({
            "searchApi": 1,
            "params": [
                { "id": "key", "type": "subscription", "label": "Subscription" },
                { "id": "model", "type": "string", "label": "Model" },
                { "id": "thinking", "type": "bool", "default": false, "label": "Thinking" }
            ],
            "backends": { "model": { "key": "key", "model": "model", "thinking": "thinking" } }
        });
        let (p, caps) = parse_v(&v).unwrap();
        assert!(caps.hosts.is_empty());
        assert!(caps.key_providers.is_empty());
        assert_eq!(p.backend(&Map::new()), BackendKind::Model);
        // api 做法的 Key 参数必须限定厂商 (否则 Key 可能是任意厂商的)
        let v = json!({
            "searchApi": 1,
            "params": [{ "id": "key", "type": "subscription", "label": "k" }],
            "backends": { "api": {
                "key": "key",
                "endpoints": { "x": { "e": "https://x.example.com/s" } },
                "body": { "q": { "from": "query" } },
                "response": { "results": "$.r", "title": "$.t", "url": "$.u", "content": "$.c" }
            } }
        });
        assert!(parse_v(&v).is_err());
    }

    #[test]
    fn params_resolve_with_defaults_and_ranges() {
        let (p, _) = parse_v(&deepseek()).unwrap();
        let mut user = Map::new();
        assert!(resolve_search_params(&p.params, &user).is_err(), "订阅必填");
        user.insert("key".into(), json!("6f9619ff-8b86-d011-b42d-00c04fc964ff"));
        let r = resolve_search_params(&p.params, &user).unwrap();
        assert_eq!(r["count"], json!(10));
        assert_eq!(r["mode"], json!("api"));
        user.insert("count".into(), json!(99));
        assert!(resolve_search_params(&p.params, &user).is_err());
    }

    #[test]
    fn builds_body_with_truncation_and_domain_operators() {
        let (p, _) = parse_v(&deepseek()).unwrap();
        let api = p.api.unwrap();
        let mut params = Map::new();
        params.insert("count".into(), json!(5));
        let long: String = "搜".repeat(200);
        let b = build_request_body(&api, &params, &long, None, &[]).unwrap();
        assert_eq!(b["query"].as_str().unwrap().chars().count(), 128);
        assert!(b.get("ori_question").is_none(), "原问题拿不到时省略");
        assert_eq!(b["count"], json!(5));
        let b = build_request_body(&api, &params, "rust", Some("when is rust 2"), &["github.com".into()]).unwrap();
        assert_eq!(b["query"], json!("site:github.com rust"));
        assert_eq!(b["ori_question"], json!("when is rust 2"));
        assert!(build_request_body(&api, &params, "  ", None, &[]).is_err());

        let api_param = ApiBackend {
            domain_filter: Some(DomainFilter::Param { field: "sites".into(), max: 2 }),
            ..api
        };
        let b = build_request_body(&api_param, &params, "q", None, &["a.com".into(), "b.com".into(), "c.com".into()]).unwrap();
        assert_eq!(b["sites"], json!(["a.com", "b.com"]));
    }

    #[test]
    fn parses_results_sorted_filtered_and_limited() {
        let (p, _) = parse_v(&deepseek()).unwrap();
        let spec = p.api.unwrap().response;
        let body = json!({ "results": [
            { "title": "low", "url": "https://low.example.com/a", "summary": "", "snippet": "snip", "rerank_score": 1 },
            { "title": "high", "url": "https://docs.rs/x", "summary": "sum", "date": "2025-09-18", "rerank_score": 2.5 },
            { "title": "blocked", "url": "https://sub.bad.com/x", "summary": "s", "rerank_score": 3 },
            { "title": "no url", "summary": "s", "rerank_score": 9 },
            { "title": "ftp", "url": "ftp://x.com/a", "rerank_score": 9 }
        ]});
        let hits = parse_results(&spec, &body, &[], &["bad.com".into()], 10);
        assert_eq!(hits.iter().map(|h| h.title.as_str()).collect::<Vec<_>>(), vec!["high", "low"]);
        assert_eq!(hits[0].content, "sum");
        assert_eq!(hits[0].page_age.as_deref(), Some("2025-09-18"));
        assert_eq!(hits[1].content, "snip", "summary 为空时退到 snippet");
        assert_eq!(parse_results(&spec, &body, &["docs.rs".into()], &[], 10).len(), 1);
        assert_eq!(parse_results(&spec, &body, &[], &[], 1).len(), 1);
        assert!(parse_results(&spec, &json!({}), &[], &[], 10).is_empty());
    }

    #[test]
    fn join_pick_concatenates_chunks() {
        let spec = ResponseSpec {
            results: balance_json::parse_path("$.search_results").unwrap(),
            title: balance_json::parse_path("$.title").unwrap(),
            url: balance_json::parse_path("$.url").unwrap(),
            content: vec![
                TextPick::Path(balance_json::parse_path("$.snippet").unwrap()),
                TextPick::Join {
                    array: balance_json::parse_path("$.chunks").unwrap(),
                    item: balance_json::parse_path("$.text").unwrap(),
                    max_chars: 7,
                },
            ],
            page_age: None,
            sort_desc: None,
            empty_on_status: vec![],
        };
        let body = json!({ "search_results": [{ "title": "t", "url": "https://k.com", "chunks": [{ "text": "abc" }, { "text": "defgh" }] }] });
        assert_eq!(parse_results(&spec, &body, &[], &[], 5)[0].content, "abc\ndef");
    }
}
