//! 订阅健康状态机（设计稿 §6）。
//!
//! 每次转换都是原子的：调用方持有 `SubscriptionRuntime` 的写锁，调用一个
//! `apply(...)`；副作用仅限于更新 DB 和发事件。
//!
//! 冷却定时器到期时携带原定的截止时间，避免旧定时器提前结束新一轮冷却。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{mpsc, RwLock};
use tracing::{info, warn};
use uuid::Uuid;

use crate::error::AppResult;
use crate::observability::events::{self, EventEntry};
use crate::subscription::last_error::LastError;
use crate::subscription::model::{SubscriptionRuntime, SubscriptionState};
use crate::subscription::store;

/// 外部事件驱动状态机。
#[derive(Debug, Clone)]
pub enum Event {
    RequestSucceeded,
    HttpStatus(u16),
    NetworkError,
    CooldownExpired {
        expected_until: DateTime<Utc>,
    },
    UserEnable,
    UserDisable,
    UserUpdateKey,
    /// 用户手动测试连接通过 → 任意状态(含 AuthFailed)直接复活到 Healthy。
    /// 与 `UserUpdateKey` 区别: 不要求 key 改动, 是通用复活入口。
    UserManualReset,
    /// Background probe success, valid only for the health/configuration it tested.
    RecheckSucceeded { expected_revision: u64 },
    /// 上游 HTTP 200 但 SSE 流首事件是 `event: error` (智谱 1302/1308 这类业务限流).
    /// `is_quota_exhausted=true` → QuotaExhausted (长冷却); false → RateLimited (短冷却).
    UpstreamSseError { is_quota_exhausted: bool },
}

/// 状态转换结果。
#[derive(Debug, Clone, Copy)]
pub struct Transition {
    pub state_changed: bool,
    pub new_state: SubscriptionState,
    pub schedule_cooldown: Option<(Duration, DateTime<Utc>)>,
}

pub fn apply<'a>(
    pool: &'a SqlitePool,
    app: &'a AppHandle,
    event_tx: &'a mpsc::Sender<EventEntry>,
    rt: Arc<RwLock<SubscriptionRuntime>>,
    event: Event,
) -> Pin<Box<dyn Future<Output = AppResult<Transition>> + Send + 'a>> {
    Box::pin(async move {
        let prev_state;
        let (transition, id, error_message_update) = {
            let mut guard = rt.write().await;
            prev_state = guard.state;
            transition(&mut guard, &event)
        };

        if transition.state_changed {
            let is_auth_failed = transition.new_state == SubscriptionState::AuthFailed;
            store::update_auth_failed(
                pool,
                &id,
                is_auth_failed,
                error_message_update.as_deref(),
            )
            .await?;

            let _ = app.emit("subscription_state_changed", &id.to_string());

            let (display_name, provider_name) = {
                let g = rt.read().await;
                let p = if g.row.provider_display_name.is_empty() {
                    g.row.provider_id.clone()
                } else {
                    g.row.provider_display_name.clone()
                };
                (g.row.display_name.clone(), p)
            };
            let from_str = serde_json::to_value(prev_state)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            let to_str = serde_json::to_value(transition.new_state)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            events::record_state_change(
                event_tx,
                id,
                format!("{}: {} → {}", display_name, from_str, to_str),
                serde_json::json!({
                    "from": prev_state,
                    "to": transition.new_state,
                    "reason": describe_event(&event),
                    "last_error": error_message_update,
                    "last_error_code": error_message_update.as_deref().and_then(LastError::parse),
                }),
            );

            if let Some(st) = app.try_state::<crate::state::AppState>() {
                let reason = error_message_update
                    .clone()
                    .unwrap_or_else(|| describe_event(&event).to_string());
                let notify_event = if transition.new_state == SubscriptionState::AuthFailed {
                    Some(crate::notify::NotifyEvent::SubscriptionAuthFailed {
                        subscription_id: id.to_string(),
                        subscription_name: display_name,
                        provider_name,
                        reason,
                    })
                } else if prev_state == SubscriptionState::Healthy
                    && matches!(
                        transition.new_state,
                        SubscriptionState::RateLimited
                            | SubscriptionState::QuotaExhausted
                            | SubscriptionState::TransientError
                    )
                {
                    Some(crate::notify::NotifyEvent::SubscriptionCooldown {
                        subscription_id: id.to_string(),
                        subscription_name: display_name,
                        provider_name,
                        reason,
                    })
                } else if transition.new_state == SubscriptionState::Healthy
                    && matches!(
                        prev_state,
                        SubscriptionState::AuthFailed
                            | SubscriptionState::RateLimited
                            | SubscriptionState::QuotaExhausted
                            | SubscriptionState::TransientError
                    )
                {
                    Some(crate::notify::NotifyEvent::SubscriptionRecovered {
                        subscription_id: id.to_string(),
                        subscription_name: display_name,
                        provider_name,
                    })
                } else {
                    None
                };
                if let Some(ne) = notify_event {
                    st.notify.emit(ne);
                }
            }
        }

        if let Some((duration, expected_until)) = transition.schedule_cooldown {
            let pool = pool.clone();
            let app = app.clone();
            let event_tx_clone = event_tx.clone();
            let rt = rt.clone();
            tokio::spawn(async move {
                tokio::time::sleep(duration).await;
                if let Err(e) = apply(
                    &pool,
                    &app,
                    &event_tx_clone,
                    rt,
                    Event::CooldownExpired { expected_until },
                )
                .await
                {
                    warn!(?e, "cooldown apply 失败");
                }
            });
        }

        Ok(transition)
    })
}

