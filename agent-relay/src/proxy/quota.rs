use crate::models::account::{QuotaBucketInfo, QuotaGroupInfo};
use futures_util::StreamExt;
use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::time::Duration;

const ANTIGRAVITY_CLI_USER_AGENT: &str =
    "antigravity/cli/1.4.0 (aidev_client; os_type=linux; arch=amd64; auth_method=consumer)";
const QUOTA_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);

#[allow(dead_code)]
pub struct QuotaFetcher;

#[allow(dead_code)]
impl QuotaFetcher {
    /// Lấy hạn ngạch gọn nhẹ: ưu tiên gọi duy nhất `retrieveUserQuotaSummary` (~1KB)
    /// thay vì gọi kèm `fetchAvailableModels` (~100KB+) ở mỗi chu kỳ.
    /// Chỉ fallback sang `fetchAvailableModels` khi `retrieveUserQuotaSummary` không trả dữ liệu.
    pub async fn fetch_account_quota_full(
        client: &Client,
        access_token: &str,
    ) -> (Option<f64>, Vec<QuotaGroupInfo>) {
        let groups = Self::fetch_quota_groups(client, access_token).await;
        if !groups.is_empty() {
            let overall_pct = Self::compute_overall_quota_from_groups(&groups);
            return (overall_pct, groups);
        }

        let overall_pct = Self::fetch_overall_quota(client, access_token).await;
        (overall_pct, groups)
    }

    pub fn compute_overall_quota_from_groups(groups: &[QuotaGroupInfo]) -> Option<f64> {
        groups
            .iter()
            .map(|g| g.calculate_score(100.0))
            .reduce(f64::min)
            .map(|pct| pct.round())
    }

    /// Lấy tên gói tài khoản Antigravity (ví dụ: Google AI Ultra, Google AI Pro, Free, Standard)
    /// từ endpoint `v1internal:loadCodeAssist`. Nên cache dài hạn để tránh gọi thừa.
    pub async fn fetch_account_plan(client: &Client, access_token: &str) -> Option<String> {
        let ep_urls = [
            "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
            "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
        ];
        let payload = serde_json::json!({
            "metadata": {
                "ideType": "ANTIGRAVITY"
            }
        });

        for url in ep_urls {
            let res = client
                .post(url)
                .bearer_auth(access_token)
                .header("User-Agent", ANTIGRAVITY_CLI_USER_AGENT)
                .timeout(QUOTA_REQUEST_TIMEOUT)
                .json(&payload)
                .send()
                .await;

            let Ok(resp) = res else {
                continue;
            };
            if matches!(resp.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                return None;
            }
            if !resp.status().is_success() {
                continue;
            }
            if let Some(json_data) = Self::read_limited_json(resp, 512 * 1024).await {
                if let Some(plan) = Self::parse_plan_name(&json_data) {
                    return Some(plan);
                }
            }
        }

        None
    }

    pub fn parse_plan_name(json_data: &Value) -> Option<String> {
        // Ưu tiên paidTier nếu có (ví dụ: g1-ultra-tier / "Google AI Ultra", g1-pro-tier / "Google AI Pro")
        if let Some(paid) = json_data.get("paidTier").filter(|v| v.is_object()) {
            if let Some(plan) = Self::normalize_tier_object(paid) {
                return Some(plan);
            }
        }

        // Fallback sang currentTier (ví dụ: free-tier -> "Free", standard-tier -> "Standard")
        if let Some(current) = json_data.get("currentTier").filter(|v| v.is_object()) {
            if let Some(plan) = Self::normalize_tier_object(current) {
                return Some(plan);
            }
        }

        None
    }

    fn normalize_tier_object(tier: &Value) -> Option<String> {
        let id = tier
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let name = tier
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let id_lower = id.to_lowercase();

        // Một số gói free có name = "Antigravity" (không phân biệt được gói), nên kiểm tra id trước
        if id_lower == "free-tier" || id_lower == "legacy-tier" || id_lower.starts_with("free") {
            return Some("Free".to_string());
        }
        if id_lower == "g1-ultra-tier" || id_lower.contains("ultra") {
            return Some(if !name.is_empty() && !name.eq_ignore_ascii_case("antigravity") {
                name.to_string()
            } else {
                "Google AI Ultra".to_string()
            });
        }
        if id_lower == "g1-pro-tier" || id_lower.contains("pro") {
            return Some(if !name.is_empty() && !name.eq_ignore_ascii_case("antigravity") {
                name.to_string()
            } else {
                "Google AI Pro".to_string()
            });
        }
        if id_lower == "standard-tier" || id_lower.contains("standard") {
            return Some(if !name.is_empty() && !name.eq_ignore_ascii_case("antigravity") {
                name.to_string()
            } else {
                "Standard".to_string()
            });
        }
        if id_lower.contains("enterprise") {
            return Some(if !name.is_empty() && !name.eq_ignore_ascii_case("antigravity") {
                name.to_string()
            } else {
                "Enterprise".to_string()
            });
        }

        if !name.is_empty() && !name.eq_ignore_ascii_case("antigravity") {
            return Some(name.to_string());
        }
        if !id.is_empty() {
            return Some(id.to_string());
        }

        None
    }

