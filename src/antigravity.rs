use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use base64::Engine;
use reqwest::Client;
use rusqlite::Connection;
use serde_json::Value;
use uuid::Uuid;

use crate::models::{
    now_unix_seconds, AccountStore, AntigravityAccount, AntigravityIdeAccount,
    AntigravityQuotaBucket, AntigravityUsage, LoginStatus,
};
use crate::process;
use crate::store::{save_store, write_private_atomically};

const KEYCHAIN_SERVICE: &str = "gemini";
const KEYCHAIN_DEFAULT_ACCOUNT: &str = "antigravity";
const APP_STORAGE_USERNAME_KEYS: [&str; 2] = [
    "agy.onboarding.lastLoginUsername",
    "jetski.onboarding.lastLoginUsername",
];
const VSCDB_OAUTH_KEY: &str = "antigravityUnifiedStateSync.oauthToken";
const VSCDB_USER_STATUS_KEY: &str = "antigravityUnifiedStateSync.userStatus";
const VSCDB_MODEL_CREDITS_KEY: &str = "antigravityUnifiedStateSync.modelCredits";
const VSCDB_PROFILE_URL_KEY: &str = "antigravity.profileUrl";

fn antigravity_base_dir() -> Result<PathBuf, String> {
    #[cfg(target_os = "linux")]
    let dir = dirs::config_dir();
    #[cfg(not(target_os = "linux"))]
    let dir = dirs::data_dir();
    dir.ok_or_else(|| "无法读取应用数据目录".to_string())
}

fn antigravity_support_dir() -> Result<PathBuf, String> {
    Ok(antigravity_base_dir()?.join("Antigravity"))
}

fn antigravity_ide_vscdb_path() -> Result<PathBuf, String> {
    Ok(antigravity_base_dir()?
        .join("Antigravity IDE")
        .join("User")
        .join("globalStorage")
        .join("state.vscdb"))
}

fn read_credential_user_scope() -> Option<String> {
    let path = antigravity_support_dir().ok()?.join("credential-user-scope");
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(target_os = "macos")]
fn read_keychain_secret(service: &str, account: &str) -> Option<String> {
    let out = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let secret = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if secret.is_empty() {
        None
    } else {
        Some(secret)
    }
}

