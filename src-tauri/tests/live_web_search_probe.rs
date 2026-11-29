//! 上游原生执行 Claude Code 联网搜索 (`web_search_*` 服务端工具) 的真端点 live 验证, 默认全 ignored.
//!
//! 直接打厂商的 Anthropic 端点 (不经过 cc-router), 用来核实 yaml 里 `server_tools: [web_search]` 的声明。
//! 环境变量:
//!   LIVE_WEB_SEARCH_BASE   默认 https://api.deepseek.com/anthropic
//!   LIVE_WEB_SEARCH_KEY    API Key (x-api-key)
//!   LIVE_WEB_SEARCH_MODEL  默认 deepseek-flash
//!
//! 运行: cargo test --test live_web_search_probe -- --ignored --nocapture
//!
//! 2026-11-29 DeepSeek 实测: deepseek-flash / deepseek-v4-pro × 流式 / 非流式 × 思考开 / 关 全部 200,
//! 块顺序 [text?, thinking?] server_tool_use → web_search_tool_result → [thinking?] text,
//! usage.server_tool_use.web_search_requests = 1; web_search_20250305 与 20260209 都认;
//! allowed_domains / blocked_domains 被静默忽略 (与文档一致)。

use serde_json::{json, Value};

fn var(name: &str, default: Option<&str>) -> String {
    std::env::var(name)
        .ok()
        .or_else(|| default.map(str::to_string))
        .unwrap_or_else(|| panic!("需要环境变量 {name}"))
}

fn request(stream: bool, thinking: bool, tool_type: &str) -> Value {
    let thinking = if thinking {
        json!({"type": "enabled", "budget_tokens": 4000})
    } else {
        json!({"type": "disabled"})
    };
    json!({
        "model": var("LIVE_WEB_SEARCH_MODEL", Some("deepseek-flash")),
        "max_tokens": 8000,
        "stream": stream,
        "thinking": thinking,
        "system": [{"type": "text", "text": "You are an assistant for performing a web search tool use"}],
        "messages": [{"role": "user", "content": "Perform a web search for the query: Rust 1.90 release date"}],
        "tools": [{"type": tool_type, "name": "web_search", "max_uses": 8}]
    })
}

async fn send(body: &Value) -> (u16, String) {
    let resp = reqwest::Client::new()
        .post(format!("{}/v1/messages", var("LIVE_WEB_SEARCH_BASE", Some("https://api.deepseek.com/anthropic"))))
        .header("x-api-key", var("LIVE_WEB_SEARCH_KEY", None))
        .header("anthropic-version", "2023-06-01")
        .json(body)
        .send()
        .await
        .expect("请求失败");
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap_or_default())
}

/// 非流式: content 块类型序列 + usage
fn blocks_of_json(raw: &str) -> (Vec<String>, Value) {
    let v: Value = serde_json::from_str(raw).expect("响应不是 JSON");
    let types = v["content"]
        .as_array()
        .expect("缺 content")
        .iter()
        .map(|b| b["type"].as_str().unwrap_or("").to_string())
        .collect();
    (types, v["usage"].clone())
}

/// 流式: content_block_start 的块类型序列 + message_delta 的 usage; 顺带检查事件首尾
fn blocks_of_sse(raw: &str) -> (Vec<String>, Value) {
    let events: Vec<Value> = raw
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str(d.trim()).ok())
        .collect();
    assert_eq!(events.first().and_then(|e| e["type"].as_str()), Some("message_start"));
    assert_eq!(events.last().and_then(|e| e["type"].as_str()), Some("message_stop"));
    let types = events
        .iter()
        .filter(|e| e["type"] == "content_block_start")
        .map(|e| e["content_block"]["type"].as_str().unwrap_or("").to_string())
        .collect();
    let usage = events
        .iter()
        .rev()
        .find(|e| e["type"] == "message_delta")
        .map(|e| e["usage"].clone())
        .unwrap_or(Value::Null);
    (types, usage)
}

fn assert_search_shape(types: &[String], usage: &Value) {
    let pos = |t: &str| types.iter().position(|x| x == t).unwrap_or_else(|| panic!("缺 {t} 块: {types:?}"));
    let (call, result) = (pos("server_tool_use"), pos("web_search_tool_result"));
    assert!(call < result, "server_tool_use 应在结果之前: {types:?}");
    assert!(types[result..].iter().any(|t| t == "text"), "结果之后应有 text: {types:?}");
    assert!(usage["server_tool_use"]["web_search_requests"].as_u64().unwrap_or(0) >= 1, "usage 未计搜索次数: {usage}");
}

async fn probe(stream: bool, thinking: bool, tool_type: &str) {
    let (status, raw) = send(&request(stream, thinking, tool_type)).await;
    assert_eq!(status, 200, "stream={stream} thinking={thinking} {tool_type}: {raw}");
    let (types, usage) = if stream { blocks_of_sse(&raw) } else { blocks_of_json(&raw) };
    println!("stream={stream} thinking={thinking} {tool_type}: {types:?}");
    assert_search_shape(&types, &usage);
}

#[tokio::test]
#[ignore]
async fn web_search_non_streaming_thinking_off() {
    probe(false, false, "web_search_20250305").await;
}

#[tokio::test]
#[ignore]
async fn web_search_streaming_thinking_off() {
    probe(true, false, "web_search_20250305").await;
}

#[tokio::test]
#[ignore]
async fn web_search_streaming_thinking_on() {
    probe(true, true, "web_search_20250305").await;
}

#[tokio::test]
#[ignore]
async fn web_search_newer_tool_version() {
    probe(false, false, "web_search_20260209").await;
}

/// `examples/plugins/search-deepseek` 的搜索 API 做法对真实接口: 请求体按插件组装, 结果按插件映射。
/// 需要 LIVE_WEB_SEARCH_KEY (DeepSeek Key)。
#[tokio::test]
#[ignore]
async fn deepseek_search_plugin_maps_real_api() {
    use cc_router_plugin_spec::search_plugin::{build_request_body, parse, parse_results};
    let (plugin, _) = parse(include_str!("../../examples/plugins/search-deepseek/search.json")).unwrap();
    let api = plugin.api.unwrap();
    let mut params = serde_json::Map::new();
    params.insert("count".into(), json!(5));
    let body = build_request_body(&api, &params, "Rust 1.90 release date", None, &[]).unwrap();
    let url = api.url_for("deepseek", "anthropic_endpoint").unwrap();
    let resp = reqwest::Client::new()
        .post(url)
        .bearer_auth(var("LIVE_WEB_SEARCH_KEY", None))
        .json(&body)
        .send()
        .await
        .expect("请求失败");
    let status = resp.status().as_u16();
    let raw: Value = resp.json().await.unwrap_or(Value::Null);
    assert_eq!(status, 200, "{raw}");
    let hits = parse_results(&api.response, &raw, &[], &[], 5);
    for h in &hits {
        println!("{} | {} | {:?} | {}", h.title, h.url, h.page_age, h.content.chars().take(60).collect::<String>());
    }
    assert!(!hits.is_empty(), "应有结果: {raw}");
    assert!(hits.iter().all(|h| h.url.starts_with("http")));
    assert!(hits.iter().any(|h| !h.content.is_empty()), "summary / snippet 应映射到正文");

    // blocked_domains 由 cc-router 事后过滤
    let blocked = hits[0].url.split('/').nth(2).unwrap().to_string();
    let filtered = parse_results(&api.response, &raw, &[], &[blocked.clone()], 5);
    assert!(filtered.iter().all(|h| !h.url.contains(&blocked)));
}
