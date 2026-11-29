use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub enum VirtualModelName {
    Fable,
    Opus,
    Sonnet,
    Haiku,
    Fallback,
    Jev,
    Custom(std::sync::Arc<str>),
}

impl Serialize for VirtualModelName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for VirtualModelName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::all().into_iter().find(|built_in| built_in.as_str() == name)
            .or_else(|| Self::custom(&name))
            .ok_or_else(|| serde::de::Error::custom("invalid virtual model name"))
    }
}

impl VirtualModelName {
    pub fn as_str(&self) -> &str {
        match self {
            VirtualModelName::Fable => "model-fable",
            VirtualModelName::Opus => "model-opus",
            VirtualModelName::Sonnet => "model-sonnet",
            VirtualModelName::Haiku => "model-haiku",
            VirtualModelName::Fallback => "model-fallback",
            VirtualModelName::Jev => "model-jev",
            VirtualModelName::Custom(name) => name,
        }
    }

    pub fn custom(name: &str) -> Option<Self> {
        let suffix = name.strip_prefix("model-")?;
        if name.len() > 64 || Self::all().iter().any(|built_in| built_in.as_str() == name)
            || !suffix.split('-').all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
        {
            return None;
        }
        Some(Self::Custom(name.into()))
    }

    pub fn without_prefix(name: &str) -> &str {
        let name = name.strip_prefix("anthropic/").unwrap_or(name);
        name.strip_prefix("openai/").unwrap_or(name)
    }

    pub fn is_custom(&self) -> bool {
        matches!(self, Self::Custom(_))
    }

    pub fn parse(s: &str) -> Option<Self> {
        // LiteLLM-style 厂商前缀 (issue #5): anthropic/ 用于 Anthropic 兼容入口,
        // openai/ 用于 OpenAI Responses 兼容入口 (POST /v1/responses, v2.3+).
        let s = Self::without_prefix(s);

        // 虚拟模型名: 精确映射.
        match s {
            "model-fable" => return Some(Self::Fable),
            "model-opus" => return Some(Self::Opus),
            "model-sonnet" => return Some(Self::Sonnet),
            "model-haiku" => return Some(Self::Haiku),
            "model-fallback" => return Some(Self::Fallback),
            "model-jev" => return Some(Self::Jev),
            _ => {}
        }

        // ChatGPT 四档命名模糊匹配: gpt-*-astra / gpt-*-sol / gpt-*-terra / gpt-*-luna,
        // 与 fable / opus / sonnet / haiku 一一对应, 含其他版本号与日期后缀变种
        // (gpt-6.1-sol / gpt-6-astra-20261201)。按 '-' 分段精确比对档位段, 避免
        // "gpt-6-solaris" 前缀撞名误命中。只认档位名: 版本号不是档位, 纯版本号
        // (gpt-5.5) 与 mini 后缀都不映射, 落 fallback。
        if s.starts_with("gpt-") {
            for seg in s.split('-') {
                match seg {
                    "astra" => return Some(Self::Fable),
                    "sol" => return Some(Self::Opus),
                    "terra" => return Some(Self::Sonnet),
                    "luna" => return Some(Self::Haiku),
                    _ => {}
                }
            }
        }

        // 官方 Anthropic 模型写法及其变种 (含日期后缀): 前缀匹配 (issue #22).
        // claude-opus-4-7 / claude-opus-4-7-20250606 / claude-opus-4-1-... 等都归位,
        // 不必再逐个枚举版本号. 未知厂商前缀 (如 google/claude-opus-...) 不以 claude-
        // 开头, 自动落 fallback, 保留 issue #5 的厂商路由语义.
        if s.starts_with("claude-fable") {
            Some(Self::Fable)
        } else if s.starts_with("claude-opus") {
            Some(Self::Opus)
        } else if s.starts_with("claude-sonnet") {
            Some(Self::Sonnet)
        } else if s.starts_with("claude-haiku") {
            Some(Self::Haiku)
        } else {
            None
        }
    }

