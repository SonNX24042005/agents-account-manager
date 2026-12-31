use crate::models::Account;
use crate::proxy::model_detector::TargetModelCategory;
use crate::proxy::quota::QuotaFetcher;
use crate::proxy::selection::Agent;
use anyhow::{bail, Result};
use chrono::{DateTime, Duration, Utc};
use reqwest::{Client, StatusCode};
use serde_json::json;
use std::sync::{OnceLock, RwLock};
use std::time::{Duration as StdDuration, Instant};

const ANTIGRAVITY_CLI_USER_AGENT: &str =
    "antigravity/cli/1.4.0 (aidev_client; os_type=linux; arch=amd64; auth_method=consumer)";
const STATIC_ANTIGRAVITY_WARMUP_MODELS: &[&str] = &[
    "gemini-3.5-flash-lite",
    "gemini-3.8-flash-low",
    "gemini-3-flash",
];
const DISCOVERED_MODEL_TTL: StdDuration = StdDuration::from_secs(6 * 3600);

static DISCOVERED_WARMUP_MODEL: OnceLock<RwLock<Option<(String, Instant)>>> = OnceLock::new();

fn cached_discovered_model() -> Option<String> {
    let lock = DISCOVERED_WARMUP_MODEL.get_or_init(|| RwLock::new(None));
    let guard = lock.read().ok()?;
    let (model, cached_at) = guard.as_ref()?;
    if cached_at.elapsed() < DISCOVERED_MODEL_TTL {
        Some(model.clone())
    } else {
        None
    }
}

fn store_discovered_model(model: String) {
    let lock = DISCOVERED_WARMUP_MODEL.get_or_init(|| RwLock::new(None));
    if let Ok(mut guard) = lock.write() {
        *guard = Some((model, Instant::now()));
    }
}

enum WarmupAttempt {
    Succeeded,
    AuthFailed(String),
    ModelUnsupported(String),
    OtherError(String),
}

pub struct WarmupService;

impl WarmupService {
    /// Kiểm tra tài khoản Antigravity có đủ điều kiện kích hoạt đếm ngược 5 giờ hay không:
    /// - Không có lỗi xác thực/quota đang tồn tại
    /// - Nhóm Gemini có cửa sổ 5 giờ thực sự (bỏ qua tài khoản chỉ có hạn ngạch tuần)
    /// - Hạn ngạch tuần vẫn còn (> 0%)
    /// - Hạn ngạch 5 giờ đang ở mức 100% và CHƯA bắt đầu đếm ngược thực sự
    /// - Chưa từng được kích hoạt thành công trong vòng 5 giờ qua
    pub fn is_antigravity_eligible(account: &Account, now: DateTime<Utc>) -> bool {
        if account.last_error.is_some() {
            return false;
        }

        // Hạn ngạch tuần phải còn (> 0%)
        if !account.has_available_weekly_quota_for_category(TargetModelCategory::Gemini) {
            return false;
        }

        // Chỉ warmup khi nhóm Gemini có bucket 5h thực sự
        let Some(gemini_group) = account.find_quota_group_for_category(TargetModelCategory::Gemini)
        else {
            return false;
        };
        let Some(five_h_bucket) = gemini_group.get_explicit_5h_bucket() else {
            return false;
        };

        // Hạn ngạch 5 giờ phải đạt 100% và chưa đang đếm ngược
        if five_h_bucket.effective_percentage() < 100.0 {
            return false;
        }
        if five_h_bucket.is_actively_counting_down_5h(now) {
            return false;
        }

        // Chưa kích hoạt trong vòng 5 giờ qua
        if let Some(last_warmup) = account.last_warmup_at {
            if now - last_warmup < Duration::hours(5) {
                return false;
            }
        }

        true
    }