fn describe_event(e: &Event) -> &'static str {
    match e {
        Event::RequestSucceeded => "request_succeeded",
        Event::HttpStatus(_) => "http_status",
        Event::NetworkError => "network_error",
        Event::CooldownExpired { .. } => "cooldown_expired",
        Event::UserEnable => "user_enable",
        Event::UserDisable => "user_disable",
        Event::UserUpdateKey => "user_update_key",
        Event::UserManualReset => "user_manual_reset",
        Event::RecheckSucceeded { .. } => "recheck_succeeded",
        Event::UpstreamSseError { .. } => "upstream_sse_error",
    }
}

fn transition(
    rt: &mut SubscriptionRuntime,
    event: &Event,
) -> (Transition, Uuid, Option<String>) {
    let now = Utc::now();
    let prev_state = rt.state;
    let id = rt.row.id;
    let mut last_error_update: Option<String> = None;

    // apply holds the runtime write lock for both this check and the reset below.
    let event = match event {
        Event::RecheckSucceeded { expected_revision }
            if *expected_revision == rt.health_revision
                && rt.row.enabled
                && matches!(
                    rt.state,
                    SubscriptionState::RateLimited
                        | SubscriptionState::QuotaExhausted
                        | SubscriptionState::TransientError
                        | SubscriptionState::AuthFailed
                ) => &Event::UserManualReset,
        _ => event,
    };

    let new_state = match (rt.state, event) {
        // healthy ==================================
        (SubscriptionState::Healthy, Event::RequestSucceeded) => {
            rt.consecutive_errors = 0;
            rt.transient_error_level = 0;
            rt.last_error_message = None;
            SubscriptionState::Healthy
        }
        (SubscriptionState::Healthy, Event::HttpStatus(s)) => {
            classify_http(*s, rt, &mut last_error_update)
        }
        (SubscriptionState::Healthy, Event::NetworkError) => {
            bump_transient(rt, LastError::Network, &mut last_error_update)
        }
        (SubscriptionState::Healthy, Event::UpstreamSseError { is_quota_exhausted }) => {
            let err = if *is_quota_exhausted {
                LastError::UpstreamQuotaExhausted
            } else {
                LastError::UpstreamRateLimited
            };
            last_error_update = Some(err.message());
            rt.last_error_message = last_error_update.clone();
            if *is_quota_exhausted {
                SubscriptionState::QuotaExhausted
            } else {
                SubscriptionState::RateLimited
            }
        }
        (SubscriptionState::Healthy, Event::UserDisable) => {
            rt.row.enabled = false;
            SubscriptionState::Disabled
        }

        // 冷却到期 =================================
        (
            SubscriptionState::RateLimited
            | SubscriptionState::QuotaExhausted
            | SubscriptionState::TransientError,
            Event::CooldownExpired { expected_until },
        ) if rt.cooldown_until.as_ref() == Some(expected_until) => {
            rt.consecutive_errors = 0;
            SubscriptionState::Healthy
        }
        (SubscriptionState::RateLimited | SubscriptionState::QuotaExhausted, Event::UserEnable) => {
            rt.cooldown_until = None;
            SubscriptionState::Healthy
        }

        // transient_error ==========================
        (SubscriptionState::TransientError, Event::RequestSucceeded) => {
            rt.consecutive_errors = 0;
            rt.transient_error_level = 0;
            SubscriptionState::Healthy
        }

        // auth_failed ==============================
        (SubscriptionState::AuthFailed, Event::UserUpdateKey) => {
            rt.row.is_auth_failed = false;
            last_error_update = None;
            rt.last_error_message = None;
            SubscriptionState::Healthy
        }

        // disabled =================================
        (SubscriptionState::Disabled, Event::UserEnable) => {
            rt.row.enabled = true;
            rt.consecutive_errors = 0;
            rt.transient_error_level = 0;
            rt.cooldown_until = None;
            rt.last_error_message = None;
            SubscriptionState::Healthy
        }

        // 用户禁用是所有状态的汇聚点
        (_, Event::UserDisable) => {
            rt.row.enabled = false;
            SubscriptionState::Disabled
        }

        // 用户手动复活: 任意状态都直接清回 Healthy
        // (Disabled 不复活: 如果用户关掉了订阅, 测试连接也不应自动开起来)
        (state, Event::UserManualReset) if state != SubscriptionState::Disabled => {
            rt.row.is_auth_failed = false;
            rt.row.last_error_message = None;
            rt.last_error_message = None;
            rt.consecutive_errors = 0;
            rt.transient_error_level = 0;
            rt.cooldown_until = None;
            last_error_update = None;
            SubscriptionState::Healthy
        }

        // 其余情况保持状态
        _ => rt.state,
    };

    // A new failure invalidates older probes even when it does not change the
    // state or extend an existing cooldown. Cache and usage updates do not.
    if new_state != prev_state
        || matches!(
            event,
            Event::HttpStatus(401 | 403 | 429 | 500..=599)
                | Event::NetworkError
                | Event::UpstreamSseError { .. }
        )
    {
        rt.health_revision = rt.health_revision.wrapping_add(1);
    }

    let mut schedule_cooldown = None;
    if new_state != prev_state {
        rt.state = new_state;
        rt.state_entered_at = now;
        rt.row.updated_at = now;
        match new_state {
            SubscriptionState::RateLimited => {
                // 短期 RPM/TPM 限流: 60s 冷却即可
                rt.cooldown_until = Some(now + chrono::Duration::seconds(60));
                schedule_cooldown = Some(Duration::from_secs(60));
            }
            SubscriptionState::QuotaExhausted => {
                // 5h/月度配额耗尽: 30min 冷却避免来回切换浪费请求.
                // 不解析 message 里的精确 reset 时间, 文本格式 fragile.
                rt.cooldown_until = Some(now + chrono::Duration::seconds(1800));
                schedule_cooldown = Some(Duration::from_secs(1800));
            }
            SubscriptionState::TransientError => {
                let secs = match rt.transient_error_level {
                    0 => 30,
                    1 => 60,
                    2 => 120,
                    _ => 300,
                };
                rt.cooldown_until = Some(now + chrono::Duration::seconds(secs));
                schedule_cooldown = Some(Duration::from_secs(secs as u64));
                rt.transient_error_level = rt.transient_error_level.saturating_add(1);
            }
            SubscriptionState::AuthFailed => {
                rt.row.is_auth_failed = true;
                rt.cooldown_until = None;
            }
            SubscriptionState::Healthy => {
                rt.cooldown_until = None;
            }
            SubscriptionState::Disabled => {
                rt.cooldown_until = None;
            }
        }

        info!(
            id = %rt.row.id,
            ?prev_state,
            ?new_state,
            "subscription state transition"
        );
    }

    (
        Transition {
            state_changed: new_state != prev_state,
            new_state,
            schedule_cooldown: schedule_cooldown.zip(rt.cooldown_until),
        },
        id,
        last_error_update,
    )
}

