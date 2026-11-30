use crate::device::DeviceProfile;
use crate::proxy::model_detector::TargetModelCategory;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaBucketInfo {
    pub window: String,
    pub remaining_percentage: f64,
    pub reset_time: Option<String>,
}

impl QuotaBucketInfo {
    pub fn reset_datetime(&self) -> Option<DateTime<Utc>> {
        let reset_str = self.reset_time.as_ref()?;
        chrono::DateTime::parse_from_rfc3339(reset_str)
            .map(|dt| dt.with_timezone(&Utc))
            .or_else(|_| reset_str.parse::<DateTime<Utc>>())
            .ok()
    }

    pub fn effective_percentage(&self) -> f64 {
        if let Some(reset_dt) = self.reset_datetime() {
            if Utc::now() >= reset_dt {
                return 100.0;
            }
        }
        self.remaining_percentage.clamp(0.0, 100.0)
    }

    pub fn is_weekly(&self) -> bool {
        let w = self.window.to_uppercase();
        w.contains("WEEK") || w.contains("7D") || w.contains("SEVEN") || w.contains("7_DAY")
    }

    pub fn is_5h(&self) -> bool {
        let w = self.window.to_uppercase();
        w.contains("5H") || w.contains("FIVE") || w.contains("5_HOUR")
    }

    /// Trả về `true` nếu cửa sổ 5 giờ đã thực sự bắt đầu đếm ngược (không phải mốc trôi `now + 5h` của Google).
    pub fn is_actively_counting_down_5h(&self, now: DateTime<Utc>) -> bool {
        if !self.is_5h() {
            return false;
        }
        let Some(reset_dt) = self.reset_datetime() else {
            return false;
        };
        let remaining_secs = reset_dt.signed_duration_since(now).num_seconds();
        // Nếu đã dùng (< 100%) và vẫn còn thời gian hồi -> chắc chắn đang đếm ngược
        if self.effective_percentage() < 100.0 && remaining_secs > 0 {
            return true;
        }
        // Ở mức 100%, Google thường trả mốc giả `now + 5h` (~18000s).
        // Nếu thời gian còn lại nhỏ hơn 4h 59m (17940s) và > 0 -> cửa sổ đã được neo và đang đếm ngược.
        remaining_secs > 0 && remaining_secs < (5 * 3600 - 60)
    }

    pub fn reset_countdown(&self) -> Option<String> {
        let now = Utc::now();
        let reset_dt = self.reset_datetime()?;

        let diff = reset_dt.signed_duration_since(now);
        let total_seconds = diff.num_seconds();
        if total_seconds <= 0 {
            return Some("đã đến giờ".to_string());
        }

        let total_minutes = ((total_seconds + 30) / 60).max(1);
        let days = total_minutes / (24 * 60);
        let hours = (total_minutes % (24 * 60)) / 60;
        let mins = total_minutes % 60;

        let formatted = if days > 0 {
            format!("~{}d", days)
        } else if hours > 0 {
            if mins > 0 {
                format!("~{}h {}m", hours, mins)
            } else {
                format!("~{}h", hours)
            }
        } else {
            format!("~{}m", mins)
        };
        Some(formatted)
    }

