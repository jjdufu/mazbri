//! 会话级 MFA 提权窗口。
//!
//! 六类窗口各自存在 Redis，键为 `admin:mfa_step_up:{sid}:{category}`。
//! JWT 只带 `sid` / `sxp`。失效删除用 Lua 按读到的 `uid` + `epoch` 条件删除，
//! 避免窄竞争里删掉另一标签页刚写入的新记录。

use mazbri_core::redis::{RedisClient, RedisScript};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use tracing::warn;
use uuid::Uuid;

static DELETE_IF_MATCH: LazyLock<RedisScript> = LazyLock::new(|| {
    RedisScript::new(
        r"
local raw = redis.call('GET', KEYS[1])
if not raw then return 0 end
local ok, obj = pcall(cjson.decode, raw)
if not ok or type(obj) ~= 'table' then return 0 end
if obj['uid'] == ARGV[1] and tostring(obj['epoch']) == ARGV[2] then
  if ARGV[3] == '' or obj['purpose'] == ARGV[3] then
    return redis.call('DEL', KEYS[1])
  end
end
return 0
",
    )
});

/// 一类高危操作的提权窗口。字符串是 API 与 Redis key 的稳定值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Certificate,
    Admin,
    Mfa,
    Key,
    Finance,
    Platform,
}