#[cfg(target_os = "windows")]
fn decode_windows_credential_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    // Antigravity 在 Windows 凭据管理器中写入原始 UTF-8 字节（例如 JSON），优先按 UTF-8 解码
    if !bytes.contains(&0) {
        if let Ok(s) = std::str::from_utf8(bytes) {
            if !s.trim().is_empty() {
                return Some(s.to_string());
            }
        }
    }
    // 兼容按 UTF-16LE 存储的凭据
    if bytes.len() % 2 == 0 {
        let u16s: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        if let Ok(s) = String::from_utf16(&u16s) {
            let trimmed = s.trim_end_matches('\0');
            if !trimmed.trim().is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn read_keychain_secret(service: &str, account: &str) -> Option<String> {
    let target = format!("{service}:{account}");
    if let Ok(entry) = keyring::Entry::new_with_target(&target, service, account) {
        if let Ok(bytes) = entry.get_secret() {
            if let Some(secret) = decode_windows_credential_bytes(&bytes) {
                return Some(secret);
            }
        }
    }
    let entry = keyring::Entry::new(service, account).ok()?;
    let bytes = entry.get_secret().ok()?;
    decode_windows_credential_bytes(&bytes)
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn read_keychain_secret(service: &str, account: &str) -> Option<String> {
    let entry = keyring::Entry::new(service, account).ok()?;
    let secret = entry.get_password().ok()?;
    if secret.trim().is_empty() {
        None
    } else {
        Some(secret)
    }
}

#[cfg(target_os = "macos")]
fn write_keychain_secret(service: &str, account: &str, secret: &str) -> Result<(), String> {
    let out = Command::new("/usr/bin/security")
        .args([
            "add-generic-password",
            "-U",
            "-s",
            service,
            "-a",
            account,
            "-w",
            secret,
        ])
        .output()
        .map_err(|e| format!("写入 Keychain 失败: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("写入 Keychain 返回错误: {}", stderr.trim()));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn write_keychain_secret(service: &str, account: &str, secret: &str) -> Result<(), String> {
    let target = format!("{service}:{account}");
    let entry = keyring::Entry::new_with_target(&target, service, account)
        .map_err(|e| format!("初始化系统凭据库失败: {e}"))?;
    entry
        .set_secret(secret.as_bytes())
        .map_err(|e| format!("写入系统凭据库失败: {e}"))
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn write_keychain_secret(service: &str, account: &str, secret: &str) -> Result<(), String> {
    let entry =
        keyring::Entry::new(service, account).map_err(|e| format!("初始化系统凭据库失败: {e}"))?;
    entry
        .set_password(secret)
        .map_err(|e| format!("写入系统凭据库失败: {e}"))
}

fn read_vscdb_key(key: &str) -> Option<String> {
    let path = antigravity_ide_vscdb_path().ok()?;
    if !path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.query_row(
        "SELECT value FROM ItemTable WHERE key = ?1",
        [key],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .filter(|v| !v.is_empty())
}

fn write_vscdb_key(conn: &Connection, key: &str, value: Option<&str>) -> Result<(), String> {
    match value {
        Some(val) => {
            conn.execute(
                "INSERT OR REPLACE INTO ItemTable (key, value) VALUES (?1, ?2)",
                [key, val],
            )
            .map_err(|e| format!("写入 state.vscdb ({key}) 失败: {e}"))?;
        }
        None => {
            conn.execute("DELETE FROM ItemTable WHERE key = ?1", [key])
                .map_err(|e| format!("清理 state.vscdb ({key}) 失败: {e}"))?;
        }
    }
    Ok(())
}

fn extract_email_from_bytes(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    for token in text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-' | '@'))) {
        if let Some((local, domain)) = token.split_once('@') {
            if !local.is_empty()
                && domain.contains('.')
                && domain.len() >= 4
                && !domain.starts_with('.')
                && !domain.ends_with('.')
            {
                return Some(token.to_string());
            }
        }
    }
    None
}

pub fn extract_email_from_vscdb_user_status(b64: &str) -> Option<String> {
    fn decode_segment(value: &str) -> Option<Vec<u8>> {
        let value = value.trim();
        let padded = format!("{value}{}", "=".repeat((4 - value.len() % 4) % 4));
        STANDARD.decode(&padded).or_else(|_| URL_SAFE.decode(&padded)).ok()
    }
    let outer = decode_segment(b64)?;
    if let Some(email) = extract_email_from_bytes(&outer) {
        return Some(email);
    }
    // split also visits a segment at EOF; the previous loop only examined
    // segments followed by a non-base64 byte.
    outer.split(|b| !(b.is_ascii_alphanumeric() || matches!(*b, b'+' | b'/' | b'=' | b'_' | b'-')))
        .filter(|segment| segment.len() >= 20)
        .filter_map(|segment| std::str::from_utf8(segment).ok())
        .filter_map(decode_segment)
        .find_map(|inner| extract_email_from_bytes(&inner))
}

fn extract_app_storage_username(val: &Value) -> Option<String> {
    for key in APP_STORAGE_USERNAME_KEYS {
        if let Some(username) = val.get(key).and_then(Value::as_str) {
            let trimmed = username.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn read_app_storage_username() -> Option<String> {
    let path = antigravity_support_dir().ok()?.join("app_storage.json");
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    extract_app_storage_username(&val)
}

fn write_app_storage_username(email: &str) -> Result<(), String> {
    let path = antigravity_support_dir()?.join("app_storage.json");
    if !path.is_file() {
        return Ok(());
    }
    let raw = fs::read_to_string(&path).map_err(|e| format!("读取 app_storage.json 失败: {e}"))?;
    let mut val: Value =
        serde_json::from_str(&raw).map_err(|e| format!("解析 app_storage.json 失败: {e}"))?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert(
            "agy.onboarding.lastLoginUsername".to_string(),
            Value::String(email.to_string()),
        );
        if obj.contains_key("jetski.onboarding.lastLoginUsername") {
            obj.insert(
                "jetski.onboarding.lastLoginUsername".to_string(),
                Value::String(email.to_string()),
            );
        }
    }
    let serialized = serde_json::to_string(&val).map_err(|e| format!("序列化失败: {e}"))?;
    write_private_atomically(&path, serialized.as_bytes())
}

#[derive(Debug, Clone)]
pub enum LiveStatusError {
    LoggedOut,
    Unavailable(String),
}

impl From<String> for LiveStatusError {
    fn from(message: String) -> Self {
        Self::Unavailable(message)
    }
}

#[derive(Clone)]
pub struct LiveAntigravityStatus {
    pub email: String,
    // CLI verifies the account's quota, not the desktop process session.
    pub via_cli: bool,
    pub plan_name: Option<String>,
    pub usage: AntigravityUsage,
}

fn find_csrf_token<'a>(args: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--csrf_token" || arg == "--csrf-token" {
            return args.next().filter(|token| !token.is_empty() && !token.starts_with("--"))
                .map(str::to_string);
        }
        if let Some(token) = arg.strip_prefix("--csrf_token=").or_else(|| arg.strip_prefix("--csrf-token=")) {
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    None
}

fn is_target_server(command: &str, for_ide: bool) -> bool {
    let lower = command.to_ascii_lowercase();
    let is_ide = lower.contains("antigravity ide") || lower.contains("antigravity-ide");
    lower.contains("antigravity") && lower.contains("language_server") && is_ide == for_ide
}

#[cfg(unix)]
fn discover_language_server(for_ide: bool) -> Result<(String, Vec<u16>), String> {
    let ps_out = Command::new("ps")
        .args(["-ww", "-eo", "pid,args"])
        .output()
        .map_err(|e| format!("执行 ps 失败: {e}"))?;
    let ps_text = String::from_utf8_lossy(&ps_out.stdout);

    let mut target_pid: Option<String> = None;
    let mut csrf_token: Option<String> = None;

    for line in ps_text.lines() {
        if !is_target_server(line, for_ide) {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(pid) = parts.next() else { continue };
        if let Some(token) = find_csrf_token(parts) {
            target_pid = Some(pid.to_string());
            csrf_token = Some(token);
            break;
        }
    }

    let (Some(pid), Some(csrf)) = (target_pid, csrf_token) else {
        return Err(if for_ide {
            "未检测到运行中的 Antigravity IDE language_server".to_string()
        } else {
            "未检测到运行中的 Antigravity language_server".to_string()
        });
    };

    let lsof_out = Command::new("lsof")
        .args(["-nP", "-a", "-p", &pid, "-iTCP", "-sTCP:LISTEN"])
        .output()
        .map_err(|e| format!("执行 lsof 失败: {e}"))?;
    let lsof_text = String::from_utf8_lossy(&lsof_out.stdout);

    let mut ports = Vec::new();
    for line in lsof_text.lines() {
        if let Some(rest) = ["127.0.0.1:", "0.0.0.0:", "*:"]
            .into_iter().find_map(|prefix| line.find(prefix).map(|idx| &line[idx + prefix.len()..]))
        {
            let port_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(port) = port_str.parse::<u16>() {
                if !ports.contains(&port) {
                    ports.push(port);
                }
            }
        }
    }

    if ports.is_empty() {
        return Err("未找到 Antigravity language_server 监听端口".to_string());
    }

    Ok((csrf, ports))
}

#[cfg(target_os = "windows")]
fn discover_language_server(for_ide: bool) -> Result<(String, Vec<u16>), String> {
    let system = sysinfo::System::new_all();
    let mut target_pid: Option<u32> = None;
    let mut csrf_token: Option<String> = None;

    for (pid, proc) in system.processes() {
        let cmd = proc.cmd();
        let joined = cmd.join(" ");
        if !is_target_server(&joined, for_ide) {
            continue;
        }
        if let Some(token) = find_csrf_token(cmd.iter().map(String::as_str)) {
            target_pid = Some(pid.as_u32());
            csrf_token = Some(token);
            break;
        }
    }

    let (Some(pid), Some(csrf)) = (target_pid, csrf_token) else {
        return Err("未检测到运行中的 Antigravity language_server".to_string());
    };

    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let netstat_out = Command::new("netstat")
        .args(["-ano", "-p", "TCP"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("执行 netstat 失败: {e}"))?;
    let text = String::from_utf8_lossy(&netstat_out.stdout);
    let pid_str = pid.to_string();

    let mut ports = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 5 && cols[3].eq_ignore_ascii_case("LISTENING") && cols[4] == pid_str {
            if let Some(rest) = cols[1].strip_prefix("127.0.0.1:").or_else(|| cols[1].strip_prefix("0.0.0.0:")) {
                if let Ok(port) = rest.parse::<u16>() {
                    if !ports.contains(&port) {
                        ports.push(port);
                    }
                }
            }
        }
    }

    if ports.is_empty() {
        return Err("未找到 Antigravity language_server 监听端口".to_string());
    }

    Ok((csrf, ports))
}

fn classify_model_family(label: &str) -> &'static str {
    let lower = label.to_ascii_lowercase();
    if lower.contains("claude") {
        "Claude"
    } else if lower.contains("gemini") {
        "Gemini"
    } else if lower.contains("gpt") || lower.contains("o1") || lower.contains("o3") {
        "GPT"
    } else {
        "Other"
    }
}

async fn fetch_live_status_for(for_ide: bool) -> Result<LiveAntigravityStatus, LiveStatusError> {
    let (csrf, ports) = discover_language_server(for_ide)?;
    let client = Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))?;

    let body = serde_json::json!({
        "metadata": {
            "ideName": "antigravity",
            "extensionName": "antigravity",
            "locale": "en"
        }
    });

    let mut last_err = String::new();
    for port in ports {
        for scheme in ["https", "http"] {
            let url = format!(
                "{scheme}://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/GetUserStatus"
            );
            let res = client
                .post(&url)
                .header("Connect-Protocol-Version", "1")
                .header("X-Codeium-Csrf-Token", &csrf)
                .json(&body)
                .send()
                .await;

            match res {
                Ok(resp) if resp.status().is_success() => {
                    match resp.json::<Value>().await {
                        Ok(payload) => match parse_user_status_payload(&payload) {
                            Ok(status) => return Ok(status),
                            Err(LiveStatusError::LoggedOut) => return Err(LiveStatusError::LoggedOut),
                            Err(LiveStatusError::Unavailable(e)) => last_err = e,
                        },
                        Err(e) => last_err = format!("解析 GetUserStatus 失败: {e}"),
                    }
                }
                Ok(resp) => {
                    last_err = format!("HTTP {}", resp.status());
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }
        }
    }

    Err(LiveStatusError::Unavailable(format!("读取 Antigravity 状态失败: {last_err}")))
}

// Newer Antigravity App builds authenticate the local language server through
// an internal host bridge, rather than exposing a CSRF flag. Use Google's
// supported, non-interactive CLI instead of trying to extract bridge credentials.
fn find_agy_cli() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(target_os = "windows")]
    {
        if let Some(dir) = dirs::data_local_dir() {
            candidates.push(dir.join("agy").join("bin").join("agy.exe"));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(home) = dirs::home_dir() {
            candidates.push(home.join(".local").join("bin").join("agy"));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        let executable = if cfg!(windows) { "agy.exe" } else { "agy" };
        candidates.extend(std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute()).map(|dir| dir.join(executable)));
    }
    candidates.into_iter().find(|path| path.is_file())
}

async fn run_agy(cli: &std::path::Path, args: &[&str]) -> Result<std::process::Output, String> {
    let mut command = tokio::process::Command::new(cli);
    command.args(args)
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(target_os = "windows")]
    command.creation_flags(0x0800_0000);
    tokio::time::timeout(Duration::from_secs(15), command.output())
        .await.map_err(|_| "Antigravity CLI 查询超时".to_string())?
        .map_err(|_| "无法启动 Antigravity CLI".to_string())
}

fn parse_cli_login_email(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Signed in as ")?;
        let email = rest.split_whitespace().next()?;
        (email.contains('@') && !email.starts_with('@') && !email.ends_with('@'))
            .then(|| email.to_string())
    })
}

async fn cli_login_email(cli: &std::path::Path) -> Result<String, String> {
    let result = run_agy(cli, &["login", "--status"]).await?;
    if !result.status.success() {
        return Err("Antigravity CLI 未登录，请使用 agy login 登录相同账号".into());
    }
    parse_cli_login_email(&String::from_utf8_lossy(&result.stdout))
        .or_else(|| parse_cli_login_email(&String::from_utf8_lossy(&result.stderr)))
        .ok_or_else(|| "Antigravity CLI 未返回可确认的登录邮箱".into())
}

fn parse_cli_usage(payload: &Value, email: String) -> Result<LiveAntigravityStatus, String> {
    if payload.get("status").and_then(Value::as_str) != Some("SUCCESS")
        || payload.pointer("/command/name").and_then(Value::as_str) != Some("usage")
    {
        return Err("Antigravity CLI 未返回成功的额度响应".into());
    }
    let data = payload.pointer("/command/data")
        .ok_or_else(|| "Antigravity CLI 缺少额度数据".to_string())?;
    let groups = data.get("groups").and_then(Value::as_array)
        .ok_or_else(|| "Antigravity CLI 缺少额度分组".to_string())?;
    let plan_name = data.get("plan_name").or_else(|| data.get("planName"))
        .and_then(Value::as_str).filter(|name| !name.is_empty()).map(str::to_string);
    let mut buckets = Vec::new();
    for group in groups {
        let group_name = group.get("name").and_then(Value::as_str).unwrap_or("模型");
        let Some(windows) = group.get("buckets").and_then(Value::as_array) else { continue; };
        for bucket in windows {
            let Some(remaining) = bucket.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            if !remaining.is_finite() || !(0.0..=1.0).contains(&remaining) {
                continue;
            }
            let window = match bucket.get("window").and_then(Value::as_str) {
                Some("weekly") => "每周",
                Some("five_hour" | "five_hours" | "5h" | "five-hour" | "5_hour" | "5_hourly") => "5 小时",
                Some("daily") => "每日",
                Some("monthly") => "每月",
                _ => bucket.get("name").and_then(Value::as_str).unwrap_or("额度"),
            };
            let group_label = group_name.strip_suffix(" Models").unwrap_or(group_name);
            buckets.push(AntigravityQuotaBucket {
                label: format!("{group_label} · {window}"),
                remaining_percent: remaining * 100.0,
                reset_time: bucket.get("reset_time").and_then(Value::as_str).map(str::to_string),
            });
        }
    }
    // A weekly-only account may be Free or AI Plus; do not infer a plan from
    // available models, quota windows, or absent fields.
    Ok(LiveAntigravityStatus {
        email,
        via_cli: true,
        plan_name: plan_name.clone(),
        usage: AntigravityUsage { fetched_at: now_unix_seconds(), plan_name, buckets },
    })
}

// Read the IDE's own identity and credential-presence in one read-only SQLite
// statement. A cached userStatus without an OAuth entry is not an IDE login.
fn read_ide_login_email() -> Option<String> {
    let path = antigravity_ide_vscdb_path().ok()?;
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let status: String = conn.query_row(
        "SELECT value FROM ItemTable WHERE key = ?1 AND EXISTS (SELECT 1 FROM ItemTable WHERE key = ?2 AND length(value) > 0)",
        [VSCDB_USER_STATUS_KEY, VSCDB_OAUTH_KEY],
        |row| row.get(0),
    ).ok()?;
    extract_email_from_vscdb_user_status(&status)
}

fn read_surface_email(for_ide: bool) -> Option<String> {
    if for_ide { read_ide_login_email() } else { read_app_storage_username() }
}

fn surface_name(for_ide: bool) -> &'static str {
    if for_ide { "Antigravity IDE" } else { "Antigravity" }
}

// Query the CLI once even if both surfaces need fallback. Its login is its
// own account: only surfaces with the same local identity may use the result.
async fn query_matching_cli(expected: &[&str]) -> Result<LiveAntigravityStatus, String> {
    let cli = find_agy_cli().ok_or_else(||
        "请安装官方 agy CLI（1.5.22+）并登录相同账号以刷新额度".to_string())?;
    tokio::time::timeout(Duration::from_secs(30), async {
        let before = cli_login_email(&cli).await?;
        if !expected.iter().any(|email| before.eq_ignore_ascii_case(email)) {
            return Err("CLI 登录邮箱与当前账号不同，未读取其他账号额度".into());
        }
        let result = run_agy(&cli, &["usage", "--json"]).await?;
        if !result.status.success() {
            return Err("Antigravity CLI 额度查询失败，请确认 CLI 版本和登录状态".into());
        }
        let payload: Value = serde_json::from_slice(&result.stdout)
            .map_err(|_| "Antigravity CLI 额度响应无法解析".to_string())?;
        let after = cli_login_email(&cli).await?;
        if !after.eq_ignore_ascii_case(&before) {
            return Err("刷新期间 CLI 登录账号发生变化，已放弃该次额度结果".into());
        }
        parse_cli_usage(&payload, before)
    }).await.map_err(|_| "Antigravity CLI 刷新超时".to_string())?
}

fn validate_surface_cli(
    result: &Result<LiveAntigravityStatus, String>,
    expected: Option<&str>,
    current: Option<&str>,
    for_ide: bool,
) -> Result<LiveAntigravityStatus, LiveStatusError> {
    let Some(expected) = expected else {
        return Err(LiveStatusError::Unavailable(format!("未检测到 {} 本地账号凭据", surface_name(for_ide))));
    };
    let status = result.as_ref().map_err(|error| LiveStatusError::Unavailable(error.clone()))?;
    if !status.email.eq_ignore_ascii_case(expected) {
        return Err(LiveStatusError::Unavailable(format!("{} 与 CLI 登录邮箱不同，未读取其他账号额度", surface_name(for_ide))));
    }
    if !current.is_some_and(|email| email.eq_ignore_ascii_case(expected)) {
        return Err(LiveStatusError::Unavailable(format!("刷新期间 {} 登录账号发生变化，已放弃该次额度结果", surface_name(for_ide))));
    }
    Ok(status.clone())
}

async fn fetch_cli_statuses(
    desktop: bool,
    ide: bool,
) -> (Result<LiveAntigravityStatus, LiveStatusError>, Result<LiveAntigravityStatus, LiveStatusError>) {
    let desktop_email = desktop.then(|| read_surface_email(false)).flatten();
    let ide_email = ide.then(|| read_surface_email(true)).flatten();
    let expected: Vec<&str> = [desktop_email.as_deref(), ide_email.as_deref()].into_iter().flatten().collect();
    let result = if expected.is_empty() {
        Err("未检测到本地账号".into())
    } else {
        query_matching_cli(&expected).await
    };
    let desktop_now = desktop.then(|| read_surface_email(false)).flatten();
    let ide_now = ide.then(|| read_surface_email(true)).flatten();
    (
        validate_surface_cli(&result, desktop_email.as_deref(), desktop_now.as_deref(), false),
        validate_surface_cli(&result, ide_email.as_deref(), ide_now.as_deref(), true),
    )
}

async fn fetch_surface_live_status(for_ide: bool) -> Result<LiveAntigravityStatus, LiveStatusError> {
    match fetch_live_status_for(for_ide).await {
        Ok(status) => Ok(status),
        Err(LiveStatusError::LoggedOut) => Err(LiveStatusError::LoggedOut),
        Err(LiveStatusError::Unavailable(_)) => {
            let (desktop, ide) = fetch_cli_statuses(!for_ide, for_ide).await;
            if for_ide { ide } else { desktop }
        }
    }
}

pub async fn fetch_live_status() -> Result<LiveAntigravityStatus, LiveStatusError> {
    fetch_surface_live_status(false).await
}

pub async fn fetch_ide_live_status() -> Result<LiveAntigravityStatus, LiveStatusError> {
    fetch_surface_live_status(true).await
}

fn parse_user_status_payload(payload: &Value) -> Result<LiveAntigravityStatus, LiveStatusError> {
    // A successful RPC explicitly reporting logout is stronger evidence than
    // a stale last-login username or a credential remaining on disk.
    if payload.get("isLoggedIn").and_then(Value::as_bool) == Some(false)
        || payload.get("userStatus").and_then(|status| status.get("isLoggedIn")).and_then(Value::as_bool) == Some(false)
    {
        return Err(LiveStatusError::LoggedOut);
    }
    let us = payload
        .get("userStatus")
        .ok_or_else(|| "响应缺少 userStatus".to_string())?;

    let email = us
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|email| email.contains('@') && !email.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "实时响应未提供 Antigravity 登录邮箱".to_string())?;

    let plan_name = us
        .get("planStatus")
        .and_then(|p| p.get("planInfo"))
        .and_then(|i| i.get("planName"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut family_map: BTreeMap<&'static str, (f64, Option<String>)> = BTreeMap::new();
    if let Some(configs) = us
        .get("cascadeModelConfigData")
        .and_then(|d| d.get("clientModelConfigs"))
        .and_then(Value::as_array)
    {
        for cfg in configs {
            let Some(label) = cfg.get("label").and_then(Value::as_str) else {
                continue;
            };
            let Some(qi) = cfg.get("quotaInfo") else {
                continue;
            };
            let Some(remaining) = qi.get("remainingFraction").and_then(Value::as_f64) else {
                continue;
            };
            let pct = (remaining * 100.0).clamp(0.0, 100.0);
            let reset_time = qi
                .get("resetTime")
                .and_then(Value::as_str)
                .map(str::to_string);
            let family = classify_model_family(label);

            family_map
                .entry(family)
                .and_modify(|(cur_pct, cur_reset)| {
                    if pct < *cur_pct {
                        *cur_pct = pct;
                        *cur_reset = reset_time.clone();
                    }
                })
                .or_insert((pct, reset_time));
        }
    }

    let buckets = family_map
        .into_iter()
        .map(|(label, (remaining_percent, reset_time))| AntigravityQuotaBucket {
            label: label.to_string(),
            remaining_percent,
            reset_time,
        })
        .collect();

    Ok(LiveAntigravityStatus {
        email,
        via_cli: false,
        plan_name: plan_name.clone(),
        usage: AntigravityUsage {
            fetched_at: now_unix_seconds(),
            plan_name,
            buckets,
        },
    })
}

// A quota request is not a prerequisite for detecting a local login. Conversely,
// a remembered username without credentials must not be presented as a verified login.
pub async fn sync_login_status(store: &mut AccountStore) {
    let (mut live, mut ide_live) = tokio::join!(fetch_live_status_for(false), fetch_live_status_for(true));
    let desktop_fallback = matches!(&live, Err(LiveStatusError::Unavailable(_)));
    let ide_fallback = matches!(&ide_live, Err(LiveStatusError::Unavailable(_)));
    if desktop_fallback || ide_fallback {
        let (desktop, ide) = fetch_cli_statuses(desktop_fallback, ide_fallback).await;
        if desktop_fallback { live = desktop; }
        if ide_fallback { ide_live = ide; }
    }

    store.antigravity_login = match live {
        Ok(status) => {
            let email = status.email.clone();
            let usage = status.usage.clone();
            let via_cli = status.via_cli;
            if capture_current_account(store, Some(status)).is_ok() {
                if via_cli { LoginStatus::CliVerified(email) } else { LoginStatus::Live(email) }
            } else if via_cli && !read_app_storage_username().is_some_and(|local| local.eq_ignore_ascii_case(&email)) {
                capture_desktop_local_status(store, "刷新期间桌面登录账号发生变化".into())
            } else {
                store.active_antigravity_id = None;
                if let Some(account) = store.antigravity_accounts.iter_mut()
                    .find(|a| a.email.eq_ignore_ascii_case(&email))
                {
                    account.plan_name = if via_cli { usage.plan_name.clone() } else { usage.plan_name.clone().or(account.plan_name.take()) };
                    account.usage = Some(usage);
                    account.usage_error = None;
                    store.active_antigravity_id = Some(account.id.clone());
                }
                if via_cli { LoginStatus::CliVerifiedWithoutBackup(email) } else { LoginStatus::LiveWithoutBackup(email) }
            }
        }
        Err(LiveStatusError::LoggedOut) => {
            store.active_antigravity_id = None;
            LoginStatus::LoggedOut
        }
        Err(LiveStatusError::Unavailable(reason)) => capture_desktop_local_status(store, reason),
    };

    store.antigravity_ide_login = match ide_live {
        Ok(status) => {
            let email = status.email.clone();
            let usage = status.usage.clone();
            let via_cli = status.via_cli;
            if capture_current_ide_account(store, Some(status)).is_ok() {
                if via_cli { LoginStatus::CliVerified(email) } else { LoginStatus::Live(email) }
            } else if via_cli && !read_ide_login_email().is_some_and(|local| local.eq_ignore_ascii_case(&email)) {
                // A login switch during capture must never make the previous
                // CLI account appear active in the IDE.
                capture_ide_local_status(store, "刷新期间 IDE 登录账号发生变化".into())
            } else {
                store.active_antigravity_ide_id = None;
                if let Some(account) = store.antigravity_ide_accounts.iter_mut()
                    .find(|a| a.email.eq_ignore_ascii_case(&email))
                {
                    account.plan_name = if via_cli { usage.plan_name.clone() } else { usage.plan_name.clone().or(account.plan_name.take()) };
                    account.usage = Some(usage);
                    account.usage_error = None;
                    store.active_antigravity_ide_id = Some(account.id.clone());
                }
                if via_cli { LoginStatus::CliVerifiedWithoutBackup(email) } else { LoginStatus::LiveWithoutBackup(email) }
            }
        }
        Err(LiveStatusError::LoggedOut) => {
            store.active_antigravity_ide_id = None;
            LoginStatus::LoggedOut
        }
        Err(LiveStatusError::Unavailable(reason)) => capture_ide_local_status(store, reason),
    };
}

fn capture_desktop_local_status(store: &mut AccountStore, reason: String) -> LoginStatus {
    match capture_current_account(store, None) {
        Ok(email) => {
            if let Some(account) = store.antigravity_accounts.iter_mut().find(|a| a.email.eq_ignore_ascii_case(&email)) {
                account.usage_error = Some(reason);
            }
            LoginStatus::Local(email)
        }
        Err(_) => {
            store.active_antigravity_id = None;
            LoginStatus::NotDetected
        }
    }
}

fn capture_ide_local_status(store: &mut AccountStore, reason: String) -> LoginStatus {
    match capture_current_ide_account(store, None) {
        Ok(email) => {
            if let Some(account) = store.antigravity_ide_accounts.iter_mut().find(|a| a.email.eq_ignore_ascii_case(&email)) {
                account.usage_error = Some(reason);
            }
            LoginStatus::Local(email)
        }
        Err(_) => {
            store.active_antigravity_ide_id = None;
            LoginStatus::NotDetected
        }
    }
}

pub fn capture_current_account(
    store: &mut AccountStore,
    live: Option<LiveAntigravityStatus>,
) -> Result<String, String> {
    let email = live
        .as_ref()
        .map(|l| l.email.clone())
        .or_else(read_app_storage_username)
        .ok_or_else(|| "无法识别当前 Antigravity 登录账号（请先打开 Antigravity）".to_string())?;

    let local_email = read_app_storage_username();
    if local_email.as_deref().is_some_and(|local| !local.eq_ignore_ascii_case(&email))
        || (live.as_ref().is_some_and(|status| status.via_cli) && local_email.is_none())
    {
        return Err("实时登录账号与本地凭据账号不一致，暂不备份".to_string());
    }

    let keychain_secret = read_keychain_secret(KEYCHAIN_SERVICE, KEYCHAIN_DEFAULT_ACCOUNT);
    let scoped_account = read_credential_user_scope().map(|s| format!("antigravity-{s}"));
    let scoped_secret = scoped_account
        .as_deref()
        .and_then(|acct| read_keychain_secret(KEYCHAIN_SERVICE, acct));

    if keychain_secret.is_none() && scoped_secret.is_none() {
        return Err("未在系统钥匙串中找到 Antigravity 凭证".to_string());
    }

    let via_cli = live.as_ref().is_some_and(|l| l.via_cli);
    let plan_name = live.as_ref().and_then(|l| l.plan_name.clone());
    let usage = live.map(|l| l.usage);

    if let Some(existing) = store
        .antigravity_accounts
        .iter_mut()
        .find(|a| a.email.eq_ignore_ascii_case(&email))
    {
        if keychain_secret.is_some() {
            existing.keychain_secret = keychain_secret;
        }
        if scoped_secret.is_some() {
            existing.scoped_keychain_account = scoped_account;
            existing.scoped_keychain_secret = scoped_secret;
        }
        // A CLI response without a plan must not show a stale paid badge.
        if via_cli || plan_name.is_some() {
            existing.plan_name = plan_name;
        }
        if usage.is_some() {
            existing.usage = usage;
            existing.usage_error = None;
        }
        existing.updated_at = now_unix_seconds();
        store.active_antigravity_id = Some(existing.id.clone());
        return Ok(existing.email.clone());
    }

    let id = Uuid::new_v4().to_string();
    store.antigravity_accounts.push(AntigravityAccount {
        id: id.clone(),
        email: email.clone(),
        plan_name,
        keychain_secret,
        scoped_keychain_account: scoped_account,
        scoped_keychain_secret: scoped_secret,
        vscdb_oauth_token: None,
        usage,
        usage_error: None,
        updated_at: now_unix_seconds(),
    });
    store.active_antigravity_id = Some(id);
    Ok(email)
}

pub fn switch_account(store: &mut AccountStore, target_id: &str) -> Result<String, String> {
    let target_idx = store
        .antigravity_accounts
        .iter()
        .position(|a| a.id == target_id)
        .ok_or_else(|| "找不到目标 Antigravity 账号".to_string())?;

    process::stop_antigravity_desktop()?;

    // 切换前先将当前活跃账号的最新 Keychain 凭证回写保存
    if let Some(current_email) = read_app_storage_username() {
        if let Some(active) = store
            .antigravity_accounts
            .iter_mut()
            .find(|a| a.email.eq_ignore_ascii_case(&current_email))
        {
            if let Some(secret) = read_keychain_secret(KEYCHAIN_SERVICE, KEYCHAIN_DEFAULT_ACCOUNT) {
                active.keychain_secret = Some(secret);
            }
            if let Some(scope) = read_credential_user_scope() {
                let acct = format!("antigravity-{scope}");
                if let Some(sec) = read_keychain_secret(KEYCHAIN_SERVICE, &acct) {
                    active.scoped_keychain_account = Some(acct);
                    active.scoped_keychain_secret = Some(sec);
                }
            }
            active.updated_at = now_unix_seconds();
        }
    }

    let target = &store.antigravity_accounts[target_idx];
    if let Some(secret) = target.keychain_secret.as_deref() {
        write_keychain_secret(KEYCHAIN_SERVICE, KEYCHAIN_DEFAULT_ACCOUNT, secret)?;
    }
    if let (Some(acct), Some(sec)) = (
        target.scoped_keychain_account.as_deref(),
        target.scoped_keychain_secret.as_deref(),
    ) {
        write_keychain_secret(KEYCHAIN_SERVICE, acct, sec)?;
    }
    write_app_storage_username(&target.email)?;

    let email = target.email.clone();
    store.active_antigravity_id = Some(target.id.clone());
    save_store(store)?;

    if let Some(app_path) = process::find_antigravity_app_path() {
        process::launch_app(&app_path)?;
    }

    Ok(email)
}

pub fn capture_current_ide_account(
    store: &mut AccountStore,
    live: Option<LiveAntigravityStatus>,
) -> Result<String, String> {
    let path = antigravity_ide_vscdb_path()?;
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| "无法读取 Antigravity IDE 本地凭据".to_string())?;
    let (oauth_token, user_status, model_credits, profile_url): (Option<String>, Option<String>, Option<String>, Option<String>) = conn.query_row(
        "SELECT (SELECT value FROM ItemTable WHERE key = ?1), (SELECT value FROM ItemTable WHERE key = ?2), (SELECT value FROM ItemTable WHERE key = ?3), (SELECT value FROM ItemTable WHERE key = ?4)",
        [VSCDB_OAUTH_KEY, VSCDB_USER_STATUS_KEY, VSCDB_MODEL_CREDITS_KEY, VSCDB_PROFILE_URL_KEY],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).map_err(|_| "无法读取 Antigravity IDE 本地凭据".to_string())?;
    let oauth_token = oauth_token.filter(|value| !value.is_empty())
        .ok_or_else(|| "未在 Antigravity IDE state.vscdb 中找到登录凭证".to_string())?;

    let email = live
        .as_ref()
        .map(|l| l.email.clone())
        .or_else(|| {
            user_status
                .as_deref()
                .and_then(extract_email_from_vscdb_user_status)
        })
        .ok_or_else(|| "无法从 Antigravity IDE 解析当前登录邮箱".to_string())?;

    let via_cli = live.as_ref().is_some_and(|l| l.via_cli);
    let local_email = user_status.as_deref().and_then(extract_email_from_vscdb_user_status);
    if local_email.as_deref().is_some_and(|local| !local.eq_ignore_ascii_case(&email))
        || (via_cli && local_email.is_none())
    {
        return Err("实时 IDE 登录账号与本地凭据账号不一致，暂不备份".to_string());
    }
    let plan_name = live.as_ref().and_then(|l| l.plan_name.clone());
    let usage = live.map(|l| l.usage);

    if let Some(existing) = store
        .antigravity_ide_accounts
        .iter_mut()
        .find(|a| a.email.eq_ignore_ascii_case(&email))
    {
        existing.oauth_token = oauth_token;
        if user_status.is_some() {
            existing.user_status = user_status;
        }
        if model_credits.is_some() {
            existing.model_credits = model_credits;
        }
        if profile_url.is_some() {
            existing.profile_url = profile_url;
        }
        if via_cli || plan_name.is_some() {
            existing.plan_name = plan_name;
        }
        if usage.is_some() {
            existing.usage = usage;
            existing.usage_error = None;
        }
        existing.updated_at = now_unix_seconds();
        store.active_antigravity_ide_id = Some(existing.id.clone());
        return Ok(existing.email.clone());
    }

    let id = Uuid::new_v4().to_string();
    store.antigravity_ide_accounts.push(AntigravityIdeAccount {
        id: id.clone(),
        email: email.clone(),
        plan_name,
        oauth_token,
        user_status,
        model_credits,
        profile_url,
        usage,
        usage_error: None,
        updated_at: now_unix_seconds(),
    });
    store.active_antigravity_ide_id = Some(id);
    Ok(email)
}

pub fn switch_ide_account(store: &mut AccountStore, target_id: &str) -> Result<String, String> {
    let target_idx = store
        .antigravity_ide_accounts
        .iter()
        .position(|a| a.id == target_id)
        .ok_or_else(|| "找不到目标 Antigravity IDE 账号".to_string())?;

    process::stop_antigravity_ide_desktop()?;

    // 切换前备份当前活跃 IDE 账号的最新 state.vscdb 状态
    if let (Some(cur_oauth), Some(cur_status)) = (
        read_vscdb_key(VSCDB_OAUTH_KEY),
        read_vscdb_key(VSCDB_USER_STATUS_KEY),
    ) {
        if let Some(cur_email) = extract_email_from_vscdb_user_status(&cur_status) {
            if let Some(active) = store
                .antigravity_ide_accounts
                .iter_mut()
                .find(|a| a.email.eq_ignore_ascii_case(&cur_email))
            {
                active.oauth_token = cur_oauth;
                active.user_status = Some(cur_status);
                active.model_credits = read_vscdb_key(VSCDB_MODEL_CREDITS_KEY);
                active.profile_url = read_vscdb_key(VSCDB_PROFILE_URL_KEY);
                active.updated_at = now_unix_seconds();
            }
        }
    }

    let vscdb_path = antigravity_ide_vscdb_path()?;
    if !vscdb_path.is_file() {
        return Err(format!("未找到 Antigravity IDE 数据库: {}", vscdb_path.display()));
    }
    let conn = Connection::open(&vscdb_path).map_err(|e| format!("打开 state.vscdb 失败: {e}"))?;

    let target = &store.antigravity_ide_accounts[target_idx];
    write_vscdb_key(&conn, VSCDB_OAUTH_KEY, Some(&target.oauth_token))?;
    write_vscdb_key(&conn, VSCDB_USER_STATUS_KEY, target.user_status.as_deref())?;
    write_vscdb_key(
        &conn,
        VSCDB_MODEL_CREDITS_KEY,
        target.model_credits.as_deref(),
    )?;
    write_vscdb_key(&conn, VSCDB_PROFILE_URL_KEY, target.profile_url.as_deref())?;
    drop(conn);

    let email = target.email.clone();
    store.active_antigravity_ide_id = Some(target.id.clone());
    save_store(store)?;

    if let Some(app_path) = process::find_antigravity_ide_app_path() {
        process::launch_app(&app_path)?;
    }

    Ok(email)
}

pub async fn login_new_ide_account_and_save(store: &mut AccountStore) -> Result<String, String> {
    // 先备份当前活跃 IDE 账号
    let prev_live = fetch_ide_live_status().await.ok();
    let _ = capture_current_ide_account(store, prev_live);
    let _ = save_store(store);

    let app_path = process::find_antigravity_ide_app_path()
        .ok_or_else(|| "未找到已安装的 Antigravity IDE.app".to_string())?;

    process::stop_antigravity_ide_desktop()?;

    // 清除 state.vscdb 认证键以触发 IDE 重新登录
    let vscdb_path = antigravity_ide_vscdb_path()?;
    if vscdb_path.is_file() {
        let conn = Connection::open(&vscdb_path).map_err(|e| format!("打开 state.vscdb 失败: {e}"))?;
        write_vscdb_key(&conn, VSCDB_OAUTH_KEY, None)?;
        write_vscdb_key(&conn, VSCDB_USER_STATUS_KEY, None)?;
        write_vscdb_key(&conn, VSCDB_MODEL_CREDITS_KEY, None)?;
        write_vscdb_key(&conn, VSCDB_PROFILE_URL_KEY, None)?;
    }

    process::launch_app(&app_path)?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if tokio::time::Instant::now() >= deadline {
            return Err("等待 Antigravity IDE 新账号登录超时（3分钟）".to_string());
        }

        if read_vscdb_key(VSCDB_OAUTH_KEY).is_some()
            && read_vscdb_key(VSCDB_USER_STATUS_KEY).is_some()
        {
            let live = fetch_live_status_for(true).await.ok();
            if let Ok(email) = capture_current_ide_account(store, live) {
                save_store(store)?;
                return Ok(email);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn delete_keychain_secret(service: &str, account: &str) {
    let _ = Command::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", service, "-a", account])
        .output();
}

#[cfg(target_os = "windows")]
fn delete_keychain_secret(service: &str, account: &str) {
    let target = format!("{service}:{account}");
    if let Ok(entry) = keyring::Entry::new_with_target(&target, service, account) {
        let _ = entry.delete_credential();
    }
    if let Ok(entry) = keyring::Entry::new(service, account) {
        let _ = entry.delete_credential();
    }
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn delete_keychain_secret(service: &str, account: &str) {
    if let Ok(entry) = keyring::Entry::new(service, account) {
        let _ = entry.delete_credential();
    }
}

pub async fn login_new_account_and_save(store: &mut AccountStore) -> Result<String, String> {
    // 先备份当前活跃账号，避免凭证丢失
    let prev_live = fetch_live_status().await.ok();
    let prev_email = prev_live
        .as_ref()
        .map(|l| l.email.clone())
        .or_else(read_app_storage_username);
    if prev_email.is_some() {
        let _ = capture_current_account(store, prev_live);
        let _ = save_store(store);
    }

    let app_path = process::find_antigravity_app_path()
        .ok_or_else(|| "未找到已安装的 Antigravity.app".to_string())?;

    process::stop_antigravity_desktop()?;

    // 清除当前活跃 Keychain 条目以触发 Antigravity 重新登录
    delete_keychain_secret(KEYCHAIN_SERVICE, KEYCHAIN_DEFAULT_ACCOUNT);
    if let Some(scope) = read_credential_user_scope() {
        delete_keychain_secret(KEYCHAIN_SERVICE, &format!("antigravity-{scope}"));
    }

    process::launch_app(&app_path)?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if tokio::time::Instant::now() >= deadline {
            return Err("等待 Antigravity 新账号登录超时（3分钟）".to_string());
        }

        let has_secret = read_keychain_secret(KEYCHAIN_SERVICE, KEYCHAIN_DEFAULT_ACCOUNT).is_some()
            || read_credential_user_scope().is_some_and(|s| {
                read_keychain_secret(KEYCHAIN_SERVICE, &format!("antigravity-{s}")).is_some()
            });
        if !has_secret {
            continue;
        }

        // CLI authentication is independent of the newly launched desktop.
        // Do not accept its previously signed-in account as a fresh desktop login.
        match fetch_live_status_for(false).await {
            Ok(live) => {
                if let Ok(email) = capture_current_account(store, Some(live)) {
                    save_store(store)?;
                    return Ok(email);
                }
                continue;
            }
            Err(LiveStatusError::LoggedOut) => continue,
            Err(LiveStatusError::Unavailable(_)) => {}
        }

        if let Some(username) = read_app_storage_username() {
            let changed = prev_email
                .as_deref()
                .map(|prev| !prev.eq_ignore_ascii_case(&username))
                .unwrap_or(true);
            if changed {
                let email = capture_current_account(store, None)?;
                save_store(store)?;
                return Ok(email);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_user_status_payload;
    use serde_json::json;

    // Opt-in smoke test on a machine with Antigravity and matching signed-in CLI.
    // Reads real status/usage, never saves or prints personal account data.
    #[tokio::test]
    #[ignore = "requires an installed and authenticated Antigravity CLI"]
    async fn cli_live_smoke() {
        let status = super::fetch_live_status().await
            .expect("new desktop falls back to matching signed-in Antigravity CLI");
        assert!(status.via_cli);
        assert!(!status.usage.buckets.is_empty());
        assert!(status.usage.buckets.iter().all(|b| (0.0..=100.0).contains(&b.remaining_percent)));
    }

    #[tokio::test]
    #[ignore = "requires installed IDE and matching authenticated official CLI"]
    async fn cli_ide_live_smoke() {
        let status = super::fetch_ide_live_status().await.expect("IDE status query succeeds");
        assert!(status.via_cli);
        assert!(!status.usage.buckets.is_empty());
        let expected = status.email.clone();
        let mut store = crate::models::AccountStore::default();
        let email = super::capture_current_ide_account(&mut store, Some(status))
            .expect("IDE credentials and queried quota match");
        assert!(email.eq_ignore_ascii_case(&expected));
        assert!(store.active_antigravity_ide_id.is_some());
        assert!(store.antigravity_ide_accounts[0].usage.as_ref().is_some_and(|usage| !usage.buckets.is_empty()));
        // No credentials are printed or saved.
    }

    #[tokio::test]
    #[ignore = "requires desktop and IDE configured with the same authenticated CLI account"]
    async fn cli_both_surfaces_smoke() {
        let (desktop, ide) = super::fetch_cli_statuses(true, true).await;
        let desktop = desktop.expect("desktop and CLI match");
        let ide = ide.expect("IDE and CLI match");
        assert!(desktop.email.eq_ignore_ascii_case(&ide.email));
        assert!(desktop.via_cli && ide.via_cli);
        assert!(!desktop.usage.buckets.is_empty() && !ide.usage.buckets.is_empty());
        assert_eq!(desktop.usage.fetched_at, ide.usage.fetched_at);
    }

    #[test]
    fn cli_result_is_independently_matched_to_each_surface() {
        let payload = json!({"status":"SUCCESS","command":{"name":"usage","data":{
            "groups":[{"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0.5}]}]
        }}});
        let result = super::parse_cli_usage(&payload, "same@example.com".into());
        assert!(super::validate_surface_cli(&result, Some("same@example.com"), Some("SAME@example.com"), false).is_ok());
        assert!(super::validate_surface_cli(&result, Some("same@example.com"), Some("same@example.com"), true).is_ok());
        assert!(super::validate_surface_cli(&result, Some("different@example.com"), Some("different@example.com"), true).is_err());
        assert!(super::validate_surface_cli(&result, Some("same@example.com"), Some("changed@example.com"), true).is_err());
        assert!(super::validate_surface_cli(&result, None, None, true).is_err());
    }

    #[test]
    fn cli_weekly_only_usage_accepts_free_compatible_response() {
        let payload = json!({
            "status": "SUCCESS", "command": {"name": "usage", "data": {
                "groups": [{"name": "Gemini Models", "buckets": [
                    {"window": "weekly", "name": "Weekly Limit Remaining",
                     "remaining_fraction": 0.9823, "reset_time": "2026-12-30T10:06:11Z"}
                ]}]
            }}
        });
        let status = super::parse_cli_usage(&payload, "free@example.com".into()).unwrap();
        assert!(status.via_cli);
        assert_eq!(status.email, "free@example.com");
        assert_eq!(status.plan_name, None);
        assert_eq!(status.usage.buckets.len(), 1);
        let bucket = &status.usage.buckets[0];
        assert_eq!(bucket.label, "Gemini · 每周");
        assert!((bucket.remaining_percent - 98.23).abs() < 0.001);
        assert_eq!(bucket.reset_time.as_deref(), Some("2026-12-30T10:06:11Z"));
    }

    #[test]
    fn cli_paid_windows_and_zero_quota_are_independent() {
        let payload = json!({
            "status": "SUCCESS", "command": {"name": "usage", "data": {
                "plan_name": "Pro",
                "groups": [{"name": "Gemini Models", "buckets": [
                    {"window": "weekly", "remaining_fraction": 0.25},
                    {"window": "five_hour", "remaining_fraction": 0.0},
                    {"window": "monthly"}
                ]}]
            }}
        });
        let status = super::parse_cli_usage(&payload, "paid@example.com".into()).unwrap();
        assert_eq!(status.plan_name.as_deref(), Some("Pro"));
        assert_eq!(status.usage.buckets.len(), 2);
        assert_eq!(status.usage.buckets[1].remaining_percent, 0.0);
        assert_eq!(status.usage.buckets[1].label, "Gemini · 5 小时");
        assert!(super::parse_cli_usage(&json!({"status":"ERROR"}), "paid@example.com".into()).is_err());
    }

    #[test]
    fn cli_login_requires_explicit_authenticated_email() {
        assert_eq!(super::parse_cli_login_email("Signed in as free@example.com (Google OAuth).").as_deref(),
            Some("free@example.com"));
        assert_eq!(super::parse_cli_login_email("Please sign in as free@example.com"), None);
        assert_eq!(super::parse_cli_login_email("Signed in as API-key"), None);
    }

    #[test]
    fn groups_antigravity_models_by_family_and_takes_min_remaining() {
        let payload = json!({
            "userStatus": {
                "email": "tester@gmail.com",
                "planStatus": { "planInfo": { "planName": "Pro" } },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Gemini 4 Neon (Medium)",
                            "quotaInfo": { "remainingFraction": 0.92, "resetTime": "2026-11-24T09:34:01Z" }
                        },
                        {
                            "label": "Gemini 3.8 Flash (High)",
                            "quotaInfo": { "remainingFraction": 0.85, "resetTime": "2026-11-24T09:00:00Z" }
                        },
                        {
                            "label": "Claude Opus 5.5 (Low)",
                            "quotaInfo": { "remainingFraction": 1.0, "resetTime": "2026-11-24T10:08:56Z" }
                        }
                    ]
                }
            }
        });

        let status = parse_user_status_payload(&payload).expect("parse status");
        assert_eq!(status.email, "tester@gmail.com");
        assert_eq!(status.plan_name.as_deref(), Some("Pro"));
        assert_eq!(status.usage.buckets.len(), 2);
        assert_eq!(status.usage.buckets[0].label, "Claude");
        assert!((status.usage.buckets[0].remaining_percent - 100.0).abs() < 0.01);
        assert_eq!(status.usage.buckets[1].label, "Gemini");
        assert!((status.usage.buckets[1].remaining_percent - 85.0).abs() < 0.01);
    }

    #[test]
    fn login_detection_accepts_free_account_without_quota() {
        let status = parse_user_status_payload(&json!({
            "userStatus": {"email":"free@example.com", "planStatus":{"planInfo":{"planName":"Free"}}}
        })).expect("logged in without quotas");
        assert_eq!(status.email, "free@example.com");
        assert_eq!(status.plan_name.as_deref(), Some("Free"));
        assert!(status.usage.buckets.is_empty());
        assert!(matches!(parse_user_status_payload(&json!({"isLoggedIn":false})), Err(super::LiveStatusError::LoggedOut)));
        assert!(matches!(parse_user_status_payload(&json!({"userStatus":{}})), Err(super::LiveStatusError::Unavailable(_))));
    }

    #[test]
    fn extracts_nested_ide_login_email_at_end_of_status() {
        use base64::Engine;
        let nested = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("tester@example.com");
        let outer = base64::engine::general_purpose::STANDARD.encode(format!("\u{1}{nested}"));
        assert_eq!(super::extract_email_from_vscdb_user_status(&outer).as_deref(), Some("tester@example.com"));
    }

    #[test]
    fn recognizes_csrf_flag_forms_and_correct_app() {
        assert_eq!(super::find_csrf_token(["--csrf_token", "abc"]).as_deref(), Some("abc"));
        assert_eq!(super::find_csrf_token(["--csrf_token=abc"]).as_deref(), Some("abc"));
        assert_eq!(super::find_csrf_token(["--csrf-token", "--other"]), None);
        assert!(super::is_target_server("/Applications/Antigravity IDE.app/language_server --csrf_token=a", true));
        assert!(super::is_target_server("/Applications/Antigravity.app/language_server --csrf-token abc", false));
        assert!(!super::is_target_server("/other/language_server --csrf_token abc", false));
    }

    #[test]
    fn extracts_username_from_new_and_legacy_app_storage_keys() {
        let new_val = json!({
            "agy.onboarding.lastLoginUsername": "new@gmail.com",
            "jetski.onboarding.lastLoginUsername": "old@gmail.com"
        });
        assert_eq!(
            super::extract_app_storage_username(&new_val).as_deref(),
            Some("new@gmail.com")
        );

        let legacy_val = json!({
            "jetski.onboarding.lastLoginUsername": "legacy@gmail.com"
        });
        assert_eq!(
            super::extract_app_storage_username(&legacy_val).as_deref(),
            Some("legacy@gmail.com")
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn decodes_windows_credential_utf8_and_utf16le() {
        let utf8_json = r#"{"token":"abc"}"#;
        assert_eq!(
            super::decode_windows_credential_bytes(utf8_json.as_bytes()).as_deref(),
            Some(utf8_json)
        );

        let utf16_bytes: Vec<u8> = "secret123"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(
            super::decode_windows_credential_bytes(&utf16_bytes).as_deref(),
            Some("secret123")
        );
    }
}
