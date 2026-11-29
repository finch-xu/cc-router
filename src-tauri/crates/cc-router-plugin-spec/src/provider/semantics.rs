use crate::provider::model::Provider;
use crate::{SpecError, SpecResult};

/// schema 表达不了的跨字段约束。失败即该 yaml 加载失败 (load_all warn + 跳过, 单测在 CI 拦住)。
pub fn validate(p: &Provider) -> SpecResult<()> {
    use crate::provider::model::{AuthType, EndpointProtocol, SystemoneWire};
    use crate::provider::url_template::{placeholders, RESERVED_API_KEY, RESERVED_MODEL};

    let fail = |msg: String| Err(SpecError::Invalid(msg));

    // 1. declarations
    let mut ids: Vec<&str> = Vec::new();
    for param in &p.url_params {
        let ok_ident = !param.id.is_empty() && param.id.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
        if !ok_ident || param.id == RESERVED_MODEL || param.id == RESERVED_API_KEY {
            return fail(format!("url_params '{}': id 只能是小写字母与下划线, 且不能是保留字 model / api_key", param.id));
        }
        if ids.contains(&param.id.as_str()) {
            return fail(format!("url_params '{}' 重复声明", param.id));
        }
        if regex::Regex::new(&param.pattern).is_err() {
            return fail(format!("url_params '{}': pattern 不是合法正则", param.id));
        }
        ids.push(&param.id);
    }

    // 2. every placeholder is declared, or a reserved name in its allowed place
    let check = |place: &str, s: &str, allow: Option<&str>| -> SpecResult<()> {
        for name in placeholders(s) {
            if ids.contains(&name.as_str()) || allow == Some(name.as_str()) {
                continue;
            }
            return Err(SpecError::Invalid(format!("{place}: 占位符 {{{name}}} 未在 url_params 声明或不允许出现在这里")));
        }
        Ok(())
    };
    for e in &p.endpoints {
        if e.protocol == EndpointProtocol::Systemone && p.auth.auth_type != AuthType::ApiKey {
            return fail(format!("endpoint '{}': protocol systemone 只允许出现在 auth.type = api_key 的 provider 下", e.id));
        }
        if e.systemone_wire != SystemoneWire::Standard && e.protocol != EndpointProtocol::Systemone {
            return fail(format!("endpoint '{}': systemone_wire 只能用在 protocol: systemone 的端点", e.id));
        }
        check(&format!("endpoint '{}' base_url", e.id), &e.base_url, None)?;
        // Only the systemone and Gemini dispatches fill {model}; anywhere else it would be sent literally.
        let fills_model = e.protocol == EndpointProtocol::Systemone
            || matches!(p.auth.auth_type, AuthType::GeminiApiKey | AuthType::GeminiInteractionsApiKey);
        check(&format!("endpoint '{}' messages_path", e.id), &e.messages_path, fills_model.then_some(RESERVED_MODEL))?;
        for (k, v) in &e.headers {
            check(&format!("endpoint '{}' header {k}", e.id), v, Some(RESERVED_API_KEY))?;
        }
    }
    for (k, v) in &p.required_headers {
        check(&format!("required_headers {k}"), v, Some(RESERVED_API_KEY))?;
    }
    if let Some(u) = p.model_discovery.url.as_deref() {
        check("model_discovery.url", u, None)?;
    }

    // 2b. balance parser: `json` <=> rules present, and the rules are well-formed
    if let Some(b) = &p.balance_discovery {
        use crate::provider::model::{BalanceParser, JsonBalanceSpec};
        match (&b.parser, &b.json) {
            (BalanceParser::Json, None) => return fail("balance_discovery: parser json 需要 json 取值规则".into()),
            (BalanceParser::Json, Some(j)) => {
                for (name, path) in [("remaining", Some(&j.remaining)), ("used", j.used.as_ref()), ("available", j.available.as_ref())] {
                    if let Some(path) = path {
                        crate::balance_json::parse_path(path)
                            .map_err(|e| SpecError::Invalid(format!("balance_discovery.json.{name}: {e}")))?;
                    }
                }
                if j.divisor.is_some_and(|d| !(d.is_finite() && d > 0.0)) {
                    return fail("balance_discovery.json.divisor 必须是正数".into());
                }
                if !JsonBalanceSpec::UNITS.contains(&j.unit.as_str()) {
                    return fail(format!("balance_discovery.json.unit 只能是 {}", JsonBalanceSpec::UNITS.join(" / ")));
                }
            }
            (_, Some(_)) => return fail("balance_discovery.json 只能与 parser: json 一起用".into()),
            (_, None) => {}
        }
    }

    // 2c. server tools: only passthrough upstreams receive them; no duplicates
    if !p.server_tools.is_empty() && p.auth.auth_type != AuthType::ApiKey {
        return fail("server_tools 只允许出现在 auth.type = api_key 的 provider 下 (翻译类上游会丢弃服务端工具)".into());
    }
    for (i, t) in p.server_tools.iter().enumerate() {
        if p.server_tools[..i].contains(t) {
            return fail(format!("server_tools 重复声明 {t:?}"));
        }
    }

    // 3. every declared param is used by at least one endpoint
    for param in &p.url_params {
        if !p.endpoints.iter().any(|e| p.params_used(e).contains(&param.id)) {
            return fail(format!("url_params '{}' 声明了但没有任何端点用到", param.id));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::provider::model::ServerTool;
    use crate::provider::parse_builtin;

    fn yaml(auth: &str, tools: &str) -> String {
        format!(
            "id: t\ndisplay_name: T\ncompatibility: untested\nendpoints:\n  - id: e\n    label: E\n    base_url: \"https://x.example.com/anthropic\"\n    messages_path: /v1/messages\nauth:\n  type: {auth}\n  header_name: Authorization\n  header_format: bearer\n{tools}"
        )
    }

    #[test]
    fn server_tools_parse_and_default_empty() {
        let p = parse_builtin(&yaml("api_key", "server_tools: [web_search]\n")).unwrap();
        assert!(p.supports_server_tool(ServerTool::WebSearch));
        let p = parse_builtin(&yaml("api_key", "")).unwrap();
        assert!(p.server_tools.is_empty());
    }

    #[test]
    fn server_tools_reject_unknown_duplicate_and_translated() {
        let err = |auth: &str, tools: &str| parse_builtin(&yaml(auth, tools)).unwrap_err().to_string();
        assert!(err("api_key", "server_tools: [web_fetch]\n").contains("web_fetch"));
        assert!(err("api_key", "server_tools: [web_search, web_search]\n").contains("重复"));
        assert!(err("openai_responses_api_key", "server_tools: [web_search]\n").contains("api_key"));
    }
}