impl Category {
    /// 固定顺序：证书、管理员、两步验证、密钥、资金、平台配置。
    pub const ALL: [Self; 6] = [
        Self::Certificate,
        Self::Admin,
        Self::Mfa,
        Self::Key,
        Self::Finance,
        Self::Platform,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Certificate => "certificate",
            Self::Admin => "admin",
            Self::Mfa => "mfa",
            Self::Key => "key",
            Self::Finance => "finance",
            Self::Platform => "platform",
        }
    }

    /// 大小写敏感。未知字符串、空字符串、旧 fresh 用途名都返回 `None`。
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|category| category.as_str() == value)
    }

    /// 分类窗口最大时长上限：`admin` 与 `platform` 收敛至不超过 300 秒。
    #[must_use]
    pub fn max_ttl_secs(self, configured_ttl_secs: u64) -> u64 {
        match self {
            Self::Admin | Self::Platform => configured_ttl_secs.min(300),
            Self::Certificate | Self::Mfa | Self::Key | Self::Finance => configured_ttl_secs,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpMethod {
    Totp,
    BackupCode,
}

impl StepUpMethod {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Totp => "totp",
            Self::BackupCode => "backup_code",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "totp" => Some(Self::Totp),
            "backup_code" => Some(Self::BackupCode),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepUpWindow {
    pub uid: String,
    pub epoch: i64,
    pub issued_at: i64,
    pub opened_at: i64,
    pub until: i64,
    pub method: StepUpMethod,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StepUpRecord {
    uid: String,
    epoch: i64,
    issued_at: i64,
    opened_at: i64,
    until: i64,
    method: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMiss {
    Expired,
    Invalidated,
}

/// 窗口 TTL 被会话绝对到期截断。`sxp <= now` 时不能开窗。
#[must_use]
pub fn effective_ttl(step_up_ttl_secs: u64, sxp: i64, now: i64) -> Option<u64> {
    if sxp <= now {
        return None;
    }
    let remaining = u64::try_from(sxp - now).unwrap_or(u64::MAX);
    Some(step_up_ttl_secs.min(remaining).max(1))
}

/// 按分类上限与会话绝对到期共同收敛窗口 TTL。
#[must_use]
pub fn effective_category_ttl(
    category: Category,
    step_up_ttl_secs: u64,
    sxp: i64,
    now: i64,
) -> Option<u64> {
    effective_ttl(category.max_ttl_secs(step_up_ttl_secs), sxp, now)
}

fn require_sid(sid: &str) -> Result<(), String> {
    Uuid::parse_str(sid)
        .map(|_| ())
        .map_err(|_| "sid must be a UUID".to_string())
}

fn step_up_key(sid: &str) -> String {
    format!("admin:mfa_step_up:{sid}")
}

/// 独立 30 秒静默报文库提权窗口 Redis 键（绝不加入 [`Category::ALL`]）。
pub(crate) fn payload_read_key(sid: &str) -> String {
    format!("admin:mfa_payload_read:{sid}")
}

fn session_keys(sid: &str) -> Vec<String> {
    let mut keys = Vec::with_capacity(2 + Category::ALL.len());
    keys.push(step_up_key(sid));
    keys.push(payload_read_key(sid));
    keys.extend(
        Category::ALL
            .into_iter()
            .map(|category| category_step_up_key(sid, category)),
    );
    keys
}

fn category_step_up_key(sid: &str, category: Category) -> String {
    format!("admin:mfa_step_up:{sid}:{}", category.as_str())
}

fn encode_window(window: &StepUpWindow) -> Result<Vec<u8>, String> {
    let record = StepUpRecord {
        uid: window.uid.clone(),
        epoch: window.epoch,
        issued_at: window.issued_at,
        opened_at: window.opened_at,
        until: window.until,
        method: window.method.as_str().to_string(),
    };
    serde_json::to_vec(&record).map_err(|error| error.to_string())
}

fn decode_window(bytes: &[u8]) -> Result<StepUpWindow, String> {
    let record: StepUpRecord = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    let Some(method) = StepUpMethod::parse(&record.method) else {
        return Err("step-up record has an unknown method".to_string());
    };
    Ok(StepUpWindow {
        uid: record.uid,
        epoch: record.epoch,
        issued_at: record.issued_at,
        opened_at: record.opened_at,
        until: record.until,
        method,
    })
}

async fn write_window(
    redis: &RedisClient,
    key: &str,
    window: &StepUpWindow,
    ttl_secs: u64,
) -> Result<(), String> {
    if ttl_secs == 0 {
        return Err("step-up ttl must be positive".to_string());
    }
    let bytes = encode_window(window)?;
    redis
        .set_ex_bytes(key, &bytes, usize::try_from(ttl_secs).unwrap_or(usize::MAX))
        .await
        .map_err(|error| error.to_string())
}

async fn read_window(redis: &RedisClient, key: &str) -> Result<Option<StepUpWindow>, String> {
    let Some(bytes) = redis
        .get_bytes(key)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    decode_window(&bytes).map(Some)
}

/// 打开某一类的提权窗口。键为 `admin:mfa_step_up:{sid}:{category}`。
///
/// # Errors
///
/// `sid` 不是 UUID，`ttl_secs` 为 0，或 Redis 写入失败时返回错误。
pub async fn open_category_window(
    redis: &RedisClient,
    sid: &str,
    category: Category,
    window: &StepUpWindow,
    ttl_secs: u64,
) -> Result<(), String> {
    require_sid(sid)?;
    write_window(
        redis,
        &category_step_up_key(sid, category),
        window,
        ttl_secs,
    )
    .await
}

/// 读取某一类的提权窗口。
///
/// # Errors
///
/// Redis 读取失败或记录无法解析时返回错误。不存在的窗口返回 `Ok(None)`。
pub async fn load_category_window(
    redis: &RedisClient,
    sid: &str,
    category: Category,
) -> Result<Option<StepUpWindow>, String> {
    require_sid(sid)?;
    read_window(redis, &category_step_up_key(sid, category)).await
}

pub fn classify_window(
    window: &StepUpWindow,
    uid: &str,
    epoch: i64,
    now: i64,
) -> Result<(), WindowMiss> {
    if window.uid != uid || window.epoch != epoch {
        return Err(WindowMiss::Invalidated);
    }
    if now >= window.until {
        return Err(WindowMiss::Expired);
    }
    Ok(())
}

pub const PAYLOAD_READ_TTL_SECS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadReadGrant {
    pub expires_at: i64,
    pub remaining_secs: u64,
}

fn payload_mfa_required_response() -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({
            "success": false,
            "code": "PAYLOAD_MFA_REQUIRED",
            "error": "需要完成二次验证",
        })),
    )
        .into_response()
}

fn payload_redis_unavailable_response() -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        axum::Json(serde_json::json!({
            "success": false,
            "code": "SERVICE_UNAVAILABLE",
            "error": "服务暂不可用",
        })),
    )
        .into_response()
}