    /// fallback / jev 不对应任何四槽 slot。为保持签名这里返回 sonnet, 正确的调用路径
    /// 应该先判断 `is_fallback()` / `is_jev()`。
    pub fn slot(&self) -> SubscriptionSlot {
        match self {
            VirtualModelName::Fable => SubscriptionSlot::Fable,
            VirtualModelName::Opus => SubscriptionSlot::Opus,
            VirtualModelName::Sonnet | VirtualModelName::Fallback | VirtualModelName::Jev | VirtualModelName::Custom(_) => {
                SubscriptionSlot::Sonnet
            }
            VirtualModelName::Haiku => SubscriptionSlot::Haiku,
        }
    }

    /// The subscription slot this virtual model really reads, or `None` for fallback / jev
    /// (they have no four-slot mapping). Unlike [`Self::slot`], safe for time-schedule filtering
    /// and model rewriting.
    pub fn four_slot(&self) -> Option<SubscriptionSlot> {
        match self {
            VirtualModelName::Fallback | VirtualModelName::Jev | VirtualModelName::Custom(_) => None,
            other => Some(other.slot()),
        }
    }

    pub fn is_fallback(&self) -> bool {
        matches!(self, VirtualModelName::Fallback)
    }

    pub fn is_jev(&self) -> bool {
        matches!(self, VirtualModelName::Jev)
    }

    /// 绑定隔离: model-jev 只收 systemone 订阅, 其余五个只收对话类 (messages) 订阅。
    /// 写入 (绑定命令)、导入、运行时三处都用它判断。
    pub fn accepts(&self, protocol: crate::provider::model::EndpointProtocol) -> bool {
        use crate::provider::model::EndpointProtocol;
        match protocol {
            EndpointProtocol::Systemone => self.is_jev(),
            EndpointProtocol::Messages => !self.is_jev(),
        }
    }

    /// 不能绑定时给出原因 (中文, 直接上屏)。能绑定返回 None。
    pub fn binding_rejection(
        &self,
        protocol: crate::provider::model::EndpointProtocol,
        sub_name: &str,
    ) -> Option<String> {
        if self.accepts(protocol) {
            return None;
        }
        Some(if self.is_jev() {
            format!("订阅「{sub_name}」不是 System One 端点, 不能绑定到 model-jev")
        } else {
            format!("订阅「{sub_name}」是 System One 端点, 只能绑定到 model-jev")
        })
    }