    /// Tự động phát hiện mô hình Gemini siêu nhẹ khả dụng từ `fetchAvailableModels`
    /// để phục vụ fallback warmup khi các tên mô hình tĩnh bị Google thay đổi.
    pub async fn discover_lightweight_gemini_model(
        client: &Client,
        access_token: &str,
    ) -> Option<String> {
        let ep_urls = [
            "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels",
            "https://cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels",
        ];

        for url in ep_urls {
            let res = client
                .post(url)
                .bearer_auth(access_token)
                .header("User-Agent", ANTIGRAVITY_CLI_USER_AGENT)
                .timeout(QUOTA_REQUEST_TIMEOUT)
                .json(&serde_json::json!({}))
                .send()
                .await;

            let Ok(resp) = res else {
                continue;
            };
            if matches!(resp.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                return None;
            }
            if !resp.status().is_success() {
                continue;
            }
            if let Some(json_data) = Self::read_limited_json(resp, 1024 * 1024).await {
                if let Some(model) = Self::pick_lightweight_gemini_model(&json_data) {
                    return Some(model);
                }
            }
        }

        None
    }

    pub fn pick_lightweight_gemini_model(json_data: &Value) -> Option<String> {
        // 1. Ưu tiên danh sách flashLite / mquery / command đã được Google phân loại là nhẹ nhất
        for ptr in [
            "/tieredModelIds/flashLite/0",
            "/mqueryModelIds/0",
            "/commandModelIds/0",
        ] {
            if let Some(model_id) = json_data.pointer(ptr).and_then(|v| v.as_str()) {
                let lower = model_id.to_lowercase();
                if lower.starts_with("gemini-") && !lower.contains("image") && !lower.contains("audio") {
                    return Some(model_id.to_string());
                }
            }
        }

        // 2. Quét bảng models tìm gemini flash-lite / flash-low / flash
        let models = json_data.get("models").and_then(|v| v.as_object())?;
        let mut candidates: Vec<&str> = models
            .keys()
            .map(|k| k.as_str())
            .filter(|id| {
                let lower = id.to_lowercase();
                lower.starts_with("gemini-")
                    && !lower.contains("image")
                    && !lower.contains("audio")
                    && !lower.contains("sonar")
                    && !lower.contains("tiered")
            })
            .collect();
        candidates.sort();

        if let Some(id) = candidates.iter().find(|id| id.contains("flash-lite")) {
            return Some((*id).to_string());
        }
        if let Some(id) = candidates
            .iter()
            .find(|id| id.contains("flash") && id.contains("low"))
        {
            return Some((*id).to_string());
        }
        if let Some(id) = candidates.iter().find(|id| id.contains("flash")) {
            return Some((*id).to_string());
        }
        candidates.first().map(|id| (*id).to_string())
    }

    async fn fetch_overall_quota(client: &Client, access_token: &str) -> Option<f64> {
        let ep_urls = [
            "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels",
            "https://cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels",
        ];

        for url in ep_urls {
            let res = client
                .post(url)
                .bearer_auth(access_token)
                .header("User-Agent", ANTIGRAVITY_CLI_USER_AGENT)
                .timeout(QUOTA_REQUEST_TIMEOUT)
                .json(&serde_json::json!({}))
                .send()
                .await;

            if let Ok(resp) = res {
                if matches!(resp.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                    return None;
                }
                if resp.status().is_success() {
                    if let Some(json_data) = Self::read_limited_json(resp, 1024 * 1024).await {
                        if let Some(models) = json_data["models"].as_object() {
                            let mut min_percentage: Option<f64> = None;

                            for (_model_id, info) in models {
                                if let Some(fraction) =
                                    info["quotaInfo"]["remainingFraction"].as_f64()
                                {
                                    let pct = (fraction * 100.0).round();
                                    min_percentage =
                                        Some(min_percentage.map_or(pct, |m| m.min(pct)));
                                } else if let Some(pct) =
                                    info["quotaInfo"]["remainingPercentage"].as_f64()
                                {
                                    min_percentage =
                                        Some(min_percentage.map_or(pct, |m| m.min(pct)));
                                }
                            }

                            if let Some(pct) = min_percentage {
                                return Some(pct);
                            }
                        }
                    }
                }
            }
        }

        None
    }