/// 授予静默 30 秒报文读取窗口（受会话绝对到期时间 `sxp` 截断）。
///
/// # Errors
///
/// `sid` 不是 UUID 或 Redis 写入失败时返回错误；若 `sxp <= now` 则返回 `Ok(None)`。
pub async fn grant_payload_read_window(
    redis: &RedisClient,
    sid: &str,
    uid: &str,
    auth_epoch: i64,
    sxp: i64,
    method: StepUpMethod,
) -> Result<Option<PayloadReadGrant>, String> {
    require_sid(sid)?;
    let now = chrono::Utc::now().timestamp();
    let Some(ttl) = effective_ttl(PAYLOAD_READ_TTL_SECS, sxp, now) else {
        return Ok(None);
    };
    let until = now.saturating_add(i64::try_from(ttl).unwrap_or(i64::MAX));
    let window = StepUpWindow {
        uid: uid.to_string(),
        epoch: auth_epoch,
        issued_at: now,
        opened_at: now,
        until,
        method,
    };
    write_window(redis, &payload_read_key(sid), &window, ttl).await?;
    Ok(Some(PayloadReadGrant {
        expires_at: until,
        remaining_secs: ttl,
    }))
}

/// 校验静默 30 秒报文读取窗口；缺失、过期或 `auth_epoch` 不一致统一返回不含 `category` 的 `403 PAYLOAD_MFA_REQUIRED`。
///
/// # Errors
///
/// 窗口无效/过期返回 403；Redis 故障返回 503。
pub async fn verify_payload_read_window(
    redis: &RedisClient,
    sid: &str,
    uid: &str,
    current_auth_epoch: i64,
) -> Result<(), Box<axum::response::Response>> {
    if require_sid(sid).is_err() {
        return Err(Box::new(payload_mfa_required_response()));
    }
    let key = payload_read_key(sid);
    let window = match read_window(redis, &key).await {
        Ok(Some(w)) => w,
        Ok(None) => return Err(Box::new(payload_mfa_required_response())),
        Err(_) => return Err(Box::new(payload_redis_unavailable_response())),
    };
    let now = chrono::Utc::now().timestamp();
    match classify_window(&window, uid, current_auth_epoch, now) {
        Ok(()) => Ok(()),
        Err(WindowMiss::Expired) => Err(Box::new(payload_mfa_required_response())),
        Err(WindowMiss::Invalidated) => {
            let _ = delete_if_match(redis, &key, &window.uid, window.epoch, "").await;
            Err(Box::new(payload_mfa_required_response()))
        }
    }
}

/// 只删除值仍等于本次读到的 uid + epoch 的那一条。
///
/// # Errors
///
/// Redis 失败时返回错误。
async fn delete_if_match(
    redis: &RedisClient,
    key: &str,
    uid: &str,
    epoch: i64,
    purpose: &str,
) -> Result<bool, String> {
    redis
        .invoke_script_bool(
            &DELETE_IF_MATCH,
            &[key.to_string()],
            &[uid.to_string(), epoch.to_string(), purpose.to_string()],
        )
        .await
        .map_err(|error| error.to_string())
}

/// 只删除这一类里值仍等于本次读到的 uid + epoch 的记录。
///
/// # Errors
///
/// `sid` 不是 UUID，或 Redis 失败时返回错误。
pub async fn delete_category_if_match(
    redis: &RedisClient,
    sid: &str,
    category: Category,
    uid: &str,
    epoch: i64,
) -> Result<bool, String> {
    require_sid(sid)?;
    delete_if_match(redis, &category_step_up_key(sid, category), uid, epoch, "").await
}

/// 按会话和分类无条件删除这一类窗口，不看 uid 和 epoch。
///
/// # Errors
///
/// `sid` 不是 UUID，或 Redis 删除失败时返回错误。
pub async fn close_category(
    redis: &RedisClient,
    sid: &str,
    category: Category,
) -> Result<(), String> {
    require_sid(sid)?;
    redis
        .del(&category_step_up_key(sid, category))
        .await
        .map_err(|error| error.to_string())
        .map(|_| ())
}