    async fn try_antigravity_model(
        client: &Client,
        access_token: &str,
        model: &str,
        email: &str,
    ) -> WarmupAttempt {
        let endpoints = [
            "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse",
            "https://cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse",
        ];

        let payload = json!({
            "project": "aicode-consumers",
            "model": model,
            "request": {
                "contents": [
                    {
                        "role": "user",
                        "parts": [{"text": "ping"}]
                    }
                ],
                "generationConfig": {
                    "maxOutputTokens": 1
                }
            }
        });

        let mut last_err = String::new();
        let mut saw_model_unsupported = false;

        for url in endpoints {
            let res = client
                .post(url)
                .bearer_auth(access_token)
                .header("Content-Type", "application/json")
                .header("User-Agent", ANTIGRAVITY_CLI_USER_AGENT)
                .timeout(StdDuration::from_secs(12))
                .json(&payload)
                .send()
                .await;

            match res {
                Ok(resp) if resp.status().is_success() => {
                    // Đọc phản hồi SSE để máy chủ hoàn tất và ghi nhận điểm neo cửa sổ 5 giờ
                    let _ = tokio::time::timeout(StdDuration::from_secs(10), resp.bytes()).await;
                    tracing::info!(
                        "[Warmup] Đã kích hoạt bộ đếm 5 giờ cho tài khoản Antigravity ({}) qua mô hình {}",
                        email,
                        model
                    );
                    return WarmupAttempt::Succeeded;
                }
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().await.unwrap_or_default();
                    let snippet: String = body.chars().take(180).collect();
                    last_err = format!("HTTP {} ({}): {}", status.as_u16(), model, snippet);
                    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                        return WarmupAttempt::AuthFailed(last_err);
                    }
                    if matches!(status, StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST) {
                        saw_model_unsupported = true;
                        break;
                    }
                }
                Err(err) => {
                    last_err = format!("Lỗi kết nối ({}): {}", model, err);
                }
            }
        }

        if saw_model_unsupported {
            WarmupAttempt::ModelUnsupported(last_err)
        } else {
            WarmupAttempt::OtherError(last_err)
        }
    }

    /// Gửi yêu cầu 1 token siêu nhẹ qua API Google Cloud Code để kích hoạt cửa sổ 5 giờ bắt đầu đếm ngược.
    pub async fn warmup_antigravity(
        client: &Client,
        access_token: &str,
        email: &str,
    ) -> Result<()> {
        let mut models_to_try: Vec<String> = Vec::new();
        if let Some(cached) = cached_discovered_model() {
            models_to_try.push(cached);
        }
        for &m in STATIC_ANTIGRAVITY_WARMUP_MODELS {
            if !models_to_try.iter().any(|existing| existing == m) {
                models_to_try.push(m.to_string());
            }
        }

        let mut last_err = String::new();
        let mut needs_discovery = false;

        for model in &models_to_try {
            match Self::try_antigravity_model(client, access_token, model, email).await {
                WarmupAttempt::Succeeded => return Ok(()),
                WarmupAttempt::AuthFailed(err) => {
                    bail!("Warmup Antigravity bị từ chối xác thực ({}): {}", email, err);
                }
                WarmupAttempt::ModelUnsupported(err) => {
                    needs_discovery = true;
                    last_err = err;
                }
                WarmupAttempt::OtherError(err) => {
                    last_err = err;
                }
            }
        }

        // Nếu toàn bộ mô hình tĩnh bị Google thay tên/gỡ bỏ -> tự dò mô hình siêu nhẹ mới 1 lần và lưu cache
        if needs_discovery {
            if let Some(discovered) =
                QuotaFetcher::discover_lightweight_gemini_model(client, access_token).await
            {
                if !models_to_try.iter().any(|m| m == &discovered) {
                    if let WarmupAttempt::Succeeded =
                        Self::try_antigravity_model(client, access_token, &discovered, email).await
                    {
                        store_discovered_model(discovered);
                        return Ok(());
                    }
                }
            }
        }

        bail!(
            "Không thể gửi yêu cầu kích hoạt 5 giờ cho tài khoản Antigravity ({}): {}",
            email,
            last_err
        )
    }

    /// Kiểm tra tài khoản Codex hoặc Claude có đủ điều kiện kích hoạt đếm ngược 5 giờ hay không:
    pub fn is_native_eligible(
        _agent: Agent,
        quota_groups: &[crate::models::account::QuotaGroupInfo],
        last_warmup_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> bool {
        let mut five_h_pct = None;
        let mut weekly_pct = None;

        for group in quota_groups {
            for bucket in &group.buckets {
                if bucket.is_5h() {
                    five_h_pct = Some(bucket.effective_percentage());
                } else if bucket.is_weekly() {
                    weekly_pct = Some(bucket.effective_percentage());
                }
            }
        }

        // Hạn ngạch 5 giờ phải đạt 100%
        let Some(five_h) = five_h_pct else {
            return false;
        };
        if five_h < 100.0 {
            return false;
        }

        // Hạn ngạch tuần phải còn (> 0%)
        let Some(weekly) = weekly_pct else {
            return false;
        };
        if weekly <= 0.0 {
            return false;
        }

        // Chưa kích hoạt trong vòng 5 giờ qua
        if let Some(last_warmup) = last_warmup_at {
            if now - last_warmup < Duration::hours(5) {
                return false;
            }
        }

        true
    }

    /// Gửi câu hỏi đơn giản qua API ChatGPT Codex để kích hoạt cửa sổ 5 giờ bắt đầu đếm ngược.
    pub async fn warmup_codex(client: &Client, access_token: &str, email: &str) -> Result<()> {
        let url = "https://chatgpt.com/backend-api/codex/responses";
        let payload = json!({
            "model": "gpt-5.6-luna",
            "input": [{"role": "user", "content": "ping"}],
            "store": false,
            "stream": true
        });

        let res = client
            .post(url)
            .bearer_auth(access_token)
            .header("Content-Type", "application/json")
            .header("User-Agent", "codex-cli/0.154.0")
            .timeout(std::time::Duration::from_secs(10))
            .json(&payload)
            .send()
            .await?;

        if res.status().is_success() {
            // Đọc trọn vẹn luồng dữ liệu phản hồi để máy chủ OpenAI hoàn tất suy luận và ghi nhận điểm neo hạn ngạch
            let _ = tokio::time::timeout(std::time::Duration::from_secs(15), res.bytes()).await;
            tracing::info!(
                "[Warmup] Đã kích hoạt bộ đếm 5 giờ cho tài khoản Codex ({}) qua mô hình gpt-5.6-luna",
                email
            );
            Ok(())
        } else {
            let status = res.status();
            let body = res.text().await.unwrap_or_default();
            bail!("Codex warmup failed ({}): {}", status, body)
        }
    }

    /// Gửi câu hỏi đơn giản qua API Anthropic Messages để kích hoạt cửa sổ 5 giờ bắt đầu đếm ngược.
    pub async fn warmup_claude(client: &Client, access_token: &str, email: &str) -> Result<()> {
        let url = "https://api.anthropic.com/v1/messages";
        let payload = json!({
            "model": "claude-3-5-haiku-20241022",
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "ping"}]
        });

        let res = client
            .post(url)
            .bearer_auth(access_token)
            .header("Content-Type", "application/json")
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("User-Agent", super::agents::CLAUDE_CODE_USER_AGENT)
            .timeout(std::time::Duration::from_secs(10))
            .json(&payload)
            .send()
            .await?;

        if res.status().is_success() {
            tracing::info!(
                "[Warmup] Đã kích hoạt bộ đếm 5 giờ cho tài khoản Claude ({}) qua mô hình claude-3-5-haiku",
                email
            );
            Ok(())
        } else {
            let status = res.status();
            let body = res.text().await.unwrap_or_default();
            bail!("Claude warmup failed ({}): {}", status, body)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::account::{QuotaBucketInfo, QuotaGroupInfo};

    #[test]
    fn test_warmup_eligibility() {
        let now = Utc::now();
        let groups = vec![QuotaGroupInfo {
            name: "Codex".into(),
            buckets: vec![
                QuotaBucketInfo {
                    window: "FIVE_HOUR".into(),
                    remaining_percentage: 100.0,
                    reset_time: None,
                },
                QuotaBucketInfo {
                    window: "WEEKLY".into(),
                    remaining_percentage: 50.0,
                    reset_time: None,
                },
            ],
        }];

        // Eligible when fresh
        assert!(WarmupService::is_native_eligible(Agent::Codex, &groups, None, now));

        // Ineligible when warmed up 1 hour ago
        assert!(!WarmupService::is_native_eligible(
            Agent::Codex,
            &groups,
            Some(now - Duration::hours(1)),
            now
        ));

        // Eligible when warmed up 6 hours ago
        assert!(WarmupService::is_native_eligible(
            Agent::Codex,
            &groups,
            Some(now - Duration::hours(6)),
            now
        ));

        // Ineligible when 5h quota is below 100%
        let mut depleted_5h = groups.clone();
        depleted_5h[0].buckets[0].remaining_percentage = 90.0;
        assert!(!WarmupService::is_native_eligible(Agent::Codex, &depleted_5h, None, now));

        // Ineligible when weekly quota is 0%
        let mut depleted_weekly = groups.clone();
        depleted_weekly[0].buckets[1].remaining_percentage = 0.0;
        assert!(!WarmupService::is_native_eligible(Agent::Codex, &depleted_weekly, None, now));
    }

    #[test]
    fn test_antigravity_warmup_eligibility() {
        let now = Utc::now();
        let mut acc = Account::new(
            "test@example.com".into(),
            "tok".into(),
            "ref".into(),
            3600,
        );
        acc.quota_groups = vec![QuotaGroupInfo {
            name: "Gemini Models".into(),
            buckets: vec![
                QuotaBucketInfo {
                    window: "5h".into(),
                    remaining_percentage: 100.0,
                    reset_time: None,
                },
                QuotaBucketInfo {
                    window: "weekly".into(),
                    remaining_percentage: 80.0,
                    reset_time: None,
                },
            ],
        }];

        // Eligible when fresh
        assert!(WarmupService::is_antigravity_eligible(&acc, now));

        // Ineligible when warmed up 2 hours ago
        acc.last_warmup_at = Some(now - Duration::hours(2));
        assert!(!WarmupService::is_antigravity_eligible(&acc, now));

        // Eligible when warmed up 5.5 hours ago
        acc.last_warmup_at = Some(now - Duration::hours(5) - Duration::minutes(30));
        assert!(WarmupService::is_antigravity_eligible(&acc, now));

        // Ineligible when 5h quota is below 100%
        acc.last_warmup_at = None;
        acc.quota_groups[0].buckets[0].remaining_percentage = 95.0;
        assert!(!WarmupService::is_antigravity_eligible(&acc, now));

        // Ineligible when weekly quota is 0%
        acc.quota_groups[0].buckets[0].remaining_percentage = 100.0;
        acc.quota_groups[0].buckets[1].remaining_percentage = 0.0;
        assert!(!WarmupService::is_antigravity_eligible(&acc, now));

        // Eligible when 5h bucket has rolling placeholder (now + 5h)
        acc.quota_groups[0].buckets[1].remaining_percentage = 80.0;
        acc.quota_groups[0].buckets[0].reset_time = Some((now + Duration::hours(5)).to_rfc3339());
        assert!(WarmupService::is_antigravity_eligible(&acc, now));

        // Ineligible when 5h bucket is already actively counting down (e.g. 4h remaining)
        acc.quota_groups[0].buckets[0].reset_time = Some((now + Duration::hours(4)).to_rfc3339());
        assert!(!WarmupService::is_antigravity_eligible(&acc, now));

        // Ineligible when account has active error
        acc.quota_groups[0].buckets[0].reset_time = None;
        acc.last_error = Some("Token hết hạn".into());
        assert!(!WarmupService::is_antigravity_eligible(&acc, now));

        // Ineligible for weekly-only Gemini accounts (no explicit 5h bucket)
        acc.last_error = None;
        acc.quota_groups[0].buckets = vec![QuotaBucketInfo {
            window: "weekly".into(),
            remaining_percentage: 100.0,
            reset_time: Some((now + Duration::days(7)).to_rfc3339()),
        }];
        assert!(!WarmupService::is_antigravity_eligible(&acc, now));
    }
}