    async fn fetch_quota_groups(client: &Client, access_token: &str) -> Vec<QuotaGroupInfo> {
        let ep_urls = [
            "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
            "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
        ];
        let payloads = [
            serde_json::json!({ "project": "aicode-consumers" }),
            serde_json::json!({}),
        ];

        let mut best_fallback: Vec<QuotaGroupInfo> = Vec::new();

        for url in ep_urls {
            for payload in &payloads {
                let res = client
                    .post(url)
                    .bearer_auth(access_token)
                    .header("User-Agent", ANTIGRAVITY_CLI_USER_AGENT)
                    .timeout(QUOTA_REQUEST_TIMEOUT)
                    .json(payload)
                    .send()
                    .await;

                let Ok(resp) = res else {
                    continue;
                };
                if matches!(resp.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
                    return best_fallback;
                }
                if !resp.status().is_success() {
                    continue;
                }
                let Some(json_data) = Self::read_limited_json(resp, 512 * 1024).await else {
                    continue;
                };

                let parsed = Self::parse_quota_groups(&json_data);
                if Self::has_both_model_categories(&parsed) {
                    return parsed;
                }
                if parsed.len() > best_fallback.len() {
                    best_fallback = parsed;
                }
                // Endpoint responded with 200 OK; move to next endpoint if a group was missing
                break;
            }
        }

        best_fallback
    }

    fn parse_quota_groups(json_data: &Value) -> Vec<QuotaGroupInfo> {
        let Some(groups) = json_data["groups"].as_array() else {
            return Vec::new();
        };

        let mut result = Vec::new();
        for group in groups {
            let name = group["displayName"]
                .as_str()
                .unwrap_or("Model Group")
                .to_string();

            let mut buckets = Vec::new();
            if let Some(b_arr) = group["buckets"].as_array() {
                for b in b_arr {
                    let window = b["window"].as_str().unwrap_or("WINDOW").to_string();
                    let frac = b["remainingFraction"].as_f64().unwrap_or(0.0);
                    let reset_time = b["resetTime"].as_str().map(|s| s.to_string());

                    buckets.push(QuotaBucketInfo {
                        window,
                        remaining_percentage: (frac * 100.0).round(),
                        reset_time,
                    });
                }
            }

            // Luôn sắp xếp 5h trước Tuần để hiển thị nhất quán trên TUI, CLI và Web UI
            buckets.sort_by_key(|b| {
                if b.is_5h() {
                    0
                } else if b.is_weekly() {
                    1
                } else {
                    2
                }
            });

            if !buckets.is_empty() {
                result.push(QuotaGroupInfo { name, buckets });
            }
        }

        result.sort_by_key(|g| {
            let lower = g.name.to_lowercase();
            if lower.contains("gemini") {
                0
            } else if lower.contains("claude") || lower.contains("gpt") {
                1
            } else {
                2
            }
        });

        result
    }

    fn has_both_model_categories(groups: &[QuotaGroupInfo]) -> bool {
        let has_gemini = groups
            .iter()
            .any(|g| g.name.to_lowercase().contains("gemini"));
        let has_claude_or_gpt = groups.iter().any(|g| {
            let lower = g.name.to_lowercase();
            lower.contains("claude") || lower.contains("gpt")
        });
        has_gemini && has_claude_or_gpt
    }