/// 结束全部六类窗口。
///
/// # Errors
///
/// `sid` 不是 UUID，或 Redis 删除失败时返回错误。
pub async fn close_all_categories(redis: &RedisClient, sid: &str) -> Result<(), String> {
    require_sid(sid)?;
    redis
        .del_multiple(&session_keys(sid))
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// 退出、提前锁定、刷新被拒时关闭本会话的六类窗口。失败只记日志。
pub async fn close_session(redis: &RedisClient, sid: &str) {
    if require_sid(sid).is_err() {
        warn!("refusing to close step-up session with a non-UUID sid");
        return;
    }
    if let Err(error) = close_all_categories(redis, sid).await {
        warn!("failed to close MFA step-up session: {error}");
    }
}

/// 某一类窗口对外展示的状态。`reason` 为 `None` 时序列化成 JSON null。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CategoryStatus {
    pub category: Category,
    pub active: bool,
    pub remaining_secs: i64,
    pub expires_at: Option<i64>,
    pub reason: Option<&'static str>,
}

#[must_use]
pub fn inactive_categories(reason: &'static str) -> [CategoryStatus; 6] {
    Category::ALL.map(|category| CategoryStatus {
        category,
        active: false,
        remaining_secs: 0,
        expires_at: None,
        reason: Some(reason),
    })
}

#[must_use]
pub fn assess_category(
    category: Category,
    window: Option<&StepUpWindow>,
    uid: &str,
    epoch: i64,
    now: i64,
) -> CategoryStatus {
    let Some(window) = window else {
        return CategoryStatus {
            category,
            active: false,
            remaining_secs: 0,
            expires_at: None,
            reason: Some("none"),
        };
    };
    match classify_window(window, uid, epoch, now) {
        Ok(()) => CategoryStatus {
            category,
            active: true,
            remaining_secs: remaining_secs(window.until, now),
            expires_at: Some(window.until),
            reason: None,
        },
        Err(WindowMiss::Expired) => CategoryStatus {
            category,
            active: false,
            remaining_secs: 0,
            expires_at: None,
            reason: Some("expired"),
        },
        Err(WindowMiss::Invalidated) => CategoryStatus {
            category,
            active: false,
            remaining_secs: 0,
            expires_at: None,
            reason: Some("invalidated"),
        },
    }
}

#[must_use]
pub fn category_status_body(
    status: &CategoryStatus,
    expires_at: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "category": status.category.as_str(),
        "active": status.active,
        "remaining_secs": status.remaining_secs,
        "expires_at": expires_at,
        "reason": status.reason,
    })
}