    pub fn all() -> [VirtualModelName; 6] {
        [
            Self::Fable,
            Self::Opus,
            Self::Sonnet,
            Self::Haiku,
            Self::Fallback,
            Self::Jev,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionSlot {
    Fable,
    Opus,
    Sonnet,
    Haiku,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoutingMode {
    Sequential,
    RoundRobin,
    /// 会话亲和: 同一会话钉住同一订阅, 新会话按轮询分配 (见 proxy::session_key / virtual_model::affinity)
    Sticky,
}

#[derive(Debug, Clone)]
pub struct VirtualModelConfig {
    pub name: VirtualModelName,
    pub mode: RoutingMode,
    pub subscription_ids: Vec<Uuid>,
    /// 按位置与 `subscription_ids` 对齐的上游模型 (只有自定义模型有; 内置模型为空 Vec)。
    /// 自定义模型里同一订阅可以出现多次、各配不同的上游模型 (issue #80), 所以按位置存,
    /// 不能按订阅 id 存。越界 = 没有覆盖, 读一律走 [`Self::upstream_at`]。
    pub upstream_models: Vec<Option<String>>,
    /// 轮询模式专用，不持久化（§7.1）
    pub last_used_index: usize,
}

/// 一条路由目标的身份: 订阅 + 该位置的上游模型覆盖。sticky 钉的就是它而不是位置下标,
/// 用户调整目标顺序后已钉住的会话仍落在同一个 (订阅, 模型) 上。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteTarget {
    pub subscription_id: Uuid,
    pub upstream_model: Option<String>,
}

impl VirtualModelConfig {
    /// 第 `index` 个目标的上游模型覆盖。
    pub fn upstream_at(&self, index: usize) -> Option<&str> {
        self.upstream_models.get(index).and_then(|m| m.as_deref())
    }

    /// 第 `index` 个目标的身份。
    pub fn target_at(&self, index: usize) -> Option<RouteTarget> {
        let subscription_id = *self.subscription_ids.get(index)?;
        Some(RouteTarget { subscription_id, upstream_model: self.upstream_at(index).map(str::to_owned) })
    }

    /// 该订阅第一次出现的位置上的上游模型覆盖。
    pub fn first_upstream_for(&self, id: &Uuid) -> Option<&str> {
        let index = self.subscription_ids.iter().position(|x| x == id)?;
        self.upstream_at(index)
    }

    /// 解绑一个订阅的全部位置, `upstream_models` 随之保持按位置对齐。
    pub fn remove_subscription(&mut self, id: &Uuid) {
        let mut models = std::mem::take(&mut self.upstream_models).into_iter();
        let mut kept_models = Vec::new();
        self.subscription_ids.retain(|x| {
            let model = models.next().flatten();
            let keep = x != id;
            if keep {
                kept_models.push(model);
            }
            keep
        });
        // 内置模型没有覆盖, 保持空 Vec 而不是一串 None。
        if kept_models.iter().any(Option::is_some) {
            self.upstream_models = kept_models;
        }
        if self.last_used_index >= self.subscription_ids.len() {
            self.last_used_index = 0;
        }
    }

    /// 去重后的订阅 id (保持首次出现的顺序), 给 503 摘要这类「每个订阅说一次」的地方用。
    pub fn unique_subscription_ids(&self) -> Vec<Uuid> {
        let mut seen = std::collections::HashSet::new();
        self.subscription_ids.iter().copied().filter(|id| seen.insert(*id)).collect()
    }

    pub fn resolve<'a>(
        configs: &'a std::collections::HashMap<VirtualModelName, Self>,
        requested: &str,
    ) -> Option<&'a Self> {
        let name = VirtualModelName::parse(requested)
            .or_else(|| VirtualModelName::custom(VirtualModelName::without_prefix(requested))
                .filter(|name| configs.contains_key(name)))
            .unwrap_or(VirtualModelName::Fallback);
        configs.get(&name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_subscription_keeps_models_aligned() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut vm = VirtualModelConfig {
            name: VirtualModelName::custom("model-mix").unwrap(),
            mode: RoutingMode::RoundRobin,
            subscription_ids: vec![a, b, a],
            upstream_models: vec![Some("x".into()), Some("y".into()), Some("z".into())],
            last_used_index: 2,
        };
        assert_eq!(vm.first_upstream_for(&a), Some("x"));
        vm.remove_subscription(&a);
        assert_eq!(vm.subscription_ids, vec![b]);
        assert_eq!(vm.upstream_at(0), Some("y"));
        assert_eq!(vm.last_used_index, 0);

        let mut builtin = VirtualModelConfig {
            name: VirtualModelName::Opus,
            mode: RoutingMode::Sequential,
            subscription_ids: vec![a, b],
            upstream_models: Vec::new(),
            last_used_index: 0,
        };
        builtin.remove_subscription(&a);
        assert_eq!(builtin.subscription_ids, vec![b]);
        assert!(builtin.upstream_models.is_empty());
    }

    #[test]
    fn four_slot_is_none_for_fallback_and_jev() {
        assert_eq!(VirtualModelName::Fable.four_slot(), Some(SubscriptionSlot::Fable));
        assert_eq!(VirtualModelName::Opus.four_slot(), Some(SubscriptionSlot::Opus));
        assert_eq!(VirtualModelName::Sonnet.four_slot(), Some(SubscriptionSlot::Sonnet));
        assert_eq!(VirtualModelName::Haiku.four_slot(), Some(SubscriptionSlot::Haiku));
        assert_eq!(VirtualModelName::Fallback.four_slot(), None);
        assert_eq!(VirtualModelName::Jev.four_slot(), None);
    }

    #[test]
    fn parse_strips_anthropic_prefix() {
        assert_eq!(VirtualModelName::parse("anthropic/model-fable"), Some(VirtualModelName::Fable));
        assert_eq!(VirtualModelName::parse("anthropic/model-opus"), Some(VirtualModelName::Opus));
        assert_eq!(VirtualModelName::parse("anthropic/model-sonnet"), Some(VirtualModelName::Sonnet));
        assert_eq!(VirtualModelName::parse("anthropic/model-haiku"), Some(VirtualModelName::Haiku));
        assert_eq!(VirtualModelName::parse("anthropic/model-fallback"), Some(VirtualModelName::Fallback));
    }

    #[test]
    fn parse_without_prefix_still_works() {
        assert_eq!(VirtualModelName::parse("model-fable"), Some(VirtualModelName::Fable));
        assert_eq!(VirtualModelName::parse("model-opus"), Some(VirtualModelName::Opus));
        assert_eq!(VirtualModelName::parse("model-sonnet"), Some(VirtualModelName::Sonnet));
        assert_eq!(VirtualModelName::parse("model-haiku"), Some(VirtualModelName::Haiku));
        assert_eq!(VirtualModelName::parse("model-fallback"), Some(VirtualModelName::Fallback));
    }

    #[test]
    fn parse_recognizes_versioned_model_aliases() {
        // 无前缀
        assert_eq!(VirtualModelName::parse("claude-fable-5"), Some(VirtualModelName::Fable));
        assert_eq!(VirtualModelName::parse("claude-opus-4-7"), Some(VirtualModelName::Opus));
        assert_eq!(VirtualModelName::parse("claude-sonnet-4-6"), Some(VirtualModelName::Sonnet));
        assert_eq!(VirtualModelName::parse("claude-haiku-4-5"), Some(VirtualModelName::Haiku));
        // anthropic/ 前缀
        assert_eq!(
            VirtualModelName::parse("anthropic/claude-opus-4-7"),
            Some(VirtualModelName::Opus)
        );
        assert_eq!(
            VirtualModelName::parse("anthropic/claude-sonnet-4-6"),
            Some(VirtualModelName::Sonnet)
        );
        assert_eq!(
            VirtualModelName::parse("anthropic/claude-haiku-4-5"),
            Some(VirtualModelName::Haiku)
        );
    }

    #[test]
    fn parse_unknown_returns_none() {
        assert_eq!(VirtualModelName::parse("anthropic/unknown"), None);
        assert_eq!(VirtualModelName::parse("openai/unknown"), None);
        assert_eq!(VirtualModelName::parse("google/model-opus"), None);
        assert_eq!(VirtualModelName::parse("model-unknown"), None);
    }

    #[test]
    fn parse_strips_openai_prefix() {
        assert_eq!(VirtualModelName::parse("openai/gpt-6-astra"), Some(VirtualModelName::Fable));
        assert_eq!(VirtualModelName::parse("openai/gpt-6-sol"), Some(VirtualModelName::Opus));
        assert_eq!(VirtualModelName::parse("openai/gpt-6-terra"), Some(VirtualModelName::Sonnet));
        assert_eq!(VirtualModelName::parse("openai/gpt-6-luna"), Some(VirtualModelName::Haiku));
        // 交叉前缀 (openai/ 把 model- 别名也带过来) - 仍然能 parse, 因为 openai/ 只是被 strip 掉
        assert_eq!(VirtualModelName::parse("openai/model-sonnet"), Some(VirtualModelName::Sonnet));
    }

    #[test]
    fn parse_recognizes_gpt_tier_suffixes() {
        // ChatGPT 四档命名, 与 fable / opus / sonnet / haiku 一一对应
        assert_eq!(VirtualModelName::parse("gpt-6-astra"), Some(VirtualModelName::Fable));
        assert_eq!(VirtualModelName::parse("gpt-6-sol"), Some(VirtualModelName::Opus));
        assert_eq!(VirtualModelName::parse("gpt-6-terra"), Some(VirtualModelName::Sonnet));
        assert_eq!(VirtualModelName::parse("gpt-6-luna"), Some(VirtualModelName::Haiku));
        // 档位只看名字不看代际: 5.6 代的旗舰 sol 同样落 opus
        assert_eq!(VirtualModelName::parse("gpt-5.6-sol"), Some(VirtualModelName::Opus));
        assert_eq!(VirtualModelName::parse("gpt-5.6-terra"), Some(VirtualModelName::Sonnet));
        assert_eq!(VirtualModelName::parse("gpt-5.6-luna"), Some(VirtualModelName::Haiku));
        // 其他版本号 / 日期后缀变种
        assert_eq!(VirtualModelName::parse("gpt-6.1-sol"), Some(VirtualModelName::Opus));
        assert_eq!(
            VirtualModelName::parse("gpt-6-astra-20261201"),
            Some(VirtualModelName::Fable)
        );
        // 边界: 档位段必须整段相等, 前缀撞名不误命中
        assert_eq!(VirtualModelName::parse("gpt-6-solaris"), None);
        assert_eq!(VirtualModelName::parse("gpt-6-astral"), None);
        // 边界: 非 gpt- 开头不进模糊匹配
        assert_eq!(VirtualModelName::parse("mistral-sol-7b"), None);
        // 边界: 未知厂商前缀不被 strip → 不以 gpt- 开头 → fallback(None)
        assert_eq!(VirtualModelName::parse("google/gpt-6-sol"), None);
    }

    #[test]
    fn parse_rejects_gpt_names_without_a_tier() {
        // 版本号不是档位: 纯版本号与 mini 后缀都不映射, 落 fallback
        for name in ["gpt-5.6", "gpt-5.5", "gpt-5.4", "gpt-6", "gpt-5.4-mini", "gpt-6-mini"] {
            assert_eq!(VirtualModelName::parse(name), None, "{name}");
            assert_eq!(VirtualModelName::parse(&format!("openai/{name}")), None, "openai/{name}");
        }
    }

    #[test]
    fn parse_matches_official_model_variants() {
        // issue #22: 带日期后缀的官方 ID 被前缀匹配兜住
        assert_eq!(VirtualModelName::parse("claude-fable-5-20260101"), Some(VirtualModelName::Fable));
        assert_eq!(VirtualModelName::parse("claude-haiku-4-5-20251001"), Some(VirtualModelName::Haiku));
        assert_eq!(VirtualModelName::parse("claude-opus-4-7-20250606"), Some(VirtualModelName::Opus));
        assert_eq!(VirtualModelName::parse("claude-sonnet-4-6-20250514"), Some(VirtualModelName::Sonnet));
        // 未来 / 其他版本号同样命中, 无需枚举
        assert_eq!(VirtualModelName::parse("claude-opus-4-1-20250805"), Some(VirtualModelName::Opus));
        // anthropic/ 前缀 + 日期后缀
        assert_eq!(
            VirtualModelName::parse("anthropic/claude-haiku-4-5-20251001"),
            Some(VirtualModelName::Haiku)
        );
        // 边界: 未知厂商前缀不以 claude- 开头 → fallback(None), 不被前缀匹配误捕
        assert_eq!(VirtualModelName::parse("google/claude-opus-4-7"), None);
        // 边界: 非 claude 家族 → fallback(None)
        assert_eq!(VirtualModelName::parse("deepseek-chat"), None);
        assert_eq!(VirtualModelName::parse("gpt-4o"), None);
    }

    #[test]
    fn jev_round_trips_and_is_the_sixth_model() {
        assert_eq!(VirtualModelName::parse("model-jev"), Some(VirtualModelName::Jev));
        assert_eq!(VirtualModelName::Jev.as_str(), "model-jev");
        assert_eq!(serde_json::to_string(&VirtualModelName::Jev).unwrap(), "\"model-jev\"");
        assert_eq!(VirtualModelName::all().len(), 6);
        assert!(VirtualModelName::Jev.is_jev() && !VirtualModelName::Jev.is_fallback());
        // jev-latest 这类客户端模型名不能被识别成 jev (路由由路径决定, 不由 body 决定)
        assert_eq!(VirtualModelName::parse("jev-latest"), None);
    }

    #[test]
    fn jev_only_accepts_systemone_and_others_only_accept_messages() {
        use crate::provider::model::EndpointProtocol::{Messages, Systemone};
        assert!(VirtualModelName::Jev.accepts(Systemone));
        assert!(!VirtualModelName::Jev.accepts(Messages));
        for vm in VirtualModelName::all().into_iter().filter(|v| !v.is_jev()) {
            assert!(vm.accepts(Messages), "{vm:?}");
            assert!(!vm.accepts(Systemone), "{vm:?}");
        }
        assert!(VirtualModelName::Jev.binding_rejection(Systemone, "a").is_none());
        assert!(VirtualModelName::Jev.binding_rejection(Messages, "智谱").unwrap().contains("智谱"));
        assert!(VirtualModelName::Opus.binding_rejection(Systemone, "x").unwrap().contains("model-jev"));
    }
}