    async fn read_limited_json(response: reqwest::Response, max_bytes: usize) -> Option<Value> {
        if response
            .content_length()
            .is_some_and(|length| length > max_bytes as u64)
        {
            return None;
        }

        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.ok()?;
            if body.len().saturating_add(chunk.len()) > max_bytes {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_quota_groups_extracts_both_gemini_and_claude_groups() {
        let sample = json!({
            "groups": [
                {
                    "displayName": "Gemini Models",
                    "buckets": [
                        {
                            "window": "weekly",
                            "remainingFraction": 0.81892,
                            "resetTime": "2026-10-24T14:53:17Z"
                        },
                        {
                            "window": "5h",
                            "remainingFraction": 1.0,
                            "resetTime": "2026-10-17T19:53:17Z"
                        }
                    ]
                },
                {
                    "displayName": "Claude and GPT models",
                    "buckets": [
                        {
                            "window": "weekly",
                            "remainingFraction": 1.0,
                            "resetTime": "2026-10-24T14:53:17Z"
                        }
                    ]
                }
            ]
        });

        let groups = QuotaFetcher::parse_quota_groups(&sample);
        assert_eq!(groups.len(), 2);
        assert!(QuotaFetcher::has_both_model_categories(&groups));
        assert_eq!(groups[0].name, "Gemini Models");
        // 5h được sắp xếp trước weekly
        assert_eq!(groups[0].buckets[0].window, "5h");
        assert_eq!(groups[0].buckets[0].remaining_percentage, 100.0);
        assert_eq!(groups[0].buckets[1].window, "weekly");
        assert_eq!(groups[0].buckets[1].remaining_percentage, 82.0);
        assert_eq!(groups[1].name, "Claude and GPT models");
    }

    #[test]
    fn parse_plan_name_prefers_paid_tier_and_handles_free() {
        let ultra = json!({
            "currentTier": { "id": "free-tier", "name": "Antigravity" },
            "paidTier": { "id": "g1-ultra-tier", "name": "Google AI Ultra" }
        });
        assert_eq!(
            QuotaFetcher::parse_plan_name(&ultra),
            Some("Google AI Ultra".to_string())
        );

        let pro = json!({
            "currentTier": { "id": "free-tier", "name": "Antigravity" },
            "paidTier": { "id": "g1-pro-tier", "name": "Google AI Pro" }
        });
        assert_eq!(
            QuotaFetcher::parse_plan_name(&pro),
            Some("Google AI Pro".to_string())
        );

        let free = json!({
            "currentTier": { "id": "free-tier", "name": "Antigravity" }
        });
        assert_eq!(
            QuotaFetcher::parse_plan_name(&free),
            Some("Free".to_string())
        );

        let standard = json!({
            "currentTier": { "id": "standard-tier", "name": "Antigravity" }
        });
        assert_eq!(
            QuotaFetcher::parse_plan_name(&standard),
            Some("Standard".to_string())
        );
    }

    #[test]
    fn pick_lightweight_gemini_model_prefers_flash_lite() {
        let sample = json!({
            "tieredModelIds": {
                "flashLite": ["gemini-3.5-flash-lite"],
                "flash": ["gemini-3.8-flash-tiered"]
            },
            "models": {
                "gemini-4-neon-high": {},
                "gemini-3.5-flash-lite": {}
            }
        });
        assert_eq!(
            QuotaFetcher::pick_lightweight_gemini_model(&sample),
            Some("gemini-3.5-flash-lite".to_string())
        );
    }

    #[test]
    fn compute_overall_quota_from_groups_respects_weekly_exhaustion() {
        let groups = vec![
            QuotaGroupInfo {
                name: "Gemini Models".to_string(),
                buckets: vec![
                    QuotaBucketInfo {
                        window: "5h".to_string(),
                        remaining_percentage: 97.0,
                        reset_time: None,
                    },
                    QuotaBucketInfo {
                        window: "weekly".to_string(),
                        remaining_percentage: 60.0,
                        reset_time: None,
                    },
                ],
            },
            QuotaGroupInfo {
                name: "Claude and GPT models".to_string(),
                buckets: vec![
                    QuotaBucketInfo {
                        window: "5h".to_string(),
                        remaining_percentage: 100.0,
                        reset_time: None,
                    },
                ],
            },
        ];
        assert_eq!(QuotaFetcher::compute_overall_quota_from_groups(&groups), Some(97.0));
    }

    #[test]
    fn has_both_model_categories_returns_false_when_gemini_missing() {
        let partial = json!({
            "groups": [
                {
                    "displayName": "Claude and GPT models",
                    "buckets": [
                        {
                            "window": "weekly",
                            "remainingFraction": 1.0
                        }
                    ]
                }
            ]
        });

        let groups = QuotaFetcher::parse_quota_groups(&partial);
        assert_eq!(groups.len(), 1);
        assert!(!QuotaFetcher::has_both_model_categories(&groups));
    }
}
