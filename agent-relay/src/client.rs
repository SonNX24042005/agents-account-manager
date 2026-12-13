use crate::config::Config;
use crate::models::account::{format_short_plan_name, QuotaBucketInfo, QuotaGroupInfo};
use crate::proxy::selection::Agent;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicAccountDto {
    pub id: String,
    pub email: String,
    pub expires_at: DateTime<Utc>,
    pub custom_label: Option<String>,
    #[serde(default)]
    pub plan_name: Option<String>,
    pub quota_percentage: Option<f64>,
    pub checked_at: Option<DateTime<Utc>>,
    pub error: Option<String>,
    #[serde(default)]
    pub quota_groups: Vec<QuotaGroupInfo>,
    #[serde(default)]
    pub is_active: bool,
    pub rate_limit_until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeAccountDto {
    pub id: String,
    pub email: String,
    #[serde(default)]
    pub is_active: bool,
    #[serde(default)]
    pub quota_groups: Vec<QuotaGroupInfo>,
    pub quota_percentage: Option<f64>,
    pub checked_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub quota_stale: bool,
    #[serde(default)]
    pub quota_status: String,
    pub quota_message: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedAccountDto {
    pub id: String,
    pub agent: Agent,
    pub email: String,
    #[serde(default)]
    pub plan_name: Option<String>,
    pub is_active: bool,
    pub quota_percentage: Option<f64>,
    pub quota_groups: Vec<QuotaGroupInfo>,
    pub checked_at: Option<DateTime<Utc>>,
    pub status: String,
    pub error: Option<String>,
}

impl UnifiedAccountDto {
    pub fn short_plan_label(&self) -> String {
        self.plan_name
            .as_deref()
            .map(format_short_plan_name)
            .unwrap_or_else(|| "--".to_string())
    }

    pub fn primary_quota_group(&self, prefer_claude_gpt: bool) -> Option<&QuotaGroupInfo> {
        if self.agent == Agent::Antigravity {
            if prefer_claude_gpt {
                self.quota_groups
                    .iter()
                    .find(|g| {
                        let lower = g.name.to_lowercase();
                        lower.contains("claude") || lower.contains("gpt")
                    })
                    .or_else(|| self.quota_groups.first())
            } else {
                self.quota_groups
                    .iter()
                    .find(|g| g.name.to_lowercase().contains("gemini"))
                    .or_else(|| self.quota_groups.first())
            }
        } else {
            self.quota_groups.first()
        }
    }

    /// Trả về bộ đếm ngược khớp đúng với hạn ngạch chính (ưu tiên cửa sổ 5h; chỉ fallback sang Tuần nếu Tuần cạn hoặc không có 5h).
    #[allow(dead_code)]
    pub fn primary_reset_countdown(&self) -> Option<String> {
        let now = Utc::now();
        let group = self.primary_quota_group(false);

        if let Some(g) = group {
            // Nếu hạn ngạch tuần đã cạn (0%), ưu tiên thời gian hồi của tuần vì tuần là nút thắt
            if let Some(wk) = g.get_weekly_bucket() {
                if wk.effective_percentage() <= 0.0 {
                    if let Some(cd) = wk.reset_countdown().filter(|cd| cd != "đã đến giờ") {
                        return Some(cd);
                    }
                }
            }
            // Ưu tiên đếm ngược của cửa sổ 5h nếu có
            if let Some(b5h) = g.get_explicit_5h_bucket() {
                if let Some(cd) = b5h.reset_countdown().filter(|cd| cd != "đã đến giờ") {
                    return Some(cd);
                }
            }
            // Nếu chỉ có tuần (tài khoản không có bucket 5h), trả về đếm ngược tuần khi đã dùng (< 100%)
            if let Some(wk) = g.get_weekly_bucket() {
                if wk.effective_percentage() < 100.0 {
                    if let Some(cd) = wk.reset_countdown().filter(|cd| cd != "đã đến giờ") {
                        return Some(cd);
                    }
                }
            }
        }

        // Fallback quét qua các bucket còn lại (ưu tiên 5h đang đếm ngược)
        let mut best: Option<(&QuotaBucketInfo, String)> = None;
        for group in &self.quota_groups {
            for bucket in &group.buckets {
                let Some(cd) = bucket.reset_countdown().filter(|cd| cd != "đã đến giờ") else {
                    continue;
                };
                if bucket.is_5h() && bucket.is_actively_counting_down_5h(now) {
                    return Some(cd);
                }
                match best {
                    None => best = Some((bucket, cd)),
                    Some((prev_bucket, _)) => {
                        let curr_is_5h = bucket.is_5h();
                        let prev_is_5h = prev_bucket.is_5h();
                        if curr_is_5h && !prev_is_5h {
                            best = Some((bucket, cd));
                        } else if curr_is_5h == prev_is_5h
                            && bucket.effective_percentage() < prev_bucket.effective_percentage()
                        {
                            best = Some((bucket, cd));
                        }
                    }
                }
            }
        }
        best.map(|(_, cd)| cd)
    }

    /// Định dạng chuỗi hạn ngạch gọn gàng và logic cho bảng TUI/CLI:
    /// - Có cả 5h và Tuần: `97% (3h07m) · T:59%` hoặc `100% · T:32%`
    /// - Chỉ có Tuần: `T:100%` hoặc `T:61% (2d)`
    /// - Chỉ có 5h: `76% (1h10m)`
    pub fn format_compact_quota(&self, prefer_claude_gpt: bool) -> String {
        if self.error.is_some() && self.quota_percentage.is_none() {
            return "--".to_string();
        }

        let now = Utc::now();
        if let Some(group) = self.primary_quota_group(prefer_claude_gpt) {
            let b5h = group.get_explicit_5h_bucket();
            let bwk = group.get_weekly_bucket();

            match (b5h, bwk) {
                (Some(b5), Some(bw)) => {
                    let pct_5h = b5.effective_percentage();
                    let pct_wk = bw.effective_percentage();

                    if pct_wk <= 0.0 {
                        if let Some(cd_wk) = bw.compact_reset_countdown() {
                            return format!("0% · T:0% ({})", cd_wk);
                        }
                        return "0% · T:0%".to_string();
                    }

                    let show_5h_cd = pct_5h < 100.0 || b5.is_actively_counting_down_5h(now);
                    let cd_part = if show_5h_cd {
                        b5.compact_reset_countdown()
                            .map(|cd| format!(" ({})", cd))
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    return format!("{:.0}%{} · T:{:.0}%", pct_5h, cd_part, pct_wk);
                }
                (Some(b5), None) => {
                    let pct_5h = b5.effective_percentage();
                    let show_5h_cd = pct_5h < 100.0 || b5.is_actively_counting_down_5h(now);
                    if show_5h_cd {
                        if let Some(cd) = b5.compact_reset_countdown() {
                            return format!("{:.0}% ({})", pct_5h, cd);
                        }
                    }
                    return format!("{:.0}%", pct_5h);
                }
                (None, Some(bw)) => {
                    let pct_wk = bw.effective_percentage();
                    if pct_wk < 100.0 {
                        if let Some(cd) = bw.compact_reset_countdown() {
                            return format!("T:{:.0}% ({})", pct_wk, cd);
                        }
                    }
                    return format!("T:{:.0}%", pct_wk);
                }
                (None, None) => {}
            }
        }

        if let Some(q) = self.quota_percentage {
            format!("{:.0}%", q.clamp(0.0, 100.0))
        } else {
            "--".to_string()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionFlagsDto {
    pub antigravity: bool,
    pub codex: bool,
    pub claude: bool,
}

impl SelectionFlagsDto {
    pub fn is_enabled(&self, agent: Agent) -> bool {
        match agent {
            Agent::Antigravity => self.antigravity,
            Agent::Codex => self.codex,
            Agent::Claude => self.claude,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRoutingStateDto {
    pub preference: String,
    pub detected_category: String,
    pub last_detected_source: String,
    pub last_updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginStatusDto {
    pub id: String,
    pub status: String,
    pub auth_url: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthStatusDto {
    pub status: String,
    pub email: Option<String>,
    pub message: Option<String>,
}

/// Thông tin kèm theo khi chuyển tài khoản thành công.
#[derive(Debug, Default, Deserialize)]
pub struct SwitchOutcomeDto {
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Clone)]
pub struct ApiClient {
    port: u16,
    master_key: String,
    client: reqwest::Client,
}

impl Default for ApiClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ApiClient {
    pub fn new() -> Self {
        let config = Config::default();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            port: config.port,
            master_key: config.master_key,
            client,
        }
    }

    #[allow(dead_code)]
    pub fn port(&self) -> u16 {
        self.port
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn is_service_running(&self) -> bool {
        let address = SocketAddr::from(([127, 0, 0, 1], self.port));
        TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_ok()
    }

    pub async fn ensure_service_ready(&self) -> Result<()> {
        if self.is_service_running() {
            return Ok(());
        }

        println!("[aam] Dịch vụ chưa chạy, đang tự động khởi động dịch vụ ngầm...");
        crate::cli::Cli::start_service()?;

        for _ in 0..25 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if self.is_service_running() {
                // Kiểm tra thêm health check endpoint
                if let Ok(res) = self.client.get(format!("{}/api/health", self.base_url())).send().await {
                    if res.status().is_success() {
                        return Ok(());
                    }
                }
            }
        }

        bail!("Không thể kết nối tới dịch vụ Agent Relay trên cổng {}", self.port);
    }

    pub async fn list_antigravity_accounts(&self) -> Result<Vec<PublicAccountDto>> {
        self.ensure_service_ready().await?;
        let res = self
            .client
            .get(format!("{}/api/accounts", self.base_url()))
            .bearer_auth(&self.master_key)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            let error_text = res.text().await.unwrap_or_default();
            bail!("Lỗi khi lấy danh sách tài khoản Antigravity: {}", error_text);
        }

        let accounts: Vec<PublicAccountDto> = res
            .json()
            .await
            .context("Không giải mã được dữ liệu tài khoản Antigravity")?;
        Ok(accounts)
    }

    pub async fn list_native_accounts(&self, agent: Agent) -> Result<Vec<NativeAccountDto>> {
        self.ensure_service_ready().await?;
        let agent_param = match agent {
            Agent::Antigravity => "antigravity",
            Agent::Codex => "codex",
            Agent::Claude => "claude",
        };

        let res = self
            .client
            .get(format!("{}/api/agents/accounts", self.base_url()))
            .query(&[("agent", agent_param)])
            .bearer_auth(&self.master_key)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            let error_text = res.text().await.unwrap_or_default();
            bail!("Lỗi khi lấy danh sách tài khoản {}: {}", agent.name(), error_text);
        }

        let accounts: Vec<NativeAccountDto> = res
            .json()
            .await
            .context("Không giải mã được dữ liệu tài khoản")?;
        Ok(accounts)
    }

    pub async fn list_accounts_for_agent(&self, agent: Agent) -> Result<Vec<UnifiedAccountDto>> {
        match agent {
            Agent::Antigravity => {
                let accounts = self.list_antigravity_accounts().await?;
                Ok(accounts
                    .into_iter()
                    .map(|a| {
                        let is_exhausted = a.quota_percentage == Some(0.0)
                            || a.quota_groups.iter().flat_map(|g| &g.buckets).any(|b| b.effective_percentage() <= 0.0);
                        let status = if a.is_active {
                            "Đang hoạt động".to_string()
                        } else if a.error.is_some() {
                            "Lỗi quota".to_string()
                        } else if is_exhausted {
                            "Hết hạn ngạch".to_string()
                        } else {
                            "Sẵn sàng".to_string()
                        };
                        UnifiedAccountDto {
                            id: a.id,
                            agent: Agent::Antigravity,
                            email: a.email,
                            plan_name: a.plan_name,
                            is_active: a.is_active,
                            quota_percentage: a.quota_percentage,
                            quota_groups: a.quota_groups,
                            checked_at: a.checked_at,
                            status,
                            error: a.error,
                        }
                    })
                    .collect())
            }
            native_agent => {
                let accounts = self.list_native_accounts(native_agent).await?;
                Ok(accounts
                    .into_iter()
                    .map(|a| {
                        let status = match a.quota_status.as_str() {
                            "ready" => "Sẵn sàng".to_string(),
                            "exhausted" => "Hết hạn ngạch".to_string(),
                            "stale" => "Chờ cập nhật".to_string(),
                            "error" => "Lỗi quota".to_string(),
                            _ => "Chưa có quota".to_string(),
                        };

                        let effective_quota = if let Some(q) = a.quota_percentage {
                            Some(q)
                        } else if a.quota_status == "exhausted" {
                            Some(0.0)
                        } else {
                            let buckets: Vec<_> = a.quota_groups.iter().flat_map(|g| &g.buckets).collect();
                            if !buckets.is_empty() {
                                buckets.iter().map(|b| b.effective_percentage()).reduce(f64::min)
                            } else {
                                None
                            }
                        };

                        let error = if a.quota_status == "error" {
                            a.error.or(a.quota_message)
                        } else {
                            a.error
                        };

                        UnifiedAccountDto {
                            id: a.id,
                            agent: native_agent,
                            email: a.email,
                            plan_name: None,
                            is_active: a.is_active,
                            quota_percentage: effective_quota,
                            quota_groups: a.quota_groups,
                            checked_at: a.checked_at,
                            status,
                            error,
                        }
                    })
                    .collect())
            }
        }
    }

    pub async fn list_all_accounts(&self) -> Result<Vec<UnifiedAccountDto>> {
        let mut all = Vec::new();
        if let Ok(mut anti) = self.list_accounts_for_agent(Agent::Antigravity).await {
            all.append(&mut anti);
        }
        if let Ok(mut codex) = self.list_accounts_for_agent(Agent::Codex).await {
            all.append(&mut codex);
        }
        if let Ok(mut claude) = self.list_accounts_for_agent(Agent::Claude).await {
            all.append(&mut claude);
        }
        Ok(all)
    }

    pub async fn switch_account(&self, agent: Agent, account_id: &str) -> Result<SwitchOutcomeDto> {
        self.ensure_service_ready().await?;
        let (endpoint, payload) = match agent {
            Agent::Antigravity => (
                format!("{}/api/accounts/switch", self.base_url()),
                json!({ "account_id": account_id }),
            ),
            native => {
                let agent_str = match native {
                    Agent::Codex => "codex",
                    Agent::Claude => "claude",
                    _ => "antigravity",
                };
                (
                    format!("{}/api/agents/switch", self.base_url()),
                    json!({ "agent": agent_str, "account_id": account_id }),
                )
            }
        };

        let res = self
            .client
            .post(&endpoint)
            .bearer_auth(&self.master_key)
            .json(&payload)
            // Daemon Codex đang bận có thể cần lâu hơn thời gian chờ mặc định để khởi động lại.
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            let error_val: Value = res.json().await.unwrap_or(Value::Null);
            let msg = error_val["error"].as_str().unwrap_or("Chuyển tài khoản thất bại");
            bail!("{}", msg);
        }
        // Antigravity trả về nội dung khác và không có gì thêm để báo.
        if agent == Agent::Antigravity {
            return Ok(SwitchOutcomeDto::default());
        }
        Ok(res.json().await.unwrap_or_default())
    }

    pub async fn delete_account(&self, agent: Agent, account_id: &str) -> Result<()> {
        self.ensure_service_ready().await?;
        let (endpoint, payload) = match agent {
            Agent::Antigravity => (
                format!("{}/api/accounts/delete", self.base_url()),
                json!({ "account_id": account_id }),
            ),
            native => {
                let agent_str = match native {
                    Agent::Codex => "codex",
                    Agent::Claude => "claude",
                    _ => "antigravity",
                };
                (
                    format!("{}/api/agents/delete", self.base_url()),
                    json!({ "agent": agent_str, "account_id": account_id }),
                )
            }
        };

        let res = self
            .client
            .post(&endpoint)
            .bearer_auth(&self.master_key)
            .json(&payload)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            let error_val: Value = res.json().await.unwrap_or(Value::Null);
            let msg = error_val["error"].as_str().unwrap_or("Xóa tài khoản thất bại");
            bail!("{}", msg);
        }
        Ok(())
    }

    pub async fn refresh_quota(&self, agent: Option<Agent>) -> Result<()> {
        self.ensure_service_ready().await?;
        let agents_to_refresh = match agent {
            Some(a) => vec![a],
            None => vec![Agent::Antigravity, Agent::Codex, Agent::Claude],
        };

        for a in agents_to_refresh {
            let agent_str = match a {
                Agent::Antigravity => "antigravity",
                Agent::Codex => "codex",
                Agent::Claude => "claude",
            };
            let _ = self
                .client
                .post(format!("{}/api/agents/refresh", self.base_url()))
                .bearer_auth(&self.master_key)
                .json(&json!({ "agent": agent_str }))
                .send()
                .await;
        }
        Ok(())
    }

    pub async fn auto_select(&self, agent: Agent) -> Result<String> {
        self.auto_select_with_model(agent, None).await
    }

    pub async fn auto_select_with_model(
        &self,
        agent: Agent,
        model: Option<&str>,
    ) -> Result<String> {
        self.auto_select_advanced(agent, model, None).await
    }

    pub async fn auto_select_advanced(
        &self,
        agent: Agent,
        model: Option<&str>,
        conversation: Option<&str>,
    ) -> Result<String> {
        self.auto_select_advanced_if_enabled(agent, model, conversation, false).await
    }

    pub async fn auto_select_advanced_if_enabled(
        &self,
        agent: Agent,
        model: Option<&str>,
        conversation: Option<&str>,
        if_enabled: bool,
    ) -> Result<String> {
        self.ensure_service_ready().await?;
        match agent {
            Agent::Antigravity => {
                let mut req = self
                    .client
                    .post(format!("{}/api/accounts/auto-select", self.base_url()))
                    .bearer_auth(&self.master_key);

                let mut payload = json!({});
                if let Some(m) = model {
                    payload["model"] = json!(m);
                }
                if let Some(c) = conversation {
                    payload["conversation"] = json!(c);
                }
                if if_enabled {
                    payload["if_enabled"] = json!(true);
                }
                if model.is_some() || conversation.is_some() || if_enabled {
                    req = req.json(&payload);
                }

                let res = req
                    .send()
                    .await
                    .context("Không thể kết nối đến máy chủ")?;

                if !res.status().is_success() {
                    let err: Value = res.json().await.unwrap_or(Value::Null);
                    bail!("{}", err["error"].as_str().unwrap_or("Tự động chọn thất bại"));
                }
                let body: Value = res.json().await?;
                let msg = body["message"]
                    .as_str()
                    .unwrap_or("Đã tự động chọn tài khoản tối ưu");
                Ok(msg.to_string())
            }
            native => {
                let agent_str = match native {
                    Agent::Codex => "codex",
                    Agent::Claude => "claude",
                    _ => "antigravity",
                };
                let accounts = self.list_native_accounts(native).await?;
                let best = accounts
                    .iter()
                    .filter(|a| a.quota_percentage.is_some())
                    .max_by(|a, b| {
                        a.quota_percentage
                            .unwrap_or(0.0)
                            .partial_cmp(&b.quota_percentage.unwrap_or(0.0))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });

                if let Some(best_acc) = best {
                    let outcome = self.switch_account(native, &best_acc.id).await?;
                    let mut text = format!(
                        "Đã chuyển sang tài khoản {} ({}) có hạn ngạch cao nhất ({:.0}%)",
                        best_acc.email,
                        agent_str,
                        best_acc.quota_percentage.unwrap_or(0.0)
                    );
                    for note in outcome.message.iter().chain(&outcome.warnings) {
                        text.push_str(". ");
                        text.push_str(note.trim_end_matches('.'));
                    }
                    Ok(text)
                } else {
                    bail!("Không tìm thấy tài khoản {} khả dụng để tự động chọn", agent_str);
                }
            }
        }
    }

    pub async fn get_preference(&self) -> Result<ModelRoutingStateDto> {
        self.ensure_service_ready().await?;
        let res = self
            .client
            .get(format!("{}/api/preference", self.base_url()))
            .bearer_auth(&self.master_key)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            bail!("Không lấy được cấu hình ưu tiên mô hình");
        }

        let state: ModelRoutingStateDto = res.json().await?;
        Ok(state)
    }

    pub async fn set_preference(&self, pref: &str) -> Result<ModelRoutingStateDto> {
        self.ensure_service_ready().await?;
        let normalized = match pref.to_lowercase().as_str() {
            "auto" | "tu_dong" | "tự_động" => "auto",
            "gemini" => "gemini",
            "claude" | "claude_gpt" | "gpt" => "claude_gpt",
            _ => bail!("Chế độ ưu tiên không hợp lệ. Chỉ chấp nhận: auto, gemini, claude_gpt"),
        };

        let res = self
            .client
            .post(format!("{}/api/preference", self.base_url()))
            .bearer_auth(&self.master_key)
            .json(&json!({ "preference": normalized }))
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            bail!("Không cập nhật được cấu hình ưu tiên");
        }

        let state: ModelRoutingStateDto = res.json().await?;
        Ok(state)
    }

    pub async fn get_agent_settings(&self) -> Result<SelectionFlagsDto> {
        self.ensure_service_ready().await?;
        let res = self
            .client
            .get(format!("{}/api/agents/settings", self.base_url()))
            .bearer_auth(&self.master_key)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            bail!("Không lấy được cài đặt agent");
        }

        let flags: SelectionFlagsDto = res.json().await?;
        Ok(flags)
    }

    pub async fn set_agent_setting(&self, agent: Agent, enabled: bool) -> Result<()> {
        self.ensure_service_ready().await?;
        let agent_str = match agent {
            Agent::Antigravity => "antigravity",
            Agent::Codex => "codex",
            Agent::Claude => "claude",
        };

        let res = self
            .client
            .post(format!("{}/api/agents/settings", self.base_url()))
            .bearer_auth(&self.master_key)
            .json(&json!({ "agent": agent_str, "enabled": enabled }))
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            bail!("Không cập nhật được cài đặt agent {}", agent_str);
        }
        Ok(())
    }

    pub async fn add_antigravity_account(
        &self,
        email: &str,
        access_token: &str,
        refresh_token: Option<&str>,
        expires_in: Option<i64>,
    ) -> Result<()> {
        self.ensure_service_ready().await?;
        let payload = json!({
            "email": email,
            "access_token": access_token,
            "refresh_token": refresh_token,
            "expires_in": expires_in,
        });

        let res = self
            .client
            .post(format!("{}/api/accounts/add", self.base_url()))
            .bearer_auth(&self.master_key)
            .json(&payload)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            let err: Value = res.json().await.unwrap_or(Value::Null);
            bail!("{}", err["error"].as_str().unwrap_or("Thêm tài khoản thất bại"));
        }
        Ok(())
    }

    pub async fn import_native_account(
        &self,
        agent: Agent,
        email: &str,
        credentials: Option<Value>,
    ) -> Result<()> {
        self.ensure_service_ready().await?;
        let agent_str = match agent {
            Agent::Codex => "codex",
            Agent::Claude => "claude",
            _ => bail!("Chỉ hỗ trợ import cho Codex hoặc Claude"),
        };

        let payload = json!({
            "agent": agent_str,
            "email": email,
            "credentials": credentials,
        });

        let res = self
            .client
            .post(format!("{}/api/agents/import", self.base_url()))
            .bearer_auth(&self.master_key)
            .json(&payload)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            let err: Value = res.json().await.unwrap_or(Value::Null);
            bail!("{}", err["error"].as_str().unwrap_or("Nhập tài khoản thất bại"));
        }
        Ok(())
    }

    pub async fn start_oauth_flow_with_state(&self) -> Result<(String, String)> {
        self.ensure_service_ready().await?;
        let res = self
            .client
            .get(format!("{}/api/accounts/oauth/start", self.base_url()))
            .bearer_auth(&self.master_key)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            bail!("Không thể khởi tạo phiên đăng nhập Google OAuth");
        }

        let body: Value = res.json().await?;
        let url = body["auth_url"]
            .as_str()
            .context("Phản hồi thiếu URL xác thực")?;
        let state = body["state"]
            .as_str()
            .context("Phản hồi thiếu OAuth state")?;
        Ok((url.to_string(), state.to_string()))
    }

    pub async fn start_oauth_flow(&self) -> Result<String> {
        let (url, _) = self.start_oauth_flow_with_state().await?;
        Ok(url)
    }

    pub async fn get_oauth_status(&self, state: &str) -> Result<Option<OAuthStatusDto>> {
        let res = self
            .client
            .get(format!("{}/api/accounts/oauth/status", self.base_url()))
            .query(&[("state", state)])
            .bearer_auth(&self.master_key)
            .send()
            .await;

        match res {
            Ok(res) if res.status().is_success() => {
                let status: OAuthStatusDto = res.json().await?;
                Ok(Some(status))
            }
            _ => Ok(None),
        }
    }

    pub async fn start_codex_login(&self) -> Result<LoginStatusDto> {
        self.ensure_service_ready().await?;
        let res = self
            .client
            .post(format!("{}/api/agents/codex/login", self.base_url()))
            .bearer_auth(&self.master_key)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            let err: Value = res.json().await.unwrap_or(Value::Null);
            bail!("{}", err["error"].as_str().unwrap_or("Không khởi tạo được đăng nhập Codex"));
        }

        let status: LoginStatusDto = res.json().await?;
        Ok(status)
    }

    pub async fn get_codex_login_status(&self) -> Result<Option<LoginStatusDto>> {
        self.ensure_service_ready().await?;
        let res = self
            .client
            .get(format!("{}/api/agents/codex/login", self.base_url()))
            .bearer_auth(&self.master_key)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            return Ok(None);
        }

        let status: Option<LoginStatusDto> = res.json().await.ok();
        Ok(status)
    }

    #[allow(dead_code)]
    pub async fn cancel_codex_login(&self, id: &str) -> Result<()> {
        self.ensure_service_ready().await?;
        let _ = self
            .client
            .post(format!("{}/api/agents/codex/login/cancel", self.base_url()))
            .bearer_auth(&self.master_key)
            .json(&json!({ "id": id }))
            .send()
            .await;
        Ok(())
    }

    pub async fn reset_cooldowns(&self) -> Result<()> {
        self.ensure_service_ready().await?;
        let res = self
            .client
            .post(format!("{}/api/accounts/reset", self.base_url()))
            .bearer_auth(&self.master_key)
            .send()
            .await
            .context("Không thể kết nối đến máy chủ")?;

        if !res.status().is_success() {
            bail!("Không thể đặt lại thời gian chờ");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};

    #[test]
    fn test_primary_reset_countdown_at_100_percent() {
        let future_time = (Utc::now() + Duration::hours(3) + Duration::minutes(20)).to_rfc3339();
        let dto = UnifiedAccountDto {
            id: "test-id".to_string(),
            agent: Agent::Antigravity,
            email: "test@example.com".to_string(),
            plan_name: Some("Google AI Ultra".to_string()),
            is_active: true,
            quota_percentage: Some(100.0),
            quota_groups: vec![QuotaGroupInfo {
                name: "Gemini Models".to_string(),
                buckets: vec![QuotaBucketInfo {
                    window: "5h".to_string(),
                    remaining_percentage: 100.0,
                    reset_time: Some(future_time),
                }],
            }],
            checked_at: Some(Utc::now()),
            status: "Sẵn sàng".to_string(),
            error: None,
        };

        assert_eq!(dto.primary_reset_countdown(), Some("~3h 20m".to_string()));
        assert_eq!(dto.short_plan_label(), "Ultra");
    }

    #[test]
    fn test_primary_reset_countdown_expired_returns_none() {
        let past_time = (Utc::now() - Duration::hours(1)).to_rfc3339();
        let dto = UnifiedAccountDto {
            id: "test-id".to_string(),
            agent: Agent::Antigravity,
            email: "test@example.com".to_string(),
            plan_name: None,
            is_active: true,
            quota_percentage: Some(100.0),
            quota_groups: vec![QuotaGroupInfo {
                name: "Gemini Models".to_string(),
                buckets: vec![QuotaBucketInfo {
                    window: "5h".to_string(),
                    remaining_percentage: 100.0,
                    reset_time: Some(past_time),
                }],
            }],
            checked_at: Some(Utc::now()),
            status: "Sẵn sàng".to_string(),
            error: None,
        };

        assert_eq!(dto.primary_reset_countdown(), None);
    }

    #[test]
    fn test_primary_reset_countdown_skips_expired_and_finds_valid() {
        let future_time = (Utc::now() + Duration::hours(3) + Duration::minutes(20)).to_rfc3339();
        let past_time = (Utc::now() - Duration::hours(1)).to_rfc3339();
        let dto = UnifiedAccountDto {
            id: "test-id".to_string(),
            agent: Agent::Antigravity,
            email: "test@example.com".to_string(),
            plan_name: None,
            is_active: true,
            quota_percentage: Some(80.0),
            quota_groups: vec![QuotaGroupInfo {
                name: "Gemini Models".to_string(),
                buckets: vec![
                    QuotaBucketInfo {
                        window: "5h".to_string(),
                        remaining_percentage: 100.0,
                        reset_time: Some(future_time),
                    },
                    QuotaBucketInfo {
                        window: "weekly".to_string(),
                        remaining_percentage: 80.0,
                        reset_time: Some(past_time),
                    },
                ],
            }],
            checked_at: Some(Utc::now()),
            status: "Sẵn sàng".to_string(),
            error: None,
        };

        assert_eq!(dto.primary_reset_countdown(), Some("~3h 20m".to_string()));
    }

    #[test]
    fn test_format_compact_quota_avoids_mixing_5h_and_weekly_timers() {
        let now = Utc::now();
        let dto = UnifiedAccountDto {
            id: "test-id".to_string(),
            agent: Agent::Antigravity,
            email: "ultra@example.com".to_string(),
            plan_name: Some("Google AI Ultra".to_string()),
            is_active: true,
            quota_percentage: Some(99.0),
            quota_groups: vec![QuotaGroupInfo {
                name: "Gemini Models".to_string(),
                buckets: vec![
                    QuotaBucketInfo {
                        window: "weekly".to_string(),
                        remaining_percentage: 61.0,
                        reset_time: Some((now + Duration::hours(50)).to_rfc3339()),
                    },
                    QuotaBucketInfo {
                        window: "5h".to_string(),
                        remaining_percentage: 99.0,
                        reset_time: Some((now + Duration::minutes(193)).to_rfc3339()),
                    },
                ],
            }],
            checked_at: Some(now),
            status: "Đang hoạt động".to_string(),
            error: None,
        };

        // Must show 5h countdown (~3h 13m), NOT weekly (~2d)!
        assert_eq!(dto.primary_reset_countdown(), Some("~3h 13m".to_string()));
        assert_eq!(dto.format_compact_quota(false), "99% (3h13m) · T:61%");

        // Weekly-only free account at 100% -> compact "T:100%"
        let weekly_only = UnifiedAccountDto {
            quota_groups: vec![QuotaGroupInfo {
                name: "Gemini Models".to_string(),
                buckets: vec![QuotaBucketInfo {
                    window: "weekly".to_string(),
                    remaining_percentage: 100.0,
                    reset_time: Some((now + Duration::days(7)).to_rfc3339()),
                }],
            }],
            ..dto.clone()
        };
        assert_eq!(weekly_only.format_compact_quota(false), "T:100%");
    }
}