fn classify_http(
    status: u16,
    rt: &mut SubscriptionRuntime,
    last_error: &mut Option<String>,
) -> SubscriptionState {
    match status {
        200..=299 => {
            rt.consecutive_errors = 0;
            rt.transient_error_level = 0;
            SubscriptionState::Healthy
        }
        400 => {
            // 请求内容问题，不计入错误（§5.2）
            SubscriptionState::Healthy
        }
        401 | 403 => {
            *last_error = Some(LastError::AuthFailed { status }.message());
            rt.last_error_message = last_error.clone();
            SubscriptionState::AuthFailed
        }
        429 => {
            *last_error = Some(LastError::RateLimited.message());
            rt.last_error_message = last_error.clone();
            // MVP: rate_limited 与 quota_exhausted 合并（§6.1）
            SubscriptionState::RateLimited
        }
        500..=599 => bump_transient(rt, LastError::ServerError { status }, last_error),
        _ => SubscriptionState::Healthy,
    }
}

fn bump_transient(
    rt: &mut SubscriptionRuntime,
    reason: LastError,
    last_error: &mut Option<String>,
) -> SubscriptionState {
    rt.consecutive_errors = rt.consecutive_errors.saturating_add(1);
    *last_error = Some(reason.message());
    rt.last_error_message = last_error.clone();
    if rt.consecutive_errors >= 3 {
        SubscriptionState::TransientError
    } else {
        SubscriptionState::Healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscription::model::SubscriptionRow;

    fn runtime() -> SubscriptionRuntime {
        let row = SubscriptionRow::test_fixture("anthropic", "api_paygo");
        SubscriptionRuntime::from_row(row)
    }

    #[test]
    fn healthy_to_rate_limited_on_429() {
        let mut rt = runtime();
        let (t, _, _) = transition(&mut rt, &Event::HttpStatus(429));
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::RateLimited);
        assert!(rt.cooldown_until.is_some());
    }

    #[test]
    fn healthy_to_auth_failed_on_401() {
        let mut rt = runtime();
        let (t, _, _) = transition(&mut rt, &Event::HttpStatus(401));
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::AuthFailed);
    }

    #[test]
    fn http_400_does_not_cool_down() {
        // 即便 retry.rs 把 400 改为可重试,state_machine 应保留「不冷却」语义
        // 避免客户端 bug 把所有订阅冷却。
        let mut rt = runtime();
        let (t, _, _) = transition(&mut rt, &Event::HttpStatus(400));
        assert!(!t.state_changed);
        assert_eq!(rt.state, SubscriptionState::Healthy);
        assert!(rt.cooldown_until.is_none());
        assert_eq!(rt.consecutive_errors, 0);
    }

    #[test]
    fn other_4xx_does_not_cool_down() {
        // 404/422 等同 400 的语义: 跳下家但不冷却
        let mut rt = runtime();
        for status in [404, 422, 410, 408] {
            let (t, _, _) = transition(&mut rt, &Event::HttpStatus(status));
            assert!(!t.state_changed, "status {} should not change state", status);
            assert_eq!(rt.state, SubscriptionState::Healthy);
            assert!(rt.cooldown_until.is_none());
        }
        assert_eq!(rt.consecutive_errors, 0);
    }

    #[test]
    fn transient_error_after_three_fives() {
        let mut rt = runtime();
        for _ in 0..2 {
            let (t, _, _) = transition(&mut rt, &Event::HttpStatus(500));
            assert!(!t.state_changed);
            assert_eq!(rt.state, SubscriptionState::Healthy);
        }
        let (t, _, _) = transition(&mut rt, &Event::HttpStatus(500));
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::TransientError);
    }

    #[test]
    fn exponential_backoff_levels() {
        let mut rt = runtime();
        for _ in 0..3 {
            transition(&mut rt, &Event::HttpStatus(500));
        }
        assert_eq!(rt.state, SubscriptionState::TransientError);
        let cooldown = rt.cooldown_until.unwrap();
        let delta = (cooldown - Utc::now()).num_seconds();
        assert!((28..=32).contains(&delta), "first cooldown ~30s, got {delta}");
    }

    #[test]
    fn cooldown_expired_returns_to_healthy() {
        let mut rt = runtime();
        for _ in 0..3 {
            transition(&mut rt, &Event::HttpStatus(500));
        }
        let expected_until = rt.cooldown_until.unwrap();
        let (t, _, _) = transition(&mut rt, &Event::CooldownExpired { expected_until });
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::Healthy);
    }

    #[test]
    fn disabled_preserved_through_events() {
        let mut rt = runtime();
        transition(&mut rt, &Event::UserDisable);
        assert_eq!(rt.state, SubscriptionState::Disabled);
        let (t, _, _) = transition(&mut rt, &Event::RequestSucceeded);
        assert!(!t.state_changed);
        assert_eq!(rt.state, SubscriptionState::Disabled);
    }

    #[test]
    fn request_success_resets_error_count() {
        let mut rt = runtime();
        transition(&mut rt, &Event::HttpStatus(500));
        transition(&mut rt, &Event::RequestSucceeded);
        assert_eq!(rt.consecutive_errors, 0);
    }

    #[test]
    fn auth_failed_only_clears_on_user_key_update() {
        let mut rt = runtime();
        transition(&mut rt, &Event::HttpStatus(401));
        assert_eq!(rt.state, SubscriptionState::AuthFailed);
        let (t, _, _) = transition(
            &mut rt,
            &Event::CooldownExpired {
                expected_until: Utc::now(),
            },
        );
        assert!(!t.state_changed);
        let (t, _, _) = transition(&mut rt, &Event::UserUpdateKey);
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::Healthy);
    }

    #[test]
    fn manual_reset_revives_from_auth_failed() {
        let mut rt = runtime();
        transition(&mut rt, &Event::HttpStatus(401));
        assert_eq!(rt.state, SubscriptionState::AuthFailed);
        assert!(rt.row.is_auth_failed);

        let (t, _, _) = transition(&mut rt, &Event::UserManualReset);
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::Healthy);
        assert!(!rt.row.is_auth_failed);
        assert!(rt.last_error_message.is_none());
    }

    #[test]
    fn manual_reset_clears_rate_limited_cooldown() {
        let mut rt = runtime();
        transition(&mut rt, &Event::HttpStatus(429));
        assert_eq!(rt.state, SubscriptionState::RateLimited);
        assert!(rt.cooldown_until.is_some());

        let (t, _, _) = transition(&mut rt, &Event::UserManualReset);
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::Healthy);
        assert!(rt.cooldown_until.is_none());
    }

    #[test]
    fn stale_cooldown_expiration_does_not_end_new_cooldown() {
        let mut rt = runtime();
        let (first, _, _) = transition(&mut rt, &Event::HttpStatus(429));
        let (_, old_until) = first.schedule_cooldown.unwrap();

        transition(&mut rt, &Event::UserManualReset);
        let (second, _, _) = transition(
            &mut rt,
            &Event::UpstreamSseError {
                is_quota_exhausted: true,
            },
        );
        let (_, new_until) = second.schedule_cooldown.unwrap();

        let (stale, _, _) = transition(
            &mut rt,
            &Event::CooldownExpired {
                expected_until: old_until,
            },
        );
        assert!(!stale.state_changed);
        assert_eq!(rt.state, SubscriptionState::QuotaExhausted);
        assert_eq!(rt.cooldown_until, Some(new_until));

        let (current, _, _) = transition(
            &mut rt,
            &Event::CooldownExpired {
                expected_until: new_until,
            },
        );
        assert!(current.state_changed);
        assert_eq!(rt.state, SubscriptionState::Healthy);
        assert!(rt.cooldown_until.is_none());
    }

    #[test]
    fn manual_reset_clears_transient_error_level() {
        let mut rt = runtime();
        for _ in 0..3 {
            transition(&mut rt, &Event::HttpStatus(500));
        }
        assert_eq!(rt.state, SubscriptionState::TransientError);
        assert!(rt.transient_error_level > 0);

        let (t, _, _) = transition(&mut rt, &Event::UserManualReset);
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::Healthy);
        assert_eq!(rt.transient_error_level, 0);
        assert_eq!(rt.consecutive_errors, 0);
    }

    #[test]
    fn manual_reset_does_not_unbreak_disabled() {
        let mut rt = runtime();
        transition(&mut rt, &Event::UserDisable);
        assert_eq!(rt.state, SubscriptionState::Disabled);

        // 手动重置不应自动启用被用户主动关掉的订阅
        let (t, _, _) = transition(&mut rt, &Event::UserManualReset);
        assert!(!t.state_changed);
        assert_eq!(rt.state, SubscriptionState::Disabled);
        assert!(!rt.row.enabled);
    }

    #[test]
    fn manual_reset_idempotent_on_healthy() {
        let mut rt = runtime();
        let (t, _, _) = transition(&mut rt, &Event::UserManualReset);
        assert!(!t.state_changed);
        assert_eq!(rt.state, SubscriptionState::Healthy);
    }

    #[test]
    fn healthy_to_rate_limited_on_sse_error_short() {
        let mut rt = runtime();
        let (t, _, _) = transition(
            &mut rt,
            &Event::UpstreamSseError { is_quota_exhausted: false },
        );
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::RateLimited);
        let cooldown_secs = (rt.cooldown_until.unwrap() - Utc::now()).num_seconds();
        assert!((58..=62).contains(&cooldown_secs), "rate_limited 60s, got {cooldown_secs}");
    }

    #[test]
    fn healthy_to_quota_exhausted_on_sse_error_long() {
        let mut rt = runtime();
        let (t, _, _) = transition(
            &mut rt,
            &Event::UpstreamSseError { is_quota_exhausted: true },
        );
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::QuotaExhausted);
        let cooldown_secs = (rt.cooldown_until.unwrap() - Utc::now()).num_seconds();
        assert!((1798..=1802).contains(&cooldown_secs), "quota_exhausted 30min, got {cooldown_secs}");
    }

    #[test]
    fn rate_limited_returns_to_healthy_on_cooldown_expired() {
        // 与 quota_exhausted 共用 CooldownExpired 分支, 确保新状态也能复活
        let mut rt = runtime();
        transition(
            &mut rt,
            &Event::UpstreamSseError { is_quota_exhausted: true },
        );
        assert_eq!(rt.state, SubscriptionState::QuotaExhausted);
        let expected_until = rt.cooldown_until.unwrap();
        let (t, _, _) = transition(&mut rt, &Event::CooldownExpired { expected_until });
        assert!(t.state_changed);
        assert_eq!(rt.state, SubscriptionState::Healthy);
    }

    #[test]
    fn stale_recheck_success_does_not_end_a_new_cooldown() {
        let mut rt = runtime();
        transition(&mut rt, &Event::HttpStatus(429));
        // Use fixed round timestamps so this regression never depends on clock resolution.
        rt.state_entered_at = "2026-01-01T00:00:00Z".parse().unwrap();
        let probed_state = rt.state;
        let probed_entered_at = rt.state_entered_at;
        let expected_revision = rt.health_revision;

        transition(&mut rt, &Event::UserManualReset);
        transition(&mut rt, &Event::HttpStatus(429));
        // A coarse or adjusted wall clock may give the new round the same timestamp.
        rt.state_entered_at = probed_entered_at;
        let new_until = rt.cooldown_until;
        let new_error = rt.last_error_message.clone();
        assert_eq!(rt.state, probed_state);
        assert_eq!(rt.state_entered_at, probed_entered_at);
        assert_ne!(rt.health_revision, expected_revision);

        let (recovered, _, _) = transition(
            &mut rt,
            &Event::RecheckSucceeded { expected_revision },
        );
        assert!(!recovered.state_changed);
        assert_eq!(rt.state, SubscriptionState::RateLimited);
        assert_eq!(rt.cooldown_until, new_until);
        assert_eq!(rt.last_error_message, new_error);
    }

    #[test]
    fn stale_recheck_success_does_not_clear_auth_failure_after_key_update() {
        let mut rt = runtime();
        transition(&mut rt, &Event::HttpStatus(401));
        // The background probe is already using a cloned row with the old key.
        let old_key = rt.row.api_key.clone();
        let expected_revision = rt.health_revision;
        rt.row.api_key = "new-key".into();
        transition(&mut rt, &Event::UserUpdateKey);
        transition(&mut rt, &Event::HttpStatus(401));
        let new_error = rt.last_error_message.clone();
        assert_ne!(rt.row.api_key, old_key);

        let (recovered, _, _) = transition(
            &mut rt,
            &Event::RecheckSucceeded { expected_revision },
        );
        assert!(!recovered.state_changed);
        assert_eq!(rt.state, SubscriptionState::AuthFailed);
        assert!(rt.row.is_auth_failed);
        assert_eq!(rt.last_error_message, new_error);
    }

    #[test]
    fn recheck_success_recovers_the_unchanged_error_round() {
        for failure in [
            Event::HttpStatus(429),
            Event::HttpStatus(401),
            Event::UpstreamSseError { is_quota_exhausted: true },
            Event::NetworkError,
        ] {
            let mut rt = runtime();
            // The network error path only enters cooldown after three failures.
            for _ in 0..3 {
                transition(&mut rt, &failure);
            }
            assert_ne!(rt.state, SubscriptionState::Healthy);
            let expected_revision = rt.health_revision;

            let (recovered, _, _) = transition(
                &mut rt,
                &Event::RecheckSucceeded { expected_revision },
            );
            assert!(recovered.state_changed, "{failure:?}");
            assert_eq!(rt.state, SubscriptionState::Healthy);
            assert!(rt.cooldown_until.is_none());
            assert!(rt.last_error_message.is_none());
            assert!(!rt.row.is_auth_failed);
            assert_eq!(rt.consecutive_errors, 0);
            assert_eq!(rt.transient_error_level, 0);
        }
    }

    #[test]
    fn newer_failure_in_the_same_state_invalidates_recheck_success() {
        let mut rt = runtime();
        transition(&mut rt, &Event::HttpStatus(429));
        let expected_revision = rt.health_revision;
        let original_until = rt.cooldown_until;
        // A parallel upstream failure need not change state or extend the cooldown.
        let (duplicate, _, _) = transition(&mut rt, &Event::HttpStatus(429));
        assert!(!duplicate.state_changed);
        assert_eq!(rt.cooldown_until, original_until);

        let (ignored, _, _) = transition(
            &mut rt,
            &Event::RecheckSucceeded { expected_revision },
        );
        assert!(!ignored.state_changed);
        assert_eq!(rt.state, SubscriptionState::RateLimited);
        assert_eq!(rt.cooldown_until, original_until);
    }

    #[test]
    fn recheck_success_cannot_undo_a_pending_disable() {
        let mut rt = runtime();
        transition(&mut rt, &Event::HttpStatus(429));
        let expected_revision = rt.health_revision;
        // set_subscription_enabled updates the row before applying UserDisable.
        // Even in this gap, successful background probes must not restore health.
        rt.row.enabled = false;

        let (ignored, _, _) = transition(
            &mut rt,
            &Event::RecheckSucceeded { expected_revision },
        );
        assert!(!ignored.state_changed);
        assert_eq!(rt.state, SubscriptionState::RateLimited);
        assert!(!rt.row.enabled);

        transition(&mut rt, &Event::UserDisable);
        let (ignored, _, _) = transition(
            &mut rt,
            &Event::RecheckSucceeded { expected_revision },
        );
        assert!(!ignored.state_changed);
        assert_eq!(rt.state, SubscriptionState::Disabled);
        assert!(!rt.row.enabled);
    }

    #[test]
    fn duplicate_recheck_success_does_not_reset_new_request_errors() {
        let mut rt = runtime();
        transition(&mut rt, &Event::HttpStatus(429));
        let expected_revision = rt.health_revision;
        transition(&mut rt, &Event::RecheckSucceeded { expected_revision });
        transition(&mut rt, &Event::HttpStatus(500));
        assert_eq!(rt.consecutive_errors, 1);

        let (ignored, _, _) = transition(
            &mut rt,
            &Event::RecheckSucceeded { expected_revision },
        );
        assert!(!ignored.state_changed);
        assert_eq!(rt.state, SubscriptionState::Healthy);
        assert_eq!(rt.consecutive_errors, 1);
    }

    #[test]
    fn recheck_success_is_rejected_after_probe_settings_change() {
        let mut rt = runtime();
        transition(&mut rt, &Event::HttpStatus(429));
        let expected_revision = rt.health_revision;
        let entered_at = rt.state_entered_at;
        let updated_at = rt.row.updated_at;
        let until = rt.cooldown_until;

        // The settings command invalidates old probes in the same critical section
        // as the edit. It must work even if neither wall-clock timestamp advances.
        rt.row.base_url = "https://new-upstream.example".into();
        rt.row.api_key = "replacement-key".into();
        rt.health_revision = rt.health_revision.wrapping_add(1);
        assert_eq!(rt.state_entered_at, entered_at);
        assert_eq!(rt.row.updated_at, updated_at);

        let (ignored, _, _) = transition(
            &mut rt,
            &Event::RecheckSucceeded { expected_revision },
        );
        assert!(!ignored.state_changed);
        assert_eq!(rt.state, SubscriptionState::RateLimited);
        assert_eq!(rt.cooldown_until, until);
        assert!(rt.last_error_message.is_some());
    }
}
