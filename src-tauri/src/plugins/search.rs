//! 联网搜索插件注册表: 已安装的 `type: "search"` 插件 (含停用的, 界面要列出来), 按优先级排好。
//! 设计: docs/superpowers/specs/2026-11-28-search-plugins-design.md §4。
//!
//! 每个插件对外是一个虚拟模型名 `model-<插件 id>`: 客户端直接写这个名字也会交给它;
//! 用户新建自定义虚拟模型时不能占用这些名字。

use cc_router_plugin_spec::search_plugin::{BackendKind, SearchPlugin};
use serde_json::{Map, Value};

#[derive(Debug, Clone)]
pub struct LoadedSearch {
    pub plugin_id: String,
    pub version: String,
    /// 清单原文里的 `name` / `author` (界面本地化)
    pub name: Value,
    pub author: Option<String>,
    pub enabled: bool,
    pub priority: i64,
    pub plugin: SearchPlugin,
    /// 已解析的参数; 必填参数缺失或非法时为 None (不参与接管)
    pub params: Option<Map<String, Value>>,
}

impl LoadedSearch {
    /// 对外的虚拟模型名。
    pub fn vm_name(&self) -> String {
        vm_name_of(&self.plugin_id)
    }

    /// 能接管请求: 已启用且参数齐全。
    pub fn is_active(&self) -> bool {
        self.enabled && self.params.is_some()
    }

    pub fn backend(&self) -> BackendKind {
        self.plugin.backend(self.params.as_ref().unwrap_or(&Map::new()))
    }

    pub fn param_str(&self, id: &str) -> Option<&str> {
        self.params.as_ref()?.get(id)?.as_str()
    }
}

pub fn vm_name_of(plugin_id: &str) -> String {
    format!("model-{plugin_id}")
}

#[derive(Debug, Clone, Default)]
pub struct SearchRegistry {
    plugins: Vec<LoadedSearch>,
}

impl SearchRegistry {
    pub fn new(mut plugins: Vec<LoadedSearch>) -> Self {
        plugins.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.plugin_id.cmp(&b.plugin_id)));
        Self { plugins }
    }

    pub fn all(&self) -> &[LoadedSearch] {
        &self.plugins
    }

    /// 接管搜索请求的插件: 优先级最高的可用插件。
    pub fn active(&self) -> Option<&LoadedSearch> {
        self.plugins.iter().find(|p| p.is_active())
    }

    pub fn has_active(&self) -> bool {
        self.active().is_some()
    }

    /// 按虚拟模型名找 (`model-<id>`, 也认去掉 `model-` 的写法与 `anthropic/` 之类的前缀)。
    pub fn by_vm_name(&self, requested: &str) -> Option<&LoadedSearch> {
        let bare = requested.rsplit('/').next().unwrap_or(requested);
        self.plugins.iter().find(|p| p.vm_name() == bare)
    }

    /// 被已安装搜索插件占用的虚拟模型名 (新建自定义虚拟模型时拒绝)。
    pub fn is_reserved(&self, name: &str) -> bool {
        self.plugins.iter().any(|p| p.vm_name() == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cc_router_plugin_spec::search_plugin::parse;

    fn plugin() -> SearchPlugin {
        let raw = include_str!("../../../examples/plugins/search-model/search.json");
        parse(raw).unwrap().0
    }

    fn loaded(id: &str, enabled: bool, priority: i64, params: bool) -> LoadedSearch {
        LoadedSearch {
            plugin_id: id.into(),
            version: "1.0.0".into(),
            name: Value::String(id.into()),
            author: None,
            enabled,
            priority,
            plugin: plugin(),
            params: params.then(Map::new),
        }
    }

    #[test]
    fn picks_highest_priority_usable_plugin_and_reserves_names() {
        let r = SearchRegistry::new(vec![
            loaded("search-a", true, 0, true),
            loaded("search-b", true, 10, false),
            loaded("search-c", false, 20, true),
        ]);
        assert_eq!(r.active().map(|p| p.plugin_id.as_str()), Some("search-a"), "停用与缺参的不接管");
        assert!(r.is_reserved("model-search-c"), "停用的也占名字");
        assert_eq!(r.by_vm_name("anthropic/model-search-b").map(|p| p.plugin_id.as_str()), Some("search-b"));
        assert!(r.by_vm_name("model-opus").is_none());
        assert!(!SearchRegistry::default().has_active());
    }
}
