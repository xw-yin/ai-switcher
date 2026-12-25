use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Codex,
    Antigravity,
    AntigravityIde,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexQuotaWindow {
    pub used_percent: f64,
    pub window_seconds: i64,
    pub reset_at: Option<i64>,
}

impl CodexQuotaWindow {
    pub fn label(&self) -> String {
        match self.window_seconds {
            18000 => "5h 额度".into(),
            604800 => "周额度".into(),
            n if n > 0 && n % 86400 == 0 => format!("{}天额度", n / 86400),
            n if n > 0 && n % 3600 == 0 => format!("{}h 额度", n / 3600),
            n if n > 0 && n % 60 == 0 => format!("{}分钟额度", n / 60),
            n if n > 0 => format!("{n}秒额度"),
            _ => "额度".into(),
        }
    }

    pub fn reset_countdown(&self) -> String {
        self.reset_at
            .filter(|&value| value > 0)
            .map(format_reset_countdown)
            .unwrap_or_else(|| "未知".into())
    }

    pub fn remaining_percent(&self) -> f64 {
        (100.0 - self.used_percent).clamp(0.0, 100.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexUsage {
    pub fetched_at: i64,
    pub plan_type: Option<String>,
    pub five_hour: Option<CodexQuotaWindow>,
    pub one_week: Option<CodexQuotaWindow>,
    #[serde(default)]
    pub other_windows: Vec<CodexQuotaWindow>,
}

impl CodexUsage {
    pub fn windows(&self) -> impl Iterator<Item = &CodexQuotaWindow> {
        self.five_hour.iter().chain(self.one_week.iter()).chain(self.other_windows.iter())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodexAccount {
    pub id: String,
    pub email: Option<String>,
    pub account_id: String,
    pub plan_type: Option<String>,
    pub auth_json: Value,
    pub usage: Option<CodexUsage>,
    pub usage_error: Option<String>,
    #[serde(default)]
    pub auth_expired: bool,
    pub updated_at: i64,
}

impl CodexAccount {
    pub fn display_name(&self) -> String {
        self.email
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.account_id)
            .to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravityQuotaBucket {
    pub label: String,
    pub remaining_percent: f64,
    pub reset_time: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravityUsage {
    pub fetched_at: i64,
    pub plan_name: Option<String>,
    pub buckets: Vec<AntigravityQuotaBucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravityAccount {
    pub id: String,
    pub email: String,
    pub plan_name: Option<String>,
    pub keychain_secret: Option<String>,
    pub scoped_keychain_account: Option<String>,
    pub scoped_keychain_secret: Option<String>,
    #[serde(default)]
    pub vscdb_oauth_token: Option<String>,
    pub usage: Option<AntigravityUsage>,
    pub usage_error: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravityIdeAccount {
    pub id: String,
    pub email: String,
    pub plan_name: Option<String>,
    pub oauth_token: String,
    pub user_status: Option<String>,
    pub model_credits: Option<String>,
    pub profile_url: Option<String>,
    pub usage: Option<AntigravityUsage>,
    pub usage_error: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LoginStatus {
    #[default]
    Unknown,
    Live(String),
    Local(String),
    LiveWithoutBackup(String),
    CliVerified(String),
    CliVerifiedWithoutBackup(String),
    NotDetected,
}

impl LoginStatus {
    pub fn is_live_for(&self, email: &str) -> bool {
        match self {
            Self::Live(value) | Self::LiveWithoutBackup(value) | Self::CliVerified(value) | Self::CliVerifiedWithoutBackup(value) => value.eq_ignore_ascii_case(email),
            _ => false,
        }
    }

    pub fn text(&self) -> String {
        match self {
            Self::Unknown => "登录状态：尚未检测".into(),
            Self::Live(email) => format!("登录状态：已确认 · {email}"),
            Self::Local(email) => format!("登录状态：本地凭据 · {email}（实时未验证）"),
            Self::LiveWithoutBackup(email) => format!("登录状态：已确认 · {email}（凭据未能备份）"),
            Self::CliVerified(email) => format!("登录状态：CLI 已验证 · {email}"),
            Self::CliVerifiedWithoutBackup(email) => format!("登录状态：CLI 已验证 · {email}（本地凭据未备份）"),
            Self::NotDetected => "登录状态：未检测到有效凭据（未确认登出）".into(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountStore {
    #[serde(default)]
    pub codex_accounts: Vec<CodexAccount>,
    #[serde(default)]
    pub active_codex_id: Option<String>,
    #[serde(default)]
    pub antigravity_accounts: Vec<AntigravityAccount>,
    #[serde(default)]
    pub active_antigravity_id: Option<String>,
    #[serde(default)]
    pub antigravity_ide_accounts: Vec<AntigravityIdeAccount>,
    #[serde(default)]
    pub active_antigravity_ide_id: Option<String>,
    // Runtime observations, not persisted or exported as account credentials.
    #[serde(skip)]
    pub antigravity_login: LoginStatus,
    #[serde(skip)]
    pub antigravity_ide_login: LoginStatus,
    // Ephemeral, account-specific guide text, not persisted or exported.
    #[serde(skip)]
    pub antigravity_cli_hint: Option<String>,
    #[serde(skip)]
    pub antigravity_ide_cli_hint: Option<String>,
}

pub fn now_unix_seconds() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn format_reset_countdown(reset_unix: i64) -> String {
    let diff = reset_unix - now_unix_seconds();
    if diff <= 0 {
        return "已重置".to_string();
    }
    let days = diff / 86400;
    let hours = (diff % 86400) / 3600;
    let mins = (diff % 3600) / 60;
    if days > 0 {
        format!("{days}天 {hours}小时")
    } else if hours > 0 {
        format!("{hours}小时 {mins}分")
    } else {
        format!("{mins}分钟")
    }
}

pub fn format_rfc3339_countdown(rfc3339: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(rfc3339) {
        Ok(dt) => format_reset_countdown(dt.timestamp()),
        Err(_) => rfc3339.to_string(),
    }
}