#[must_use]
pub fn retry_after(
    until: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> i64 {
    (until - now).num_seconds().max(0)
}

#[must_use]
pub fn remaining_secs(until: i64, now: i64) -> i64 {
    until.saturating_sub(now).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_is_truncated_by_session_expiry() {
        assert_eq!(effective_ttl(900, 1_000, 400), Some(600));
        assert_eq!(effective_ttl(900, 2_000, 400), Some(900));
        assert_eq!(effective_ttl(900, 400, 400), None);
        assert_eq!(effective_ttl(900, 399, 400), None);
        assert_eq!(
            effective_category_ttl(Category::Admin, 900, 2_000, 400),
            Some(300)
        );
        assert_eq!(
            effective_category_ttl(Category::Platform, 900, 2_000, 400),
            Some(300)
        );
        assert_eq!(
            effective_category_ttl(Category::Certificate, 900, 2_000, 400),
            Some(900)
        );
    }

    #[test]
    fn window_match_rules() {
        let window = StepUpWindow {
            uid: "user".to_string(),
            epoch: 3,
            issued_at: 10,
            opened_at: 10,
            until: 20,
            method: StepUpMethod::Totp,
        };
        assert!(classify_window(&window, "user", 3, 19).is_ok());
        assert_eq!(
            classify_window(&window, "user", 3, 20),
            Err(WindowMiss::Expired)
        );
        assert_eq!(
            classify_window(&window, "other", 3, 15),
            Err(WindowMiss::Invalidated)
        );
        assert_eq!(
            classify_window(&window, "user", 4, 15),
            Err(WindowMiss::Invalidated)
        );
    }

    #[test]
    fn close_session_sweeps_category_keys() {
        let sid = "00000000-0000-4000-8000-000000000001";
        let keys = session_keys(sid);
        assert_eq!(keys.len(), 2 + Category::ALL.len());
        assert!(keys.contains(&format!("admin:mfa_step_up:{sid}")));
        assert!(keys.contains(&format!("admin:mfa_payload_read:{sid}")));
        assert!(keys.contains(&format!("admin:mfa_step_up:{sid}:certificate")));
        assert_eq!(
            keys.iter()
                .filter(|key| key.ends_with(":certificate"))
                .count(),
            1
        );
        assert!(Category::parse("certificate_issue").is_none());
    }

    #[test]
    fn payload_read_window_ttl_is_capped_at_30_and_sxp() {
        assert_eq!(effective_ttl(PAYLOAD_READ_TTL_SECS, 1_012, 1_000), Some(12));
        assert_eq!(effective_ttl(PAYLOAD_READ_TTL_SECS, 2_000, 1_000), Some(30));
        assert_eq!(effective_ttl(PAYLOAD_READ_TTL_SECS, 1_000, 1_000), None);
        assert_eq!(effective_ttl(PAYLOAD_READ_TTL_SECS, 999, 1_000), None);
    }

    #[test]
    fn inactive_categories_keep_fixed_order_and_null_expiry() {
        let items = inactive_categories("invalidated");
        assert_eq!(
            items.map(|item| item.category.as_str()),
            ["certificate", "admin", "mfa", "key", "finance", "platform",]
        );
        assert!(items.iter().all(|item| {
            !item.active
                && item.remaining_secs == 0
                && item.expires_at.is_none()
                && item.reason == Some("invalidated")
        }));
        let body = category_status_body(&items[0], None);
        assert_eq!(body["category"], "certificate");
        assert!(body["expires_at"].is_null());
        assert_eq!(body["reason"], "invalidated");
    }

    #[test]
    fn active_category_reports_null_reason_and_does_not_affect_another() {
        let certificate = StepUpWindow {
            uid: "user".to_string(),
            epoch: 1,
            issued_at: 10,
            opened_at: 10,
            until: 100,
            method: StepUpMethod::Totp,
        };
        let admin = StepUpWindow {
            uid: "user".to_string(),
            epoch: 2,
            issued_at: 10,
            opened_at: 10,
            until: 80,
            method: StepUpMethod::BackupCode,
        };
        let open = assess_category(Category::Certificate, Some(&certificate), "user", 1, 10);
        assert!(open.active);
        assert_eq!(open.reason, None);
        assert_eq!(open.remaining_secs, 90);
        assert_eq!(open.expires_at, Some(100));
        let body = category_status_body(&open, Some("2020-01-01T00:00:00Z"));
        assert!(body["reason"].is_null());
        assert_eq!(body["expires_at"], "2020-01-01T00:00:00Z");
        let stale = assess_category(Category::Certificate, Some(&certificate), "user", 2, 10);
        assert_eq!(stale.reason, Some("invalidated"));
        assert!(!stale.active);
        let other = assess_category(Category::Admin, Some(&admin), "user", 2, 10);
        assert!(other.active);
        assert_eq!(other.category, Category::Admin);
        assert_eq!(
            assess_category(Category::Key, None, "user", 2, 10).reason,
            Some("none")
        );
    }

    #[test]
    fn category_strings_round_trip_and_reject_fresh_names() {
        let parsed: Vec<_> = Category::ALL
            .into_iter()
            .map(|category| Category::parse(category.as_str()))
            .collect();
        assert_eq!(parsed, Category::ALL.map(Some).to_vec());
        assert_eq!(
            Category::ALL.map(Category::as_str),
            ["certificate", "admin", "mfa", "key", "finance", "platform",]
        );
        assert!(Category::parse("").is_none());
        assert!(Category::parse("nope").is_none());
        assert!(Category::parse("certificate_issue").is_none());
        assert!(Category::parse("Certificate").is_none());
    }

    #[test]
    fn category_keys_do_not_collide_with_the_legacy_window() {
        let sid = "00000000-0000-4000-8000-000000000001";
        let legacy = step_up_key(sid);
        let keys: Vec<_> = Category::ALL
            .into_iter()
            .map(|category| category_step_up_key(sid, category))
            .collect();
        assert_eq!(
            keys,
            vec![
                format!("admin:mfa_step_up:{sid}:certificate"),
                format!("admin:mfa_step_up:{sid}:admin"),
                format!("admin:mfa_step_up:{sid}:mfa"),
                format!("admin:mfa_step_up:{sid}:key"),
                format!("admin:mfa_step_up:{sid}:finance"),
                format!("admin:mfa_step_up:{sid}:platform"),
            ]
        );
        assert!(keys.iter().all(|key| key != &legacy));
        assert_eq!(legacy, format!("admin:mfa_step_up:{sid}"));
    }

    async fn read_resp_args<R>(reader: &mut R) -> Option<Vec<Vec<u8>>>
    where
        R: tokio::io::AsyncBufRead + Unpin,
    {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};

        let mut line = String::new();
        if reader.read_line(&mut line).await.ok()? == 0 {
            return None;
        }
        let count: usize = line.trim_end().strip_prefix('*')?.parse().ok()?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            line.clear();
            reader.read_line(&mut line).await.ok()?;
            let len: usize = line.trim_end().strip_prefix('$')?.parse().ok()?;
            let mut buf = vec![0u8; len + 2];
            reader.read_exact(&mut buf).await.ok()?;
            buf.truncate(len);
            items.push(buf);
        }
        Some(items)
    }

    async fn stateful_step_up_mock_redis() -> (RedisClient, tokio::task::JoinHandle<()>) {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncWriteExt;

        let store: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind step-up mock redis");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let store = Arc::clone(&store);
                tokio::spawn(async move {
                    let (rd, mut wr) = socket.into_split();
                    let mut reader = tokio::io::BufReader::new(rd);
                    while let Some(args) = read_resp_args(&mut reader).await {
                        let cmd = args
                            .first()
                            .map_or_default(|b| String::from_utf8_lossy(b).into_owned());
                        let reply: Vec<u8> = if cmd.eq_ignore_ascii_case("HELLO") {
                            b"-NOPROTO unsupported protocol version\r\n".to_vec()
                        } else if cmd.eq_ignore_ascii_case("PING") {
                            b"+PONG\r\n".to_vec()
                        } else if cmd.eq_ignore_ascii_case("SET") && args.len() >= 3 {
                            let key = String::from_utf8_lossy(&args[1]).into_owned();
                            store.lock().expect("lock").insert(key, args[2].clone());
                            b"+OK\r\n".to_vec()
                        } else if cmd.eq_ignore_ascii_case("SETEX") && args.len() >= 4 {
                            let key = String::from_utf8_lossy(&args[1]).into_owned();
                            store.lock().expect("lock").insert(key, args[3].clone());
                            b"+OK\r\n".to_vec()
                        } else if cmd.eq_ignore_ascii_case("GET") && args.len() >= 2 {
                            let key = String::from_utf8_lossy(&args[1]).into_owned();
                            let maybe = store.lock().expect("lock").get(&key).cloned();
                            if let Some(val) = maybe {
                                let mut out = format!("${}\r\n", val.len()).into_bytes();
                                out.extend_from_slice(&val);
                                out.extend_from_slice(b"\r\n");
                                out
                            } else {
                                b"$-1\r\n".to_vec()
                            }
                        } else if cmd.eq_ignore_ascii_case("EVALSHA") && args.len() >= 6 {
                            // DELETE_IF_MATCH: EVALSHA <sha> 1 <key> <uid> <epoch> <purpose>
                            let key = String::from_utf8_lossy(&args[3]).into_owned();
                            let uid = String::from_utf8_lossy(&args[4]).into_owned();
                            let epoch = String::from_utf8_lossy(&args[5]).parse::<i64>().ok();
                            let mut guard = store.lock().expect("lock");
                            let matched = guard.get(&key).is_some_and(|raw| {
                                serde_json::from_slice::<serde_json::Value>(raw).is_ok_and(|obj| {
                                    obj["uid"].as_str() == Some(uid.as_str())
                                        && epoch.is_some_and(|e| obj["epoch"].as_i64() == Some(e))
                                })
                            });
                            if matched {
                                guard.remove(&key);
                                b":1\r\n".to_vec()
                            } else {
                                b":0\r\n".to_vec()
                            }
                        } else {
                            b"+OK\r\n".to_vec()
                        };
                        if wr.write_all(&reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let redis = RedisClient::connect(&format!("redis://{addr}"))
            .await
            .expect("connect step-up mock redis");
        (redis, handle)
    }

    async fn read_json_body(resp: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json")
    }

    async fn assert_payload_mfa_required(resp: axum::response::Response) {
        assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);
        let body = read_json_body(resp).await;
        assert_eq!(body["code"], "PAYLOAD_MFA_REQUIRED");
        assert!(body.get("category").is_none());
    }

    #[tokio::test]
    async fn payload_read_window_grant_and_verify_against_mock_redis() {
        let (redis, redis_task) = stateful_step_up_mock_redis().await;
        let sid = "00000000-0000-4000-8000-000000000011";
        let now = chrono::Utc::now().timestamp();

        // 1. Missing window -> 403 PAYLOAD_MFA_REQUIRED without category field.
        let missing_err = verify_payload_read_window(&redis, sid, "user-1", 3)
            .await
            .expect_err("missing window must return 403");
        assert_payload_mfa_required(*missing_err).await;

        // 2. Expired session (sxp <= now) -> grant returns Ok(None) and writes nothing.
        assert!(
            grant_payload_read_window(&redis, sid, "user-1", 3, now, StepUpMethod::Totp)
                .await
                .expect("sxp=now ok")
                .is_none()
        );
        assert!(
            verify_payload_read_window(&redis, sid, "user-1", 3)
                .await
                .is_err()
        );

        // 3. Valid grant (sxp > now + 30) -> verify succeeds for matching uid & epoch.
        let grant =
            grant_payload_read_window(&redis, sid, "user-1", 3, now + 120, StepUpMethod::Totp)
                .await
                .expect("grant ok")
                .expect("grant some");
        assert_eq!(grant.remaining_secs, PAYLOAD_READ_TTL_SECS);
        verify_payload_read_window(&redis, sid, "user-1", 3)
            .await
            .expect("matching uid+epoch must pass");

        // 4. Non-UUID sid rejected.
        assert!(
            grant_payload_read_window(
                &redis,
                "not-a-uuid",
                "user-1",
                1,
                now + 60,
                StepUpMethod::Totp
            )
            .await
            .is_err()
        );
        assert!(
            verify_payload_read_window(&redis, "not-a-uuid", "user-1", 1)
                .await
                .is_err()
        );

        redis_task.abort();
    }

    #[tokio::test]
    async fn payload_read_window_invalidates_on_mismatch_and_expiry() {
        let (redis, redis_task) = stateful_step_up_mock_redis().await;
        let sid = "00000000-0000-4000-8000-000000000012";
        let now = chrono::Utc::now().timestamp();

        // 1. Auth epoch mismatch -> 403 PAYLOAD_MFA_REQUIRED AND invalidates window in Redis.
        grant_payload_read_window(&redis, sid, "user-1", 3, now + 120, StepUpMethod::Totp)
            .await
            .expect("grant ok")
            .expect("grant some");
        let epoch_err = verify_payload_read_window(&redis, sid, "user-1", 4)
            .await
            .expect_err("epoch mismatch must fail");
        assert_payload_mfa_required(*epoch_err).await;
        assert!(
            verify_payload_read_window(&redis, sid, "user-1", 3)
                .await
                .is_err(),
            "mismatch must delete invalidated window via DELETE_IF_MATCH"
        );

        // 2. uid mismatch -> 403 PAYLOAD_MFA_REQUIRED AND invalidates window in Redis.
        grant_payload_read_window(
            &redis,
            sid,
            "user-1",
            5,
            now + 120,
            StepUpMethod::BackupCode,
        )
        .await
        .expect("re-grant")
        .expect("some");
        let uid_err = verify_payload_read_window(&redis, sid, "user-2", 5)
            .await
            .expect_err("uid mismatch must fail");
        assert_payload_mfa_required(*uid_err).await;
        assert!(
            verify_payload_read_window(&redis, sid, "user-1", 5)
                .await
                .is_err(),
            "uid mismatch must delete invalidated window"
        );

        // 3. Expired window in Redis -> 403 PAYLOAD_MFA_REQUIRED.
        let expired_win = StepUpWindow {
            uid: "user-1".to_string(),
            epoch: 5,
            issued_at: now - 60,
            opened_at: now - 60,
            until: now - 1,
            method: StepUpMethod::Totp,
        };
        write_window(&redis, &payload_read_key(sid), &expired_win, 60)
            .await
            .expect("seed expired window");
        let exp_err = verify_payload_read_window(&redis, sid, "user-1", 5)
            .await
            .expect_err("expired window must fail");
        assert_payload_mfa_required(*exp_err).await;

        redis_task.abort();
    }
}
