#[cfg(target_os = "macos")]
use std::path::PathBuf;
use std::time::Duration;

use reqwest::Client;
use semver::Version;
use serde::Deserialize;

const RELEASES: &str = "https://github.com/xw-yin/ai-switcher/releases";
const LATEST: &str = "https://api.github.com/repos/xw-yin/ai-switcher/releases/latest";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Clone, Deserialize)]
struct Asset {
    name: String,
    state: String,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    digest: Option<String>,
}

#[derive(Clone)]
pub struct AvailableUpdate {
    pub tag: String,
    asset: Option<Asset>,
    #[cfg(target_os = "macos")]
    app_bundle: Option<PathBuf>,
}

pub struct UpdateOutcome {
    pub message: &'static str,
    pub should_quit: bool,
}

impl UpdateOutcome {
    fn done(message: &'static str) -> Self {
        Self {
            message,
            should_quit: false,
        }
    }

    #[cfg(target_os = "macos")]
    fn restart(message: &'static str) -> Self {
        Self {
            message,
            should_quit: true,
        }
    }
}

impl AvailableUpdate {
    pub fn action_label(&self) -> &'static str {
        #[cfg(target_os = "windows")]
        if self.installer_digest("-setup.exe").is_some() {
            return "安装更新";
        }
        #[cfg(target_os = "macos")]
        if self.app_bundle.is_some() && self.installer_digest(".zip").is_some() {
            return "安装更新";
        }
        if self.asset.is_some() {
            "下载安装包"
        } else {
            "查看发布页"
        }
    }

    pub async fn open(self) -> Result<UpdateOutcome, String> {
        let Some(asset) = &self.asset else {
            crate::process::open_url(&format!("{RELEASES}/tag/{}", self.tag))?;
            return Ok(UpdateOutcome::done("已打开发布页"));
        };
        let url = format!("{RELEASES}/download/{}/{}", self.tag, asset.name);
        #[cfg(target_os = "windows")]
        if let Some(digest) = self.installer_digest("-setup.exe") {
            launch_installer(&url, &asset.name, digest).await?;
            return Ok(UpdateOutcome::done("已启动安装程序，请按提示完成更新"));
        }
        #[cfg(target_os = "macos")]
        if let (Some(target_app), Some(digest)) =
            (self.app_bundle.as_deref(), self.installer_digest(".zip"))
        {
            install_macos_update(&url, &asset.name, digest, target_app).await?;
            return Ok(UpdateOutcome::restart("更新已就绪，正在重启…"));
        }
        crate::process::open_url(&url)?;
        Ok(UpdateOutcome::done("已在浏览器中打开下载，请完成安装"))
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn installer_digest(&self, suffix: &str) -> Option<&str> {
        let asset = self.asset.as_ref()?;
        if !asset.name.ends_with(suffix) {
            return None;
        }
        let digest = asset.digest.as_deref()?.strip_prefix("sha256:")?;
        (digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .then_some(digest)
    }
}

fn client(timeout: Duration) -> Result<Client, String> {
    Client::builder()
        .user_agent(concat!("ai-switcher/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())
}

pub async fn check() -> Result<Option<AvailableUpdate>, String> {
    let response = client(Duration::from_secs(15))?
        .get(LATEST)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err("GitHub 上没有可访问的正式版本".into());
    }
    let release: Release = response
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    #[cfg(target_os = "macos")]
    let app_bundle = current_macos_app_bundle();
    #[cfg(target_os = "macos")]
    let installed = app_bundle.is_some();
    #[cfg(not(target_os = "macos"))]
    let installed =
        std::env::current_exe().is_ok_and(|exe| exe.with_file_name("Uninstall.exe").is_file());

    let mut update = select_update(
        release,
        CURRENT_VERSION,
        asset_suffixes(std::env::consts::OS, std::env::consts::ARCH, installed),
    )?;
    #[cfg(target_os = "macos")]
    if let Some(ref mut u) = update {
        u.app_bundle = app_bundle;
    }
    Ok(update)
}

fn asset_suffixes(os: &str, arch: &str, installed: bool) -> &'static [&'static str] {
    match (os, arch) {
        ("macos", "aarch64") if installed => &[
            "macos-universal.zip",
            "macos-arm64.zip",
            "macos-universal.dmg",
            "macos-arm64.dmg",
        ],
        ("macos", "x86_64") if installed => &[
            "macos-universal.zip",
            "macos-x86_64.zip",
            "macos-universal.dmg",
            "macos-x86_64.dmg",
        ],
        ("macos", "aarch64") => &["macos-universal.dmg", "macos-arm64.dmg"],
        ("macos", "x86_64") => &["macos-universal.dmg", "macos-x86_64.dmg"],
        ("windows", "x86_64") if installed => &["windows-x86_64-setup.exe"],
        ("windows", "x86_64") => &["windows-x86_64.zip"],
        ("linux", "x86_64") => &["linux-x86_64.tar.gz"],
        _ => &[],
    }
}

fn select_update(
    release: Release,
    current: &str,
    suffixes: &[&str],
) -> Result<Option<AvailableUpdate>, String> {
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let version = Version::parse(
        release
            .tag_name
            .strip_prefix('v')
            .unwrap_or(&release.tag_name),
    )
    .map_err(|e| format!("无法识别发布版本号：{e}"))?;
    let current = Version::parse(current).map_err(|e| format!("无法识别当前版本号：{e}"))?;
    if !version.pre.is_empty() || !version.cmp_precedence(&current).is_gt() {
        return Ok(None);
    }
    let asset = suffixes.iter().find_map(|suffix| {
        let name = format!("AI-Switcher-v{version}-{suffix}");
        release
            .assets
            .iter()
            .find(|asset| asset.name == name && asset.state == "uploaded")
    });
    Ok(Some(AvailableUpdate {
        tag: release.tag_name,
        asset: asset.cloned(),
        #[cfg(target_os = "macos")]
        app_bundle: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, assets: &[&str]) -> Release {
        Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: assets
                .iter()
                .map(|&name| Asset {
                    name: name.into(),
                    state: "uploaded".into(),
                    #[cfg(any(target_os = "windows", target_os = "macos"))]
                    digest: None,
                })
                .collect(),
        }
    }

    #[test]
    fn offers_only_newer_stable_versions() {
        let select = |tag| select_update(release(tag, &[]), "0.1.9", &[]).unwrap();
        assert!(select("v0.1.10").is_some());
        assert!(select("v0.1.9").is_none());
        assert!(select("v0.1.8").is_none());
        assert!(select("v0.2.0-beta.1").is_none());
    }

    #[test]
    fn distinguishes_windows_installation_and_portable_packages() {
        let setup = "AI-Switcher-v0.1.10-windows-x86_64-setup.exe";
        let zip = "AI-Switcher-v0.1.10-windows-x86_64.zip";
        for (installed, expected) in [(true, setup), (false, zip)] {
            let update = select_update(
                release("v0.1.10", &[zip, setup]),
                "0.1.9",
                asset_suffixes("windows", "x86_64", installed),
            )
            .unwrap()
            .unwrap();
            assert_eq!(update.asset.unwrap().name, expected);
        }
    }

    #[test]
    fn falls_back_to_release_page_when_platform_package_is_missing() {
        let update = select_update(
            release("v0.1.10", &["AI-Switcher-v0.1.10-macos-x86_64.dmg"]),
            "0.1.9",
            asset_suffixes("macos", "aarch64", false),
        )
        .unwrap()
        .unwrap();
        assert_eq!(update.action_label(), "查看发布页");
    }

    #[test]
    fn prefers_macos_zip_when_running_from_app_bundle() {
        let zip = "AI-Switcher-v0.1.10-macos-universal.zip";
        let dmg = "AI-Switcher-v0.1.10-macos-universal.dmg";
        for (installed, expected) in [(true, zip), (false, dmg)] {
            let update = select_update(
                release("v0.1.10", &[dmg, zip]),
                "0.1.9",
                asset_suffixes("macos", "aarch64", installed),
            )
            .unwrap()
            .unwrap();
            assert_eq!(update.asset.unwrap().name, expected);
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
async fn download_and_verify(
    url: &str,
    dir: &std::path::Path,
    name: &str,
    digest: &str,
) -> Result<std::path::PathBuf, String> {
    use sha2::{Digest, Sha256};
    use std::{fs, io::Write};

    const MAX_INSTALLER_BYTES: usize = 256 * 1024 * 1024;
    let mut response = client(Duration::from_secs(300))?
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| e.to_string())?;
    let dest = dir.join(name);
    let mut file = fs::File::create_new(&dest).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut size = 0;
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        size += chunk.len();
        if size > MAX_INSTALLER_BYTES {
            return Err("安装包大小超出限制".into());
        }
        hash.update(&chunk);
        file.write_all(&chunk).map_err(|e| e.to_string())?;
    }
    drop(file);
    if !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(digest) {
        return Err("安装包 SHA-256 校验失败".into());
    }
    Ok(dest)
}

#[cfg(target_os = "macos")]
fn current_macos_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()?.to_str()? != "MacOS" {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name()?.to_str()? != "Contents" {
        return None;
    }
    let app_bundle = contents_dir.parent()?;
    if app_bundle
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
    {
        Some(app_bundle.to_path_buf())
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
async fn install_macos_update(
    url: &str,
    name: &str,
    digest: &str,
    target_app: &std::path::Path,
) -> Result<(), String> {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    let parent = target_app
        .parent()
        .ok_or_else(|| "无法确定应用安装目录".to_string())?;
    let probe = parent.join(format!(".ai-switcher-write-test-{}", uuid::Uuid::new_v4()));
    fs::File::create_new(&probe).map_err(|_| {
        format!(
            "没有权限写入 {}，请将应用移动到可写目录或手动下载更新",
            parent.display()
        )
    })?;
    let _ = fs::remove_file(&probe);

    let dir = std::env::temp_dir().join(format!("ai-switcher-update-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).map_err(|e| e.to_string())?;

    let result = async {
        let zip_path = download_and_verify(url, &dir, name, digest).await?;
        let extracted = dir.join("extracted");
        fs::create_dir(&extracted).map_err(|e| e.to_string())?;

        let status = Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(&zip_path)
            .arg(&extracted)
            .status()
            .map_err(|e| format!("解压更新包失败：{e}"))?;
        if !status.success() {
            return Err("解压更新包返回非零状态".into());
        }

        let new_app = fs::read_dir(&extracted)
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| {
                p.is_dir()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("app"))
            })
            .ok_or_else(|| "更新包中未找到 .app 应用".to_string())?;

        let _ = Command::new("/usr/bin/xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(&new_app)
            .status();

        let script_path = dir.join("apply-update.sh");
        let script = r#"#!/bin/sh
set -e
PID="$1"
NEW_APP="$2"
TARGET_APP="$3"
STAGE_DIR="$4"
BACKUP_APP="$STAGE_DIR/backup.app"

i=0
while kill -0 "$PID" 2>/dev/null; do
  i=$((i + 1))
  [ "$i" -ge 150 ] && break
  sleep 0.1
done

if [ -e "$TARGET_APP" ]; then
  mv "$TARGET_APP" "$BACKUP_APP"
fi
if ! mv "$NEW_APP" "$TARGET_APP"; then
  [ -e "$BACKUP_APP" ] && mv "$BACKUP_APP" "$TARGET_APP"
  exit 1
fi

/usr/bin/open -na "$TARGET_APP"
rm -rf "$STAGE_DIR"
"#;
        fs::write(&script_path, script).map_err(|e| e.to_string())?;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;

        Command::new("/bin/sh")
            .arg(&script_path)
            .arg(std::process::id().to_string())
            .arg(&new_app)
            .arg(target_app)
            .arg(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("启动更新脚本失败：{e}"))?;

        Ok(())
    }
    .await;

    if result.is_err() {
        let _ = fs::remove_dir_all(&dir);
    }
    result
}

#[cfg(target_os = "windows")]
async fn launch_installer(url: &str, name: &str, digest: &str) -> Result<(), String> {
    use std::{fs, process::Command};

    let dir = std::env::temp_dir().join(format!("ai-switcher-update-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).map_err(|e| e.to_string())?;
    let result = async {
        let installer = download_and_verify(url, &dir, name, digest).await?;
        let mut child = Command::new(&installer)
            .current_dir(&dir)
            .spawn()
            .map_err(|e| format!("无法启动安装程序：{e}"))?;
        let cleanup_dir = dir.clone();
        std::thread::spawn(move || {
            if child.wait().is_ok() {
                let _ = fs::remove_dir_all(cleanup_dir);
            }
        });
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_dir_all(dir);
    }
    result
}