    pub fn compact_reset_countdown(&self) -> Option<String> {
        let now = Utc::now();
        let reset_dt = self.reset_datetime()?;

        let diff = reset_dt.signed_duration_since(now);
        let total_seconds = diff.num_seconds();
        if total_seconds <= 0 {
            return None;
        }

        let total_minutes = ((total_seconds + 30) / 60).max(1);
        let days = total_minutes / (24 * 60);
        let hours = (total_minutes % (24 * 60)) / 60;
        let mins = total_minutes % 60;

        let formatted = if days > 0 {
            format!("{}d", days)
        } else if hours > 0 {
            if mins > 0 {
                format!("{}h{:02}m", hours, mins)
            } else {
                format!("{}h", hours)
            }
        } else {
            format!("{}m", mins)
        };
        Some(formatted)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaGroupInfo {
    pub name: String,
    pub buckets: Vec<QuotaBucketInfo>,
}

impl QuotaGroupInfo {
    pub fn get_explicit_5h_bucket(&self) -> Option<&QuotaBucketInfo> {
        self.buckets.iter().find(|b| b.is_5h())
    }

    pub fn get_5h_bucket(&self) -> Option<&QuotaBucketInfo> {
        self.buckets
            .iter()
            .find(|b| b.is_5h())
            .or_else(|| self.buckets.iter().find(|b| !b.is_weekly()))
            .or_else(|| self.buckets.first())
    }

    pub fn get_weekly_bucket(&self) -> Option<&QuotaBucketInfo> {
        self.buckets.iter().find(|b| b.is_weekly())
    }

    pub fn has_available_weekly_quota(&self) -> bool {
        let weekly_buckets: Vec<&QuotaBucketInfo> =
            self.buckets.iter().filter(|b| b.is_weekly()).collect();
        if weekly_buckets.is_empty() {
            true
        } else {
            weekly_buckets
                .iter()
                .all(|b| b.effective_percentage() > 0.0)
        }
    }

    pub fn calculate_score(&self, default_quota: f64) -> f64 {
        if !self.has_available_weekly_quota() {
            return 0.0;
        }

        if let Some(b5h) = self.get_5h_bucket() {
            return b5h.effective_percentage();
        }

        if let Some(first) = self.buckets.first() {
            return first.effective_percentage();
        }

        default_quota.clamp(0.0, 100.0)
    }
}

pub fn format_short_plan_name(plan: &str) -> String {
    let lower = plan.trim().to_lowercase();
    if lower.is_empty() {
        return "--".to_string();
    }
    if lower.contains("ultra") {
        "Ultra".to_string()
    } else if lower.contains("pro") {
        "Pro".to_string()
    } else if lower.contains("plus") {
        "Plus".to_string()
    } else if lower.contains("enterprise") {
        "Ent".to_string()
    } else if lower.contains("standard") {
        "Std".to_string()
    } else if lower.contains("starter") {
        "Starter".to_string()
    } else if lower.contains("free") {
        "Free".to_string()
    } else {
        let trimmed = plan.trim();
        let chars: Vec<char> = trimmed.chars().collect();
        if chars.len() > 8 {
            chars[..7].iter().collect::<String>() + "…"
        } else {
            trimmed.to_string()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub email: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: DateTime<Utc>,
    pub custom_label: Option<String>,
    #[serde(default)]
    pub plan_name: Option<String>,
    #[serde(default)]
    pub plan_checked_at: Option<DateTime<Utc>>,
    pub device_profile: DeviceProfile,
    pub quota_percentage: f64,
    #[serde(default)]
    pub quota_checked_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub next_quota_check_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub quota_groups: Vec<QuotaGroupInfo>,
    pub is_active: bool,
    pub rate_limit_until: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_warmup_at: Option<DateTime<Utc>>,
}

impl Account {
    pub fn new(
        email: String,
        access_token: String,
        refresh_token: String,
        expires_in_seconds: i64,
    ) -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        let expires_at = Utc::now() + chrono::Duration::seconds(expires_in_seconds);
        let device_profile = DeviceProfile::generate();

        Self {
            id,
            email,
            access_token,
            refresh_token,
            expires_at,
            custom_label: None,
            plan_name: None,
            plan_checked_at: None,
            device_profile,
            quota_percentage: 0.0,
            quota_checked_at: None,
            next_quota_check_at: None,
            consecutive_failures: 0,
            last_error: None,
            quota_groups: Vec::new(),
            is_active: true,
            rate_limit_until: None,
            last_warmup_at: None,
        }
    }

    pub fn is_quota_refresh_due(&self, now: DateTime<Utc>, force: bool) -> bool {
        if force {
            return true;
        }

        // Nếu tài khoản đang trong giai đoạn backoff sau lỗi -> tôn trọng next_quota_check_at
        if self.consecutive_failures > 0 {
            return self.next_quota_check_at.is_none_or(|next| now >= next);
        }

        let Some(checked_at) = self.quota_checked_at else {
            return true;
        };

        // Nếu có bucket đã quá hạn reset kể từ lần kiểm tra cuối -> làm mới ngay để ghi nhận hồi phục
        let has_passed_reset = self
            .quota_groups
            .iter()
            .flat_map(|g| &g.buckets)
            .filter_map(|b| b.reset_datetime())
            .any(|reset_dt| reset_dt <= now && reset_dt > checked_at);
        if has_passed_reset {
            return true;
        }

        if let Some(next) = self.next_quota_check_at {
            return now >= next;
        }

        let interval_secs = if self.is_active { 60 } else { 300 };
        (now - checked_at).num_seconds() >= interval_secs
    }

    pub fn is_plan_refresh_due(&self, now: DateTime<Utc>, force: bool) -> bool {
        if self.plan_name.is_none() || self.plan_checked_at.is_none() {
            return true;
        }
        let age = now - self.plan_checked_at.unwrap();
        if force {
            age >= chrono::Duration::minutes(5)
        } else {
            age >= chrono::Duration::hours(12)
        }
    }

    pub fn compute_next_quota_check_on_success(&self, now: DateTime<Utc>, warmed_up: bool) -> DateTime<Utc> {
        if warmed_up {
            // Làm mới sớm sau warmup để cập nhật mốc đếm ngược 5h mới được neo
            return now + chrono::Duration::seconds(20);
        }

        let base_secs = if self.is_active { 60 } else { 300 };
        let mut next = now + chrono::Duration::seconds(base_secs);

        // Nếu có bucket sắp reset sớm hơn lịch mặc định, hẹn kiểm tra ngay sau thời điểm reset (+5s)
        for reset_dt in self
            .quota_groups
            .iter()
            .flat_map(|g| &g.buckets)
            .filter_map(|b| b.reset_datetime())
        {
            if reset_dt > now {
                let candidate = reset_dt + chrono::Duration::seconds(5);
                if candidate < next {
                    next = candidate.max(now + chrono::Duration::seconds(15));
                }
            }
        }

        next
    }

    pub fn compute_backoff_duration(consecutive_failures: u32, is_auth_error: bool) -> chrono::Duration {
        if is_auth_error {
            // Backoff mạnh cho lỗi xác thực (ví dụ 400 invalid_grant / token bị thu hồi): 5m -> 15m -> 1h -> 3h -> 6h
            let minutes = match consecutive_failures {
                0 | 1 => 5,
                2 => 15,
                3 => 60,
                4 => 180,
                _ => 360,
            };
            chrono::Duration::minutes(minutes)
        } else {
            // Backoff nhẹ hơn cho lỗi mạng/máy chủ tạm thời: 1m -> 3m -> 10m -> 30m
            let minutes = match consecutive_failures {
                0 | 1 => 1,
                2 => 3,
                3 => 10,
                _ => 30,
            };
            chrono::Duration::minutes(minutes)
        }
    }

    #[allow(dead_code)]
    pub fn is_token_expired(&self) -> bool {
        Utc::now() >= self.expires_at - chrono::Duration::minutes(5)
    }

    pub fn is_rate_limited(&self) -> bool {
        if let Some(until) = self.rate_limit_until {
            Utc::now() < until
        } else {
            false
        }
    }

    #[allow(dead_code)]
    pub fn set_rate_limit(&mut self, duration_seconds: i64) {
        self.rate_limit_until = Some(Utc::now() + chrono::Duration::seconds(duration_seconds));
    }

    pub fn find_quota_group_for_category(
        &self,
        category: TargetModelCategory,
    ) -> Option<&QuotaGroupInfo> {
        match category {
            TargetModelCategory::Gemini => self
                .quota_groups
                .iter()
                .find(|g| g.name.to_lowercase().contains("gemini")),
            TargetModelCategory::ClaudeAndGpt => self
                .quota_groups
                .iter()
                .find(|g| {
                    let lower = g.name.to_lowercase();
                    lower.contains("claude") || lower.contains("gpt")
                })
                .or_else(|| {
                    self.quota_groups
                        .iter()
                        .find(|g| !g.name.to_lowercase().contains("gemini"))
                }),
        }
    }

    pub fn has_available_weekly_quota_for_category(&self, category: TargetModelCategory) -> bool {
        if let Some(group) = self.find_quota_group_for_category(category) {
            group.has_available_weekly_quota()
        } else if !self.quota_groups.is_empty() {
            true
        } else {
            self.quota_percentage > 0.0
        }
    }

    pub fn get_effective_quota_for_category(&self, category: TargetModelCategory) -> f64 {
        if !self.has_available_weekly_quota_for_category(category) {
            return 0.0;
        }
        match category {
            TargetModelCategory::Gemini => self.get_gemini_5h_quota(),
            TargetModelCategory::ClaudeAndGpt => self.get_claude_gpt_quota(),
        }
    }

    pub fn has_fresh_quota(&self) -> bool {
        self.quota_checked_at.is_some_and(|t| {
            let age = (Utc::now() - t).num_seconds();
            (0..600).contains(&age)
        }) && !self.quota_groups.iter().flat_map(|g| &g.buckets).any(|b| {
            b.reset_time.as_ref().is_some_and(|r| {
                chrono::DateTime::parse_from_rfc3339(r).is_ok_and(|t| t <= Utc::now())
            })
        })
    }

    pub fn get_gemini_5h_quota(&self) -> f64 {
        self.find_quota_group_for_category(TargetModelCategory::Gemini)
            .map(|g| g.calculate_score(self.quota_percentage))
            .unwrap_or(self.quota_percentage)
    }

    pub fn get_claude_gpt_quota(&self) -> f64 {
        self.find_quota_group_for_category(TargetModelCategory::ClaudeAndGpt)
            .map(|g| g.calculate_score(self.quota_percentage))
            .unwrap_or(self.quota_percentage)
    }

    pub fn get_weekly_quota_for_category(&self, category: TargetModelCategory) -> f64 {
        if let Some(group) = self.find_quota_group_for_category(category) {
            if let Some(wb) = group.get_weekly_bucket() {
                return wb.effective_percentage();
            }
        }
        100.0
    }

    pub fn get_5h_reset_duration_seconds(&self, category: TargetModelCategory) -> Option<i64> {
        let group = self.find_quota_group_for_category(category)?;
        let b5h = group.get_5h_bucket()?;
        let reset_str = b5h.reset_time.as_ref()?;
        let reset_dt = chrono::DateTime::parse_from_rfc3339(reset_str)
            .map(|dt| dt.with_timezone(&Utc))
            .or_else(|_| reset_str.parse::<DateTime<Utc>>())
            .ok()?;
        let diff = reset_dt.signed_duration_since(Utc::now());
        Some(diff.num_seconds().max(0))
    }

    pub fn compare_quota_priority(
        &self,
        other: &Account,
        category: TargetModelCategory,
    ) -> std::cmp::Ordering {
        // 1. Primary: 5-hour effective quota percentage
        let score_self = self.get_effective_quota_for_category(category);
        let score_other = other.get_effective_quota_for_category(category);
        let cmp_5h = score_self
            .partial_cmp(&score_other)
            .unwrap_or(std::cmp::Ordering::Equal);
        if cmp_5h != std::cmp::Ordering::Equal {
            return cmp_5h;
        }

        // 2. Secondary tie-breaker: Weekly quota percentage (higher remaining is preferred)
        let weekly_self = self.get_weekly_quota_for_category(category);
        let weekly_other = other.get_weekly_quota_for_category(category);
        let cmp_weekly = weekly_self
            .partial_cmp(&weekly_other)
            .unwrap_or(std::cmp::Ordering::Equal);
        if cmp_weekly != std::cmp::Ordering::Equal {
            return cmp_weekly;
        }

        // 3. Tertiary tie-breaker: 5-hour reset duration (sooner reset is preferred to maximize cycle usage)
        let reset_self = self.get_5h_reset_duration_seconds(category);
        let reset_other = other.get_5h_reset_duration_seconds(category);
        match (reset_self, reset_other) {
            (Some(s_self), Some(s_other)) => {
                // Smaller duration means resets sooner; in max_by ordering, smaller duration is Greater
                let cmp_reset = s_other.cmp(&s_self);
                if cmp_reset != std::cmp::Ordering::Equal {
                    return cmp_reset;
                }
            }
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (None, None) => {}
        }

        // 4. Quaternary tie-breaker: Keep active account if everything else is truly equal
        self.is_active.cmp(&other.is_active)
    }

    #[allow(dead_code)]
    pub fn get_quota_for_group(&self, group_keyword: &str) -> f64 {
        let kw = group_keyword.to_lowercase();
        for g in &self.quota_groups {
            if g.name.to_lowercase().contains(&kw) {
                return g.calculate_score(self.quota_percentage);
            }
        }
        self.quota_percentage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quota_bucket_effective_percentage() {
        let bucket_no_reset = QuotaBucketInfo {
            window: "WEEKLY".to_string(),
            remaining_percentage: 45.0,
            reset_time: None,
        };
        assert_eq!(bucket_no_reset.effective_percentage(), 45.0);

        let future_time = (Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
        let bucket_future_reset = QuotaBucketInfo {
            window: "WEEKLY".to_string(),
            remaining_percentage: 0.0,
            reset_time: Some(future_time),
        };
        assert_eq!(bucket_future_reset.effective_percentage(), 0.0);

        let past_time = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        let bucket_past_reset = QuotaBucketInfo {
            window: "WEEKLY".to_string(),
            remaining_percentage: 0.0,
            reset_time: Some(past_time),
        };
        assert_eq!(bucket_past_reset.effective_percentage(), 100.0);
    }

    #[test]
    fn test_quota_bucket_reset_countdown() {
        let bucket_none = QuotaBucketInfo {
            window: "FIVE_HOUR".to_string(),
            remaining_percentage: 0.0,
            reset_time: None,
        };
        assert_eq!(bucket_none.reset_countdown(), None);

        let past = (Utc::now() - chrono::Duration::seconds(10)).to_rfc3339();
        let bucket_past = QuotaBucketInfo {
            window: "FIVE_HOUR".to_string(),
            remaining_percentage: 0.0,
            reset_time: Some(past),
        };
        assert_eq!(bucket_past.reset_countdown(), Some("đã đến giờ".to_string()));

        let future_hours = (Utc::now() + chrono::Duration::minutes(135)).to_rfc3339();
        let bucket_hours = QuotaBucketInfo {
            window: "FIVE_HOUR".to_string(),
            remaining_percentage: 0.0,
            reset_time: Some(future_hours),
        };
        assert_eq!(bucket_hours.reset_countdown(), Some("~2h 15m".to_string()));

        let future_days = (Utc::now() + chrono::Duration::hours(150)).to_rfc3339();
        let bucket_days = QuotaBucketInfo {
            window: "WEEKLY".to_string(),
            remaining_percentage: 60.0,
            reset_time: Some(future_days),
        };
        assert_eq!(bucket_days.reset_countdown(), Some("~6d".to_string()));
    }

    #[test]
    fn test_weekly_quota_exhausted_disables_account_for_category() {
        let mut account = Account::new(
            "test@example.com".to_string(),
            "token".to_string(),
            "refresh".to_string(),
            3600,
        );

        account.quota_groups = vec![
            QuotaGroupInfo {
                name: "Gemini 2.5 Flash / Pro".to_string(),
                buckets: vec![
                    QuotaBucketInfo {
                        window: "FIVE_HOUR".to_string(),
                        remaining_percentage: 100.0,
                        reset_time: None,
                    },
                    QuotaBucketInfo {
                        window: "WEEKLY".to_string(),
                        remaining_percentage: 0.0,
                        reset_time: None,
                    },
                ],
            },
            QuotaGroupInfo {
                name: "Claude & GPT Models".to_string(),
                buckets: vec![
                    QuotaBucketInfo {
                        window: "FIVE_HOUR".to_string(),
                        remaining_percentage: 80.0,
                        reset_time: None,
                    },
                    QuotaBucketInfo {
                        window: "WEEKLY".to_string(),
                        remaining_percentage: 50.0,
                        reset_time: None,
                    },
                ],
            },
        ];

        // Gemini weekly quota is 0 -> exhausted
        assert!(!account.has_available_weekly_quota_for_category(TargetModelCategory::Gemini));
        assert_eq!(
            account.get_effective_quota_for_category(TargetModelCategory::Gemini),
            0.0
        );
        assert_eq!(account.get_gemini_5h_quota(), 0.0);

        // Claude weekly quota is 50% -> available with 80% 5h quota
        assert!(account.has_available_weekly_quota_for_category(TargetModelCategory::ClaudeAndGpt));
        assert_eq!(
            account.get_effective_quota_for_category(TargetModelCategory::ClaudeAndGpt),
            80.0
        );
        assert_eq!(account.get_claude_gpt_quota(), 80.0);
    }

    #[test]
    fn test_compare_quota_priority() {
        let mut acc1 = Account::new("acc1@test.com".into(), "tok".into(), "ref".into(), 3600);
        let mut acc2 = Account::new("acc2@test.com".into(), "tok".into(), "ref".into(), 3600);

        // Case 1: acc1 has higher 5h quota (100% vs 90%)
        acc1.quota_groups = vec![QuotaGroupInfo {
            name: "Gemini 2.5 Flash / Pro".to_string(),
            buckets: vec![
                QuotaBucketInfo {
                    window: "FIVE_HOUR".to_string(),
                    remaining_percentage: 100.0,
                    reset_time: None,
                },
                QuotaBucketInfo {
                    window: "WEEKLY".to_string(),
                    remaining_percentage: 50.0,
                    reset_time: None,
                },
            ],
        }];
        acc2.quota_groups = vec![QuotaGroupInfo {
            name: "Gemini 2.5 Flash / Pro".to_string(),
            buckets: vec![
                QuotaBucketInfo {
                    window: "FIVE_HOUR".to_string(),
                    remaining_percentage: 90.0,
                    reset_time: None,
                },
                QuotaBucketInfo {
                    window: "WEEKLY".to_string(),
                    remaining_percentage: 100.0,
                    reset_time: None,
                },
            ],
        }];
        assert_eq!(
            acc1.compare_quota_priority(&acc2, TargetModelCategory::Gemini),
            std::cmp::Ordering::Greater
        );

        // Case 2: Both 100% 5h, but acc2 has higher weekly quota (90% vs 50%)
        acc2.quota_groups[0].buckets[0].remaining_percentage = 100.0;
        acc2.quota_groups[0].buckets[1].remaining_percentage = 90.0;
        acc1.quota_groups[0].buckets[1].remaining_percentage = 50.0;
        assert_eq!(
            acc1.compare_quota_priority(&acc2, TargetModelCategory::Gemini),
            std::cmp::Ordering::Less
        );

        // Case 3: Both 100% 5h, both 90% weekly, but acc1 resets sooner (30m vs 3h)
        acc1.quota_groups[0].buckets[1].remaining_percentage = 90.0;
        let reset_sooner = (Utc::now() + chrono::Duration::minutes(30)).to_rfc3339();
        let reset_later = (Utc::now() + chrono::Duration::hours(3)).to_rfc3339();
        acc1.quota_groups[0].buckets[0].reset_time = Some(reset_sooner);
        acc2.quota_groups[0].buckets[0].reset_time = Some(reset_later);
        assert_eq!(
            acc1.compare_quota_priority(&acc2, TargetModelCategory::Gemini),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn test_format_short_plan_name() {
        assert_eq!(format_short_plan_name("Google AI Ultra"), "Ultra");
        assert_eq!(format_short_plan_name("Google AI Pro"), "Pro");
        assert_eq!(format_short_plan_name("Google AI Plus"), "Plus");
        assert_eq!(format_short_plan_name("Free"), "Free");
        assert_eq!(format_short_plan_name("Standard"), "Std");
        assert_eq!(format_short_plan_name("Antigravity Starter Quota"), "Starter");
        assert_eq!(format_short_plan_name("Enterprise"), "Ent");
        assert_eq!(format_short_plan_name(""), "--");
    }

    #[test]
    fn test_smart_refresh_schedule_and_backoff() {
        let now = Utc::now();
        let mut acc = Account::new("user@test.com".into(), "tok".into(), "ref".into(), 3600);
        acc.is_active = false;
        assert!(acc.is_quota_refresh_due(now, false));
        assert!(acc.is_plan_refresh_due(now, false));

        // After success, inactive account waits ~5 minutes
        acc.quota_checked_at = Some(now);
        acc.next_quota_check_at = Some(acc.compute_next_quota_check_on_success(now, false));
        acc.plan_name = Some("Google AI Ultra".into());
        acc.plan_checked_at = Some(now);
        assert!(!acc.is_quota_refresh_due(now + chrono::Duration::seconds(60), false));
        assert!(acc.is_quota_refresh_due(now + chrono::Duration::seconds(301), false));
        assert!(acc.is_quota_refresh_due(now + chrono::Duration::seconds(10), true));
        assert!(!acc.is_plan_refresh_due(now + chrono::Duration::hours(6), false));
        assert!(acc.is_plan_refresh_due(now + chrono::Duration::hours(13), false));

        // Auth failure backoff increases smoothly
        assert_eq!(Account::compute_backoff_duration(1, true), chrono::Duration::minutes(5));
        assert_eq!(Account::compute_backoff_duration(3, true), chrono::Duration::minutes(60));
        assert_eq!(Account::compute_backoff_duration(5, true), chrono::Duration::minutes(360));
    }

    #[test]
    fn test_is_actively_counting_down_5h() {
        let now = Utc::now();
        // Rolling placeholder at now + 5h with 100% -> NOT actively counting down
        let rolling = QuotaBucketInfo {
            window: "5h".into(),
            remaining_percentage: 100.0,
            reset_time: Some((now + chrono::Duration::hours(5)).to_rfc3339()),
        };
        assert!(!rolling.is_actively_counting_down_5h(now));

        // Anchored countdown at now + 4h 30m with 100% -> actively counting down
        let anchored = QuotaBucketInfo {
            window: "5h".into(),
            remaining_percentage: 100.0,
            reset_time: Some((now + chrono::Duration::minutes(270)).to_rfc3339()),
        };
        assert!(anchored.is_actively_counting_down_5h(now));

        // Used bucket (< 100%) with future reset -> actively counting down
        let used = QuotaBucketInfo {
            window: "5h".into(),
            remaining_percentage: 98.0,
            reset_time: Some((now + chrono::Duration::minutes(299)).to_rfc3339()),
        };
        assert!(used.is_actively_counting_down_5h(now));
    }
}
