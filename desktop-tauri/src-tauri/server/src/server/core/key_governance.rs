//! fork 接线：Key 治理的**到期 + RPM**两道闸（移植自 in-house fork 的 key_governance）。
//!
//! ── 与 upstream `key_usage` 租约的分工 ───────────────────────
//! upstream v3.6.2 的 `key_usage`（db 事件记账 + 租约）已经覆盖**请求/Token 配额**
//! （`usageLimit` 复合限制，`authenticate_call` 里 check_and_reserve）。
//! 本模块只补 upstream 没有的两道：**过期时间（expiresAt）**与**每分钟请求数（RPM）**。
//! 与全量 fork 版的差异：这里**不再**做请求/Token 计数配额 —— 那交给 upstream 的
//! 租约机制，避免同一把 Key 被两套口径重复扣减（双重计费）。
//!
//! ── 状态 ─────────────────────────────────────────────────────
//! RPM 是进程内滑动窗口（60s），不入库：重启清零对 RPM 是可接受的语义
//! （配额语义才需要跨重启持久，那在 upstream 的 db 记账里）。

use std::collections::VecDeque;

use serde_json::{json, Value};

use crate::server::core::api_keys::ApiKeyEntry;

/// 每分钟窗口
const RPM_WINDOW_MS: i64 = 60 * 1000;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 进程内 RPM 滑动窗口：key id → 命中时间队列
fn rpm_hits() -> &'static std::sync::Mutex<std::collections::HashMap<String, VecDeque<i64>>> {
    static HITS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, VecDeque<i64>>>> =
        std::sync::OnceLock::new();
    HITS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Governance denial reason (mapped to HTTP errors by callers)
#[derive(Clone, Debug)]
pub enum DenyReason {
    Expired { expires_at: i64 },
    RpmLimit { limit: u64, retry_after_secs: u64 },
}

/// Runs the governance check for one model request: expiry first, then the RPM
/// sliding window. When `count_request` is false, read-only/probe-style checks
/// run and no RPM hit is recorded (e.g. `/v1/models`, WebSocket handshake).
pub fn admit_request(entry: &ApiKeyEntry, count_request: bool) -> Result<(), DenyReason> {
    let now = now_ms();
    // Expiry (config-driven, takes precedence over everything else)
    if let Some(exp) = entry.expires_at {
        if exp > 0 && now >= exp {
            return Err(DenyReason::Expired { expires_at: exp });
        }
    }

    // RPM (in-process sliding window)
    if let Some(limit) = entry.rpm_limit.filter(|n| *n > 0) {
        let mut hits = rpm_hits().lock().unwrap_or_else(|e| e.into_inner());
        let deque = hits.entry(entry.id.clone()).or_default();
        let cutoff = now.saturating_sub(RPM_WINDOW_MS);
        while matches!(deque.front(), Some(&ts) if ts <= cutoff) {
            deque.pop_front();
        }
        if deque.len() as u64 >= limit {
            let oldest = deque.front().copied().unwrap_or(now);
            let retry_after_ms = (oldest + RPM_WINDOW_MS).saturating_sub(now).max(1);
            let retry_after_secs = ((retry_after_ms + 999) / 1000) as u64;
            return Err(DenyReason::RpmLimit { limit, retry_after_secs });
        }
        if count_request {
            deque.push_back(now);
        }
    }
    Ok(())
}

/// Maps a denial to `(http status, error code, message, retry_after_secs)`.
pub fn deny_to_http(reason: &DenyReason) -> (u16, &'static str, String, Option<u64>) {
    match reason {
        DenyReason::Expired { expires_at } => (
            403,
            "key_expired",
            format!("API key has expired (expiresAt={expires_at})"),
            None,
        ),
        DenyReason::RpmLimit { limit, retry_after_secs } => (
            429,
            "key_rate_limited",
            format!("Rate limit exceeded for this key ({limit} RPM)"),
            Some(*retry_after_secs),
        ),
    }
}

/// The key's governance summary for admin/self-service display.
pub fn status_json(entry: &ApiKeyEntry) -> Value {
    let now = now_ms();
    json!({
        "expiresAt": entry.expires_at,
        "expired": entry.expires_at.is_some_and(|exp| exp > 0 && now >= exp),
        "rpmLimit": entry.rpm_limit,
    })
}
