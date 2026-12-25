use std::collections::HashSet;
use std::rc::Rc;
use std::sync::OnceLock;

use gpui::prelude::FluentBuilder;
use gpui::*;

use crate::antigravity;
use crate::codex;
use crate::models::{
    format_rfc3339_countdown, AccountStore, AntigravityAccount,
    AntigravityIdeAccount, CodexAccount, Platform,
};
use crate::store::{
    export_store_to_path, filter_store_for_export, import_accounts_from_path, load_store,
    save_store, ImportSummary,
};
use crate::tray::TrayController;
use crate::{AppGlobal, refresh::RefreshSettings};
use crate::update::{self, AvailableUpdate};

fn tokio_rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("create tokio runtime")
    })
}

const BG_WINDOW: u32 = 0x16171a;
const BG_SURFACE: u32 = 0x1f2126;
const BG_CARD: u32 = 0x24262d;
const BG_CARD_ACTIVE: u32 = 0x262c36;
const BORDER_SUBTLE: u32 = 0x32353f;
const BORDER_ACTIVE: u32 = 0x3b82f6;
const TEXT_PRIMARY: u32 = 0xf3f4f6;
const TEXT_SECONDARY: u32 = 0x9ca3af;
const TEXT_MUTED: u32 = 0x6b7280;
const ACCENT_BLUE: u32 = 0x3b82f6;
const ACCENT_GREEN: u32 = 0x22c55e;
const ACCENT_AMBER: u32 = 0xf59e0b;
const ACCENT_RED: u32 = 0xef4444;

fn quota_color(remaining_pct: f64) -> Rgba {
    if remaining_pct >= 50.0 {
        rgb(ACCENT_GREEN)
    } else if remaining_pct >= 20.0 {
        rgb(ACCENT_AMBER)
    } else {
        rgb(ACCENT_RED)
    }
}

pub fn refresh_store_quotas_blocking() -> Option<AccountStore> {
    let store = load_store().ok()?;
    refresh_quotas_blocking(store)
}

fn refresh_quotas_blocking(mut store: AccountStore) -> Option<AccountStore> {
    tokio_rt().block_on(async move {
        // Detect both Antigravity sessions independently of quota fetch success.
        antigravity::sync_login_status(&mut store).await;
        if let Ok(client) = codex::create_http_client() {
            for account in &mut store.codex_accounts {
                match codex::fetch_usage(&client, &mut account.auth_json).await {
                    Ok(usage) => {
                        if usage.plan_type.is_some() {
                            account.plan_type = usage.plan_type.clone();
                        }
                        account.usage = Some(usage);
                        account.auth_expired = false;
                        account.usage_error = None;
                    }
                    Err(err) => {
                        if err.is_auth_expired() {
                            account.auth_expired = true;
                            account.usage = None;
                        }
                        account.usage_error = Some(err.into_message());
                    }
                }
            }
        }
        // Always return refreshed tokens and state to the window; a failed save
        // should be indicated instead of discarding the freshly rotated tokens.
        if let Err(err) = save_store(&store) {
            eprintln!("保存刷新结果失败: {err}");
        }
        Some(store)
    })
}

struct ExportSelection {
    codex_ids: HashSet<String>,
    antigravity_ids: HashSet<String>,
    ide_ids: HashSet<String>,
}

impl ExportSelection {
    fn select_all(store: &AccountStore) -> Self {
        Self {
            codex_ids: store.codex_accounts.iter().map(|a| a.id.clone()).collect(),
            antigravity_ids: store
                .antigravity_accounts
                .iter()
                .map(|a| a.id.clone())
                .collect(),
            ide_ids: store
                .antigravity_ide_accounts
                .iter()
                .map(|a| a.id.clone())
                .collect(),
        }
    }

    fn clear(&mut self) {
        self.codex_ids.clear();
        self.antigravity_ids.clear();
        self.ide_ids.clear();
    }

    fn selected_count(&self) -> usize {
        self.codex_ids.len() + self.antigravity_ids.len() + self.ide_ids.len()
    }
}

pub struct MainView {
    store: AccountStore,
    platform: Platform,
    busy: bool,
    status_message: String,
    tray: Option<Rc<TrayController>>,
    export_modal: Option<ExportSelection>,
    cli_guide_expanded: Option<bool>,
    available_update: Option<AvailableUpdate>,
    update_busy: bool,
    update_message: String,
}

impl MainView {
    pub fn new(tray: Option<Rc<TrayController>>, cx: &mut Context<Self>) -> Self {
        let refreshing = cx.global::<AppGlobal>().refresh_running;
        let mut store = load_store().unwrap_or_default();
        // 首次启动时若本地为空，自动探测当前已登录的 Codex 账号
        if !refreshing && store.codex_accounts.is_empty() {
            let _ = codex::capture_current_account(&mut store);
            let _ = save_store(&store);
        }

        let view = Self {
            store,
            platform: Platform::Codex,
            busy: refreshing,
            status_message: if refreshing { "正在刷新额度...".into() } else { "就绪".into() },
            tray,
            export_modal: None,
            cli_guide_expanded: None,
            available_update: None,
            update_busy: false,
            update_message: String::new(),
        };
        view.update_tray_title();

        view
    }

    fn check_for_update(&mut self, cx: &mut Context<Self>) {
        if self.update_busy {
            return;
        }
        self.update_busy = true;
        self.available_update = None;
        self.update_message = "正在检查更新…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = tokio_rt().spawn(update::check()).await;
            let _ = this.update(cx, |this, cx| {
                this.update_busy = false;
                this.update_message = match result {
                    Ok(Ok(update)) => {
                        this.available_update = update;
                        match &this.available_update {
                            Some(update) => format!("发现新版本 {}", update.tag),
                            None => "已是最新正式版".into(),
                        }
                    }
                    Ok(Err(error)) => format!("检查更新失败：{error}"),
                    Err(error) => format!("检查更新失败：{error}"),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn open_update(&mut self, cx: &mut Context<Self>) {
        if self.update_busy {
            return;
        }
        let Some(update) = self.available_update.clone() else {
            return;
        };
        self.update_busy = true;
        self.update_message = if update.action_label() == "安装更新" {
            "正在下载并安装更新…".into()
        } else {
            "正在准备更新…".into()
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = tokio_rt().spawn(update.open()).await;
            let _ = this.update(cx, |this, cx| {
                this.update_busy = false;
                let mut should_quit = false;
                this.update_message = match result {
                    Ok(Ok(outcome)) => {
                        should_quit = outcome.should_quit;
                        outcome.message.into()
                    }
                    Ok(Err(error)) => format!("更新失败：{error}"),
                    Err(error) => format!("更新失败：{error}"),
                };
                cx.notify();
                if should_quit {
                    cx.quit();
                }
            });
        })
        .detach();
    }

    fn update_tray_title(&self) {
        if let Some(ref tray) = self.tray {
            tray.update_from_store(&self.store);
        }
    }

    fn authorize_new_account(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let platform = self.platform;
        self.status_message = match platform {
            Platform::Codex => "已打开浏览器，请在浏览器中完成 OpenAI 登录授权...".to_string(),
            Platform::Antigravity => {
                "已备份当前账号并重启 Antigravity，请在应用中登录新账号...".to_string()
            }
            Platform::AntigravityIde => {
                "已备份当前账号并重启 Antigravity IDE，请在 IDE 中登录新账号...".to_string()
            }
        };
        cx.notify();

        let mut store_clone = self.store.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    tokio_rt().block_on(async move {
                        let msg = match platform {
                            Platform::Codex => {
                                let name = codex::oauth_login_and_save(&mut store_clone).await?;
                                format!("授权成功并已保存 Codex 账号: {name}")
                            }
                            Platform::Antigravity => {
                                let email =
                                    antigravity::login_new_account_and_save(&mut store_clone)
                                        .await?;
                                format!("授权成功并已保存 Antigravity 账号: {email}")
                            }
                            Platform::AntigravityIde => {
                                let email =
                                    antigravity::login_new_ide_account_and_save(&mut store_clone)
                                        .await?;
                                format!("授权成功并已保存 Antigravity IDE 账号: {email}")
                            }
                        };
                        Ok::<(AccountStore, String), String>((store_clone, msg))
                    })
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                cx.activate(true);
                match result {
                    Ok((updated_store, msg)) => {
                        this.store = updated_store;
                        this.status_message = msg;
                        this.update_tray_title();
                        this.refresh_all_quotas(cx);
                    }
                    Err(err) => {
                        this.status_message = format!("授权失败: {err}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn capture_current(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let platform = self.platform;
        self.status_message = match platform {
            Platform::Codex => "正在捕获当前 Codex 账号...".to_string(),
            Platform::Antigravity => "正在捕获当前 Antigravity 账号...".to_string(),
            Platform::AntigravityIde => "正在捕获当前 Antigravity IDE 账号...".to_string(),
        };
        cx.notify();

        let mut store_clone = self.store.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    tokio_rt().block_on(async move {
                        let msg = match platform {
                            Platform::Codex => {
                                let name = codex::capture_current_account(&mut store_clone)?;
                                save_store(&store_clone)?;
                                format!("已捕获 Codex 账号: {name}")
                            }
                            Platform::Antigravity => {
                                let live = antigravity::fetch_live_status().await.ok();
                                let email =
                                    antigravity::capture_current_account(&mut store_clone, live)?;
                                save_store(&store_clone)?;
                                format!("已捕获 Antigravity 账号: {email}")
                            }
                            Platform::AntigravityIde => {
                                let live = antigravity::fetch_ide_live_status().await.ok();
                                let email = antigravity::capture_current_ide_account(
                                    &mut store_clone,
                                    live,
                                )?;
                                save_store(&store_clone)?;
                                format!("已捕获 Antigravity IDE 账号: {email}")
                            }
                        };
                        Ok::<(AccountStore, String), String>((store_clone, msg))
                    })
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok((updated_store, msg)) => {
                        this.store = updated_store;
                        this.status_message = msg;
                        this.update_tray_title();
                        this.refresh_all_quotas(cx);
                    }
                    Err(err) => {
                        this.status_message = err;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_export_modal(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let total = self.store.codex_accounts.len()
            + self.store.antigravity_accounts.len()
            + self.store.antigravity_ide_accounts.len();
        if total == 0 {
            self.status_message = "暂无可导出的账号".to_string();
            cx.notify();
            return;
        }
        self.export_modal = Some(ExportSelection::select_all(&self.store));
        cx.notify();
    }

    fn toggle_export_account(&mut self, platform: Platform, id: &str, cx: &mut Context<Self>) {
        let Some(sel) = self.export_modal.as_mut() else {
            return;
        };
        let set = match platform {
            Platform::Codex => &mut sel.codex_ids,
            Platform::Antigravity => &mut sel.antigravity_ids,
            Platform::AntigravityIde => &mut sel.ide_ids,
        };
        if !set.remove(id) {
            set.insert(id.to_string());
        }
        cx.notify();
    }

    fn toggle_export_platform(&mut self, platform: Platform, cx: &mut Context<Self>) {
        let Some(sel) = self.export_modal.as_mut() else {
            return;
        };
        match platform {
            Platform::Codex => {
                if sel.codex_ids.len() == self.store.codex_accounts.len() {
                    sel.codex_ids.clear();
                } else {
                    sel.codex_ids = self
                        .store
                        .codex_accounts
                        .iter()
                        .map(|a| a.id.clone())
                        .collect();
                }
            }
            Platform::Antigravity => {
                if sel.antigravity_ids.len() == self.store.antigravity_accounts.len() {
                    sel.antigravity_ids.clear();
                } else {
                    sel.antigravity_ids = self
                        .store
                        .antigravity_accounts
                        .iter()
                        .map(|a| a.id.clone())
                        .collect();
                }
            }
            Platform::AntigravityIde => {
                if sel.ide_ids.len() == self.store.antigravity_ide_accounts.len() {
                    sel.ide_ids.clear();
                } else {
                    sel.ide_ids = self
                        .store
                        .antigravity_ide_accounts
                        .iter()
                        .map(|a| a.id.clone())
                        .collect();
                }
            }
        }
        cx.notify();
    }

    fn confirm_export_selected(&mut self, cx: &mut Context<Self>) {
        let Some(sel) = self.export_modal.take() else {
            return;
        };
        let selected_count = sel.selected_count();
        if selected_count == 0 {
            self.export_modal = Some(sel);
            return;
        }
        let store_snapshot = filter_store_for_export(
            &self.store,
            &sel.codex_ids,
            &sel.antigravity_ids,
            &sel.ide_ids,
        );
        cx.notify();

        let default_dir = dirs::desktop_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let suggested = format!(
            "ai-switcher-backup-{}.json",
            chrono::Local::now().format("%Y%m%d")
        );
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));

        cx.spawn(async move |this, cx| {
            let selected = rx.await.ok().and_then(|res| res.ok()).flatten();
            let Some(path) = selected else {
                return;
            };
            let save_res = cx
                .background_executor()
                .spawn(async move {
                    export_store_to_path(&store_snapshot, &path)?;
                    Ok::<std::path::PathBuf, String>(path)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                match save_res {
                    Ok(saved) => {
                        this.status_message =
                            format!("已导出 {selected_count} 个账号到 {}", saved.display());
                    }
                    Err(err) => {
                        this.status_message = format!("导出失败: {err}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn import_accounts(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择要导入的账号 JSON 文件".into()),
        });
        let mut store_clone = self.store.clone();

        cx.spawn(async move |this, cx| {
            let selected = rx.await.ok().and_then(|res| res.ok()).flatten();
            let Some(paths) = selected else {
                return;
            };
            if paths.is_empty() {
                return;
            }

            let import_res = cx
                .background_executor()
                .spawn(async move {
                    let mut total = ImportSummary::default();
                    for path in paths {
                        let s = import_accounts_from_path(&mut store_clone, &path)?;
                        total.codex_added += s.codex_added;
                        total.codex_updated += s.codex_updated;
                        total.antigravity_added += s.antigravity_added;
                        total.antigravity_updated += s.antigravity_updated;
                        total.ide_added += s.ide_added;
                        total.ide_updated += s.ide_updated;
                    }
                    save_store(&store_clone)?;
                    Ok::<(AccountStore, ImportSummary), String>((store_clone, total))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                match import_res {
                    Ok((updated_store, summary)) => {
                        this.store = updated_store;
                        this.status_message = summary.format_message();
                        this.update_tray_title();
                        this.refresh_all_quotas(cx);
                    }
                    Err(err) => {
                        this.status_message = format!("导入失败: {err}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn refresh_all_quotas(&mut self, cx: &mut Context<Self>) {
        if self.busy || !crate::begin_refresh(cx) {
            return;
        }
        self.busy = true;
        self.status_message = "正在刷新额度...".into();
        cx.notify();

        let store = self.store.clone();
        cx.spawn(async move |_this, cx| {
            let result = cx.background_executor()
                .spawn(async move { refresh_quotas_blocking(store) })
                .await;
            let _ = cx.update(|cx| crate::finish_refresh(cx, result));
        })
        .detach();
    }

    pub fn finish_refresh(&mut self, result: Option<AccountStore>, cx: &mut Context<Self>) {
        self.busy = false;
        if let Some(store) = result {
            self.store = store;
            self.status_message = format!("已刷新 · {}", chrono::Local::now().format("%H:%M:%S"));
            self.update_tray_title();
        } else {
            self.status_message = "刷新失败：无法读取账号数据".into();
        }
        cx.notify();
    }

    fn configure_refresh(&mut self, settings: RefreshSettings, cx: &mut Context<Self>) {
        let settings = settings.normalized();
        if let Err(err) = settings.save() {
            self.status_message = format!("保存刷新设置失败：{err}");
            cx.notify();
            return;
        }
        cx.global_mut::<AppGlobal>().refresh.configure(settings, std::time::Instant::now());
        cx.notify();
    }

    fn switch_codex(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status_message = "正在切换 Codex 账号并重启桌面端...".to_string();
        cx.notify();

        let mut store_clone = self.store.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let name = codex::switch_account(&mut store_clone, &id)?;
                    Ok::<(AccountStore, String), String>((store_clone, name))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok((updated, name)) => {
                        this.store = updated;
                        this.status_message = format!("已切换 Codex 至 {name}");
                        this.update_tray_title();
                    }
                    Err(err) => {
                        this.status_message = format!("切换失败: {err}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn switch_antigravity(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status_message = "正在切换 Antigravity 账号并重启应用...".to_string();
        cx.notify();

        let mut store_clone = self.store.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let email = antigravity::switch_account(&mut store_clone, &id)?;
                    Ok::<(AccountStore, String), String>((store_clone, email))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok((updated, email)) => {
                        this.store = updated;
                        this.store.antigravity_login = crate::models::LoginStatus::Local(email.clone());
                        this.status_message = format!("已切换 Antigravity 至 {email}");
                        this.update_tray_title();
                    }
                    Err(err) => {
                        this.status_message = format!("切换失败: {err}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn switch_antigravity_ide(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status_message = "正在切换 Antigravity IDE 账号并重启 IDE...".to_string();
        cx.notify();

        let mut store_clone = self.store.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let email = antigravity::switch_ide_account(&mut store_clone, &id)?;
                    Ok::<(AccountStore, String), String>((store_clone, email))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok((updated, email)) => {
                        this.store = updated;
                        this.store.antigravity_ide_login = crate::models::LoginStatus::Local(email.clone());
                        this.status_message = format!("已切换 Antigravity IDE 至 {email}");
                        this.update_tray_title();
                    }
                    Err(err) => {
                        this.status_message = format!("切换失败: {err}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn delete_codex(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.busy { return; }
        self.store.codex_accounts.retain(|a| a.id != id);
        if self.store.active_codex_id.as_deref() == Some(id) {
            self.store.active_codex_id = None;
        }
        let _ = save_store(&self.store);
        self.status_message = "已移除 Codex 账号".to_string();
        self.update_tray_title();
        cx.notify();
    }

    fn delete_antigravity(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.busy { return; }
        self.store.antigravity_accounts.retain(|a| a.id != id);
        if self.store.active_antigravity_id.as_deref() == Some(id) {
            self.store.active_antigravity_id = None;
        }
        let _ = save_store(&self.store);
        self.status_message = "已移除 Antigravity 账号".to_string();
        self.update_tray_title();
        cx.notify();
    }

    fn delete_antigravity_ide(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.busy { return; }
        self.store.antigravity_ide_accounts.retain(|a| a.id != id);
        if self.store.active_antigravity_ide_id.as_deref() == Some(id) {
            self.store.active_antigravity_ide_id = None;
        }
        let _ = save_store(&self.store);
        self.status_message = "已移除 Antigravity IDE 账号".to_string();
        self.update_tray_title();
        cx.notify();
    }

    fn render_progress_bar(label: &str, remaining_pct: f64, reset_text: String) -> impl IntoElement {
        let clamped = remaining_pct.clamp(0.0, 100.0);
        let fill_color = quota_color(clamped);

        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(label.to_string()),
                            )
                            .child(
                                div()
                                    .text_color(fill_color)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(format!("{clamped:.0}%")),
                            ),
                    )
                    .child(
                        div()
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("重置: {reset_text}")),
                    ),
            )
            .child(
                div()
                    .h(px(6.0))
                    .w_full()
                    .rounded(px(3.0))
                    .bg(rgb(0x16171a))
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(relative((clamped / 100.0) as f32))
                            .rounded(px(3.0))
                            .bg(fill_color),
                    ),
            )
    }

    fn render_codex_card(&self, account: &CodexAccount, cx: &mut Context<Self>) -> impl IntoElement {
        let is_active = self.store.active_codex_id.as_deref() == Some(account.id.as_str());
        let is_expired = account.auth_expired;
        let id_switch = account.id.clone();
        let id_delete = account.id.clone();

        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(14.0))
            .rounded(px(10.0))
            .bg(if is_active {
                rgb(BG_CARD_ACTIVE)
            } else {
                rgb(BG_CARD)
            })
            .border_1()
            .border_color(if is_expired {
                rgb(0x7f1d1d)
            } else if is_active {
                rgb(BORDER_ACTIVE)
            } else {
                rgb(BORDER_SUBTLE)
            });

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded(px(4.0))
                            .bg(if is_expired {
                                rgb(ACCENT_RED)
                            } else if is_active {
                                rgb(ACCENT_GREEN)
                            } else {
                                rgb(TEXT_MUTED)
                            }),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(account.display_name()),
                    )
                    .when_some(account.plan_type.clone(), |el, plan| {
                        el.child(
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(rgb(0x2e3440))
                                .text_xs()
                                .text_color(rgb(0x93c5fd))
                                .child(plan.to_uppercase()),
                        )
                    })
                    .when(is_expired, |el| {
                        el.child(
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(rgb(0x451a1a))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(0xfca5a5))
                                .child("认证失效"),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .when(is_expired, |el| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("cx-relogin-{}", account.id)))
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .bg(rgb(0x991b1b))
                                .text_color(rgb(0xffffff))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.authorize_new_account(cx);
                                }))
                                .child("重新登录"),
                        )
                    })
                    .when(!is_expired, |el| {
                        el.child(
                            div()
                                .id(SharedString::from(format!("cx-switch-{}", account.id)))
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .bg(if is_active {
                                    rgb(0x1e3a2f)
                                } else {
                                    rgb(ACCENT_BLUE)
                                })
                                .text_color(if is_active {
                                    rgb(0x86efac)
                                } else {
                                    rgb(0xffffff)
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !is_active {
                                        this.switch_codex(id_switch.clone(), cx);
                                    }
                                }))
                                .child(if is_active { "当前使用" } else { "切换" }),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("cx-del-{}", account.id)))
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .text_xs()
                            .bg(rgb(0x2d2428))
                            .text_color(rgb(0xfca5a5))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.delete_codex(&id_delete, cx);
                            }))
                            .child("移除"),
                    ),
            );

        card = card.child(header);

        if is_expired {
            let reason = account
                .usage_error
                .clone()
                .unwrap_or_else(|| "认证已失效，请重新登录授权".to_string());
            card = card.child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgb(0x2d1a1a))
                    .border_1()
                    .border_color(rgb(0x5c2323))
                    .text_xs()
                    .text_color(rgb(0xfca5a5))
                    .child(reason),
            );
        } else if let Some(ref usage) = account.usage {
            let mut bars = div().flex().flex_col().gap(px(8.0));
            for window in usage.windows() {
                bars = bars.child(Self::render_progress_bar(
                    &window.label(), window.remaining_percent(), window.reset_countdown(),
                ));
            }
            if usage.windows().next().is_none() {
                bars = bars.child(div().text_xs().text_color(rgb(TEXT_MUTED))
                    .child("账号已识别，但服务端暂无额度窗口"));
            }
            if let Some(ref err) = account.usage_error {
                bars = bars.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xfca5a5))
                        .child(err.clone()),
                );
            }
            card = card.child(bars);
        } else if let Some(ref err) = account.usage_error {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xfca5a5))
                    .child(err.clone()),
            );
        } else {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child("等待刷新额度..."),
            );
        }

        card
    }

    fn render_antigravity_card(
        &self,
        account: &AntigravityAccount,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active = self.store.active_antigravity_id.as_deref() == Some(account.id.as_str());
        let id_switch = account.id.clone();
        let id_delete = account.id.clone();

        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(14.0))
            .rounded(px(10.0))
            .bg(if is_active {
                rgb(BG_CARD_ACTIVE)
            } else {
                rgb(BG_CARD)
            })
            .border_1()
            .border_color(if is_active {
                rgb(BORDER_ACTIVE)
            } else {
                rgb(BORDER_SUBTLE)
            });

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded(px(4.0))
                            .bg(if is_active {
                                rgb(ACCENT_GREEN)
                            } else {
                                rgb(TEXT_MUTED)
                            }),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(account.email.clone()),
                    )
                    .when_some(account.plan_name.clone(), |el, plan| {
                        el.child(
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(rgb(0x2e3440))
                                .text_xs()
                                .text_color(rgb(0xc4b5fd))
                                .child(plan),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id(SharedString::from(format!("ag-switch-{}", account.id)))
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .bg(if is_active {
                                rgb(0x1e3a2f)
                            } else {
                                rgb(ACCENT_BLUE)
                            })
                            .text_color(if is_active {
                                rgb(0x86efac)
                            } else {
                                rgb(0xffffff)
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !is_active {
                                    this.switch_antigravity(id_switch.clone(), cx);
                                }
                            }))
                            .child(if is_active {
                        if matches!(&self.store.antigravity_login, crate::models::LoginStatus::CliVerified(_) | crate::models::LoginStatus::CliVerifiedWithoutBackup(_)) { "当前账号" } else if self.store.antigravity_login.is_live_for(&account.email) { "当前使用" } else { "本地账号" }
                    } else { "切换" }),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("ag-del-{}", account.id)))
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .text_xs()
                            .bg(rgb(0x2d2428))
                            .text_color(rgb(0xfca5a5))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.delete_antigravity(&id_delete, cx);
                            }))
                            .child("移除"),
                    ),
            );

        card = card.child(header);

        if let Some(ref usage) = account.usage {
            let mut bars = div().flex().flex_col().gap(px(8.0));
            if !self.store.antigravity_login.is_live_for(&account.email) {
                bars = bars.child(div().text_xs().text_color(rgb(TEXT_MUTED))
                    .child("上次额度快照（非实时）"));
                if is_active {
                    if let Some(ref reason) = account.usage_error {
                        bars = bars.child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(reason.clone()));
                    }
                }
            }
            if usage.buckets.is_empty() {
                bars = bars.child(div().text_xs().text_color(rgb(TEXT_MUTED))
                    .child("服务端暂无模型额度数据"));
            }
            for bucket in &usage.buckets {
                let reset = bucket
                    .reset_time
                    .as_deref()
                    .map(format_rfc3339_countdown)
                    .unwrap_or_else(|| "-".to_string());
                bars = bars.child(Self::render_progress_bar(
                    &bucket.label,
                    bucket.remaining_percent,
                    reset,
                ));
            }
            card = card.child(bars);
        } else if let Some(ref err) = account.usage_error {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xfca5a5))
                    .child(err.clone()),
            );
        } else {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child("暂无额度快照（切换到该账号后自动采集）"),
            );
        }

        card
    }

    fn render_antigravity_ide_card(
        &self,
        account: &AntigravityIdeAccount,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active =
            self.store.active_antigravity_ide_id.as_deref() == Some(account.id.as_str());
        let id_switch = account.id.clone();
        let id_delete = account.id.clone();

        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(14.0))
            .rounded(px(10.0))
            .bg(if is_active {
                rgb(BG_CARD_ACTIVE)
            } else {
                rgb(BG_CARD)
            })
            .border_1()
            .border_color(if is_active {
                rgb(BORDER_ACTIVE)
            } else {
                rgb(BORDER_SUBTLE)
            });

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded(px(4.0))
                            .bg(if is_active {
                                rgb(ACCENT_GREEN)
                            } else {
                                rgb(TEXT_MUTED)
                            }),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(account.email.clone()),
                    )
                    .when_some(account.plan_name.clone(), |el, plan| {
                        el.child(
                            div()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(rgb(0x2e3440))
                                .text_xs()
                                .text_color(rgb(0x67e8f9))
                                .child(plan),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id(SharedString::from(format!("ide-switch-{}", account.id)))
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .bg(if is_active {
                                rgb(0x1e3a2f)
                            } else {
                                rgb(ACCENT_BLUE)
                            })
                            .text_color(if is_active {
                                rgb(0x86efac)
                            } else {
                                rgb(0xffffff)
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !is_active {
                                    this.switch_antigravity_ide(id_switch.clone(), cx);
                                }
                            }))
                            .child(if is_active {
                        if matches!(&self.store.antigravity_ide_login, crate::models::LoginStatus::CliVerified(_) | crate::models::LoginStatus::CliVerifiedWithoutBackup(_)) { "当前账号" } else if self.store.antigravity_ide_login.is_live_for(&account.email) { "当前使用" } else { "本地账号" }
                    } else { "切换" }),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("ide-del-{}", account.id)))
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .text_xs()
                            .bg(rgb(0x2d2428))
                            .text_color(rgb(0xfca5a5))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.delete_antigravity_ide(&id_delete, cx);
                            }))
                            .child("移除"),
                    ),
            );

        card = card.child(header);

        if let Some(ref usage) = account.usage {
            let mut bars = div().flex().flex_col().gap(px(8.0));
            if !self.store.antigravity_ide_login.is_live_for(&account.email) {
                bars = bars.child(div().text_xs().text_color(rgb(TEXT_MUTED))
                    .child("上次额度快照（非实时）"));
                if is_active {
                    if let Some(ref reason) = account.usage_error {
                        bars = bars.child(div().text_xs().text_color(rgb(TEXT_MUTED)).child(reason.clone()));
                    }
                }
            }
            if usage.buckets.is_empty() {
                bars = bars.child(div().text_xs().text_color(rgb(TEXT_MUTED))
                    .child("服务端暂无模型额度数据"));
            }
            for bucket in &usage.buckets {
                let reset = bucket
                    .reset_time
                    .as_deref()
                    .map(format_rfc3339_countdown)
                    .unwrap_or_else(|| "-".to_string());
                bars = bars.child(Self::render_progress_bar(
                    &bucket.label,
                    bucket.remaining_percent,
                    reset,
                ));
            }
            card = card.child(bars);
        } else if let Some(ref err) = account.usage_error {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(rgb(0xfca5a5))
                    .child(err.clone()),
            );
        } else {
            card = card.child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child("暂无额度快照（打开 Antigravity IDE 后自动采集）"),
            );
        }

        card
    }

    fn render_export_checkbox(checked: bool) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .justify_center()
            .w(px(16.0))
            .h(px(16.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(rgb(if checked { ACCENT_BLUE } else { BORDER_SUBTLE }))
            .bg(rgb(if checked { ACCENT_BLUE } else { BG_WINDOW }))
            .text_xs()
            .font_weight(FontWeight::BOLD)
            .text_color(rgb(0xffffff))
            .when(checked, |el| el.child("✓"))
    }

    fn render_export_group_header(
        &self,
        platform: Platform,
        title: &str,
        selected: usize,
        total: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let all_selected = total > 0 && selected == total;
        let id = match platform {
            Platform::Codex => "export-group-codex",
            Platform::Antigravity => "export-group-ag",
            Platform::AntigravityIde => "export-group-ide",
        };
        div()
            .id(id)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(rgb(BG_SURFACE))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_export_platform(platform, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(Self::render_export_checkbox(all_selected))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(title.to_string()),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child(format!("{selected}/{total}")),
            )
    }

    fn render_export_account_row(
        &self,
        platform: Platform,
        id: String,
        label: String,
        badge: Option<String>,
        checked: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let row_id = SharedString::from(format!("export-row-{id}"));
        let toggle_id = id.clone();
        div()
            .id(row_id)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(6.0))
            .bg(rgb(if checked { BG_CARD_ACTIVE } else { BG_CARD }))
            .border_1()
            .border_color(rgb(if checked { BORDER_ACTIVE } else { BORDER_SUBTLE }))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_export_account(platform, &toggle_id, cx);
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(Self::render_export_checkbox(checked))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(TEXT_PRIMARY))
                            .child(label),
                    ),
            )
            .when_some(badge, |el, plan| {
                el.child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(rgb(0x2c303a))
                        .text_xs()
                        .text_color(rgb(TEXT_SECONDARY))
                        .child(plan),
                )
            })
    }

    fn render_export_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(sel) = self.export_modal.as_ref() else {
            return div().into_any_element();
        };

        let total_count = self.store.codex_accounts.len()
            + self.store.antigravity_accounts.len()
            + self.store.antigravity_ide_accounts.len();
        let selected_count = sel.selected_count();

        let mut body = div()
            .id("export-modal-list")
            .flex_1()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .px(px(16.0))
            .py(px(12.0))
            .overflow_y_scroll();

        if !self.store.codex_accounts.is_empty() {
            body = body.child(self.render_export_group_header(
                Platform::Codex,
                "Codex",
                sel.codex_ids.len(),
                self.store.codex_accounts.len(),
                cx,
            ));
            for acc in &self.store.codex_accounts {
                let checked = sel.codex_ids.contains(&acc.id);
                let label = acc
                    .email
                    .clone()
                    .unwrap_or_else(|| acc.account_id.clone());
                let badge = acc.plan_type.as_ref().map(|p| p.to_uppercase());
                body = body.child(self.render_export_account_row(
                    Platform::Codex,
                    acc.id.clone(),
                    label,
                    badge,
                    checked,
                    cx,
                ));
            }
        }

        if !self.store.antigravity_accounts.is_empty() {
            body = body.child(self.render_export_group_header(
                Platform::Antigravity,
                "Antigravity",
                sel.antigravity_ids.len(),
                self.store.antigravity_accounts.len(),
                cx,
            ));
            for acc in &self.store.antigravity_accounts {
                let checked = sel.antigravity_ids.contains(&acc.id);
                body = body.child(self.render_export_account_row(
                    Platform::Antigravity,
                    acc.id.clone(),
                    acc.email.clone(),
                    acc.plan_name.clone(),
                    checked,
                    cx,
                ));
            }
        }

        if !self.store.antigravity_ide_accounts.is_empty() {
            body = body.child(self.render_export_group_header(
                Platform::AntigravityIde,
                "Antigravity IDE",
                sel.ide_ids.len(),
                self.store.antigravity_ide_accounts.len(),
                cx,
            ));
            for acc in &self.store.antigravity_ide_accounts {
                let checked = sel.ide_ids.contains(&acc.id);
                body = body.child(self.render_export_account_row(
                    Platform::AntigravityIde,
                    acc.id.clone(),
                    acc.email.clone(),
                    acc.plan_name.clone(),
                    checked,
                    cx,
                ));
            }
        }

        div()
            .id("export-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(0x00000099))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _, _, cx| {
                this.export_modal = None;
                cx.notify();
            }))
            .child(
                div()
                    .id("export-modal-dialog")
                    .w(px(460.0))
                    .max_h(px(440.0))
                    .flex()
                    .flex_col()
                    .rounded(px(12.0))
                    .bg(rgb(BG_WINDOW))
                    .border_1()
                    .border_color(rgb(BORDER_SUBTLE))
                    .on_click(|_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(16.0))
                            .py(px(12.0))
                            .border_b_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .child("选择要导出的账号"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("export-select-all")
                                            .px(px(8.0))
                                            .py(px(3.0))
                                            .rounded(px(5.0))
                                            .bg(rgb(0x2b2f3a))
                                            .text_xs()
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.export_modal =
                                                    Some(ExportSelection::select_all(&this.store));
                                                cx.notify();
                                            }))
                                            .child("全选"),
                                    )
                                    .child(
                                        div()
                                            .id("export-clear-all")
                                            .px(px(8.0))
                                            .py(px(3.0))
                                            .rounded(px(5.0))
                                            .bg(rgb(0x2b2f3a))
                                            .text_xs()
                                            .text_color(rgb(TEXT_SECONDARY))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(sel) = this.export_modal.as_mut() {
                                                    sel.clear();
                                                }
                                                cx.notify();
                                            }))
                                            .child("清空"),
                                    ),
                            ),
                    )
                    .child(body)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(16.0))
                            .py(px(12.0))
                            .border_t_1()
                            .border_color(rgb(BORDER_SUBTLE))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(TEXT_SECONDARY))
                                    .child(format!("已选 {selected_count} / {total_count} 个账号")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("export-cancel")
                                            .px(px(12.0))
                                            .py(px(5.0))
                                            .rounded(px(6.0))
                                            .bg(rgb(0x2b2f3a))
                                            .text_xs()
                                            .text_color(rgb(TEXT_PRIMARY))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.export_modal = None;
                                                cx.notify();
                                            }))
                                            .child("取消"),
                                    )
                                    .child(
                                        div()
                                            .id("export-confirm")
                                            .px(px(12.0))
                                            .py(px(5.0))
                                            .rounded(px(6.0))
                                            .bg(rgb(if selected_count > 0 {
                                                ACCENT_BLUE
                                            } else {
                                                0x2b2f3a
                                            }))
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(if selected_count > 0 {
                                                0xffffff
                                            } else {
                                                TEXT_MUTED
                                            }))
                                            .when(selected_count > 0, |el| {
                                                el.cursor_pointer().on_click(cx.listener(
                                                    |this, _, _, cx| {
                                                        this.confirm_export_selected(cx);
                                                    },
                                                ))
                                            })
                                            .child("导出所选"),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}

struct FooterTooltip(SharedString);

impl Render for FooterTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(px(320.0))
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(rgb(BORDER_SUBTLE))
            .bg(rgb(BG_SURFACE))
            .text_xs()
            .text_color(rgb(TEXT_PRIMARY))
            .whitespace_normal()
            .child(self.0.clone())
    }
}

fn footer_tooltip(message: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView {
    let message = message.into();
    move |_, cx| cx.new(|_| FooterTooltip(message.clone())).into()
}

fn footer_status(id: &'static str, message: String) -> impl IntoElement {
    div()
        .id(id)
        .flex_1()
        .min_w(px(0.0))
        .truncate()
        .tooltip(footer_tooltip(message.clone()))
        .child(message)
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_codex = self.platform == Platform::Codex;
        let is_ag = self.platform == Platform::Antigravity;
        let is_ide = self.platform == Platform::AntigravityIde;

        let titlebar = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(48.0))
            .pl(px(if cfg!(target_os = "macos") { 82.0 } else { 16.0 }))
            .pr(px(16.0))
            .bg(rgb(BG_SURFACE))
            .border_b_1()
            .border_color(rgb(BORDER_SUBTLE))
            .child(
                // 平台切换 Segmented Control
                div()
                    .flex()
                    .flex_row()
                    .p(px(3.0))
                    .rounded(px(8.0))
                    .bg(rgb(BG_WINDOW))
                    .gap(px(2.0))
                    .child(
                        div()
                            .id("tab-codex")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .bg(if is_codex {
                                rgb(0x323642)
                            } else {
                                rgb(BG_WINDOW)
                            })
                            .text_color(if is_codex {
                                rgb(TEXT_PRIMARY)
                            } else {
                                rgb(TEXT_SECONDARY)
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.platform = Platform::Codex;
                                cx.notify();
                            }))
                            .child(format!("Codex ({})", self.store.codex_accounts.len())),
                    )
                    .child(
                        div()
                            .id("tab-antigravity")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .bg(if is_ag {
                                rgb(0x323642)
                            } else {
                                rgb(BG_WINDOW)
                            })
                            .text_color(if is_ag {
                                rgb(TEXT_PRIMARY)
                            } else {
                                rgb(TEXT_SECONDARY)
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.platform = Platform::Antigravity;
                                cx.notify();
                            }))
                            .child(format!(
                                "Antigravity ({})",
                                self.store.antigravity_accounts.len()
                            )),
                    )
                    .child(
                        div()
                            .id("tab-antigravity-ide")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .bg(if is_ide {
                                rgb(0x323642)
                            } else {
                                rgb(BG_WINDOW)
                            })
                            .text_color(if is_ide {
                                rgb(TEXT_PRIMARY)
                            } else {
                                rgb(TEXT_SECONDARY)
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.platform = Platform::AntigravityIde;
                                cx.notify();
                            }))
                            .child(format!(
                                "IDE ({})",
                                self.store.antigravity_ide_accounts.len()
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .id("btn-oauth-login")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(rgb(0x1f3a2e))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(0x86efac))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.authorize_new_account(cx);
                            }))
                            .child("登录授权"),
                    )
                    .child(
                        div()
                            .id("btn-capture")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(rgb(0x2b2f3a))
                            .text_xs()
                            .text_color(rgb(TEXT_PRIMARY))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.capture_current(cx);
                            }))
                            .child("捕获当前"),
                    )
                    .child(
                        div()
                            .id("btn-import")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(rgb(0x2b2f3a))
                            .text_xs()
                            .text_color(rgb(TEXT_PRIMARY))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.import_accounts(cx);
                            }))
                            .child("导入"),
                    )
                    .child(
                        div()
                            .id("btn-export")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(rgb(0x2b2f3a))
                            .text_xs()
                            .text_color(rgb(TEXT_PRIMARY))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_export_modal(cx);
                            }))
                            .child("导出"),
                    )
            );

        let mut list = div()
            .id("account-list")
            .flex_1()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(16.0))
            .overflow_y_scroll();

        if let Some((login, hint)) = match self.platform {
            Platform::Codex => None,
            Platform::Antigravity => Some((&self.store.antigravity_login, self.store.antigravity_cli_hint.as_deref())),
            Platform::AntigravityIde => Some((&self.store.antigravity_ide_login, self.store.antigravity_ide_cli_hint.as_deref())),
        } {
            let verified = matches!(login, crate::models::LoginStatus::CliVerified(_) | crate::models::LoginStatus::CliVerifiedWithoutBackup(_));
            let expanded = self.cli_guide_expanded.unwrap_or(!verified);
            let guide_button = |id: &'static str, label: &'static str, command: &'static str| {
                div().id(id).px(px(6.0)).py(px(3.0)).rounded(px(4.0))
                    .bg(rgb(0x2b2f3a)).text_color(rgb(TEXT_PRIMARY)).cursor_pointer()
                    .hover(|style| style.bg(rgb(BORDER_SUBTLE)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(command.to_string()));
                        this.status_message = "命令已复制，请在终端执行".into();
                        cx.notify();
                    }))
                    .child(label)
            };
            let help = div().id("agy-official-docs").text_color(rgb(ACCENT_BLUE))
                .cursor_pointer().child("官方安装")
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Err(error) = crate::process::open_url(antigravity::CLI_INSTALL_URL) {
                        this.status_message = format!("打开官网失败：{error}");
                        cx.notify();
                    }
                }));
            let auth_help = div().id("agy-auth-docs").text_color(rgb(ACCENT_BLUE))
                .cursor_pointer().child("账号帮助")
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Err(error) = crate::process::open_url(antigravity::CLI_AUTH_URL) {
                        this.status_message = format!("打开官网失败：{error}");
                        cx.notify();
                    }
                }));
            list = list.child(div().px(px(10.0)).py(px(8.0)).rounded(px(6.0))
                .bg(rgb(BG_CARD)).text_xs().text_color(rgb(TEXT_SECONDARY))
                .flex().flex_col().gap(px(8.0))
                .child(div().flex().items_center().gap(px(8.0))
                    .child(div().flex_1().min_w(px(0.0)).truncate().child(login.text()))
                    .child(div().id("toggle-cli-guide").flex_shrink_0().cursor_pointer()
                        .text_color(if verified { rgb(ACCENT_GREEN) } else { rgb(ACCENT_BLUE) })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cli_guide_expanded = Some(!expanded);
                            cx.notify();
                        }))
                        .child(if expanded { "收起 CLI 指南" } else { "CLI 使用指南" })))
                .when(expanded, |panel| panel
                    .when_some(hint.map(str::to_string), |panel, reason| {
                        panel.child(div().text_color(rgb(ACCENT_AMBER)).whitespace_normal().child(reason))
                    })
                    .child(div().flex().items_center().gap(px(6.0))
                        .child(div().flex_1().min_w(px(0.0)).whitespace_normal().child(format!("1. 安装或更新官方 agy（{}+）", antigravity::MIN_CLI_VERSION)))
                        .child(help)
                        .child(guide_button("agy-copy-install", "复制安装", antigravity::cli_install_command()))
                        .child(guide_button("agy-copy-update", "复制更新", "agy update")))
                    .child(div().flex().items_center().gap(px(6.0))
                        .child(div().flex_1().min_w(px(0.0)).whitespace_normal().child("2. 在终端登录与 App/IDE 相同的 Google 账号"))
                        .child(auth_help)
                        .child(guide_button("agy-copy-login", "复制登录", "agy login"))
                        .child(guide_button("agy-copy-status", "复制状态", "agy login --status")))
                    .child(div().text_color(rgb(TEXT_MUTED)).whitespace_normal()
                        .child("如需切换 CLI 账号，请先确认现有会话，再按官方帮助退出并重新登录；本工具不会自动退出账号。"))
                    .child(div().flex().items_center().gap(px(6.0))
                        .child(div().flex_1().min_w(px(0.0)).whitespace_normal().child("3. 登录后点击底部「刷新」；仅显示已核验同账号的额度"))
                        .child(guide_button("agy-copy-usage", "复制查询", "agy usage --json")))));
        }

        match self.platform {
            Platform::Codex => {
                if self.store.codex_accounts.is_empty() {
                    list = list.child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .py(px(60.0))
                            .gap(px(8.0))
                            .text_sm()
                            .text_color(rgb(TEXT_MUTED))
                            .child("暂无 Codex 账号，点击右上角「登录授权」「捕获当前」或「导入」"),
                    );
                } else {
                    for acc in &self.store.codex_accounts {
                        list = list.child(self.render_codex_card(acc, cx));
                    }
                }
            }
            Platform::Antigravity => {
                if self.store.antigravity_accounts.is_empty() {
                    list = list.child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .py(px(60.0))
                            .gap(px(8.0))
                            .text_sm()
                            .text_color(rgb(TEXT_MUTED))
                            .child("暂无 Antigravity 账号，打开 Antigravity 登录后点击「捕获当前」或「登录授权」"),
                    );
                } else {
                    for acc in &self.store.antigravity_accounts {
                        list = list.child(self.render_antigravity_card(acc, cx));
                    }
                }
            }
            Platform::AntigravityIde => {
                if self.store.antigravity_ide_accounts.is_empty() {
                    list = list.child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .py(px(60.0))
                            .gap(px(8.0))
                            .text_sm()
                            .text_color(rgb(TEXT_MUTED))
                            .child("暂无 Antigravity IDE 账号，点击「捕获当前」或「登录授权」录入"),
                    );
                } else {
                    for acc in &self.store.antigravity_ide_accounts {
                        list = list.child(self.render_antigravity_ide_card(acc, cx));
                    }
                }
            }
        }

        let refresh_settings = cx.global::<AppGlobal>().refresh.settings;
        let refreshing = cx.global::<AppGlobal>().refresh_running;
        let interval_button = |delta, label| {
            let enabled = refresh_settings.adjusted(delta) != refresh_settings;
            div()
                .id(SharedString::from(format!("refresh-interval-{delta}")))
                .px(px(4.0))
                .py(px(3.0))
                .rounded(px(3.0))
                .text_color(rgb(if enabled { TEXT_SECONDARY } else { TEXT_MUTED }))
                .when(enabled, |button| {
                    button.cursor_pointer().hover(|style| style.bg(rgb(0x323642)))
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let current = cx.global::<AppGlobal>().refresh.settings;
                    let adjusted = current.adjusted(delta);
                    if adjusted != current {
                        this.configure_refresh(adjusted, cx);
                    }
                }))
                .child(label)
        };

        // Keep all refresh and update controls in one compact footer. Fixed controls
        // never shrink; status text uses the remaining width and expands on hover.
        let footer = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .h(px(34.0))
            .px(px(10.0))
            .flex_shrink_0()
            .bg(rgb(BG_SURFACE))
            .border_t_1()
            .border_color(rgb(BORDER_SUBTLE))
            .text_xs()
            .text_color(rgb(TEXT_SECONDARY))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .child(
                        div()
                            .id("btn-refresh")
                            .px(px(7.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(rgb(if self.busy { 0x2b2f3a } else { ACCENT_BLUE }))
                            .text_color(rgb(if self.busy { TEXT_MUTED } else { 0xffffff }))
                            .when(!self.busy, |button| button.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_all_quotas(cx)))
                            .tooltip(footer_tooltip("立即刷新额度"))
                            .child(if refreshing { "刷新中" } else { "刷新" }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(1.0))
                            .px(px(2.0))
                            .rounded(px(4.0))
                            .bg(rgb(BG_WINDOW))
                            .child(interval_button(-10, "−10"))
                            .child(interval_button(-1, "−"))
                            .child(
                                div()
                                    .id("refresh-interval")
                                    .px(px(3.0))
                                    .text_color(rgb(TEXT_PRIMARY))
                                    .tooltip(footer_tooltip("自动刷新间隔（分钟，1–1440）"))
                                    .child(format!("{}分", refresh_settings.interval_minutes)),
                            )
                            .child(interval_button(1, "+"))
                            .child(interval_button(10, "+10")),
                    )
                    .child(
                        div()
                            .id("toggle-auto-refresh")
                            .px(px(5.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(rgb(if refresh_settings.enabled { 0x45272a } else { 0x1f3a2e }))
                            .text_color(rgb(if refresh_settings.enabled { 0xfca5a5 } else { 0x86efac }))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let mut settings = cx.global::<AppGlobal>().refresh.settings;
                                settings.enabled = !settings.enabled;
                                this.configure_refresh(settings, cx);
                            }))
                            .tooltip(footer_tooltip(if refresh_settings.enabled {
                                "暂停自动刷新（仍可手动刷新）"
                            } else {
                                "恢复自动刷新"
                            }))
                            .child(if refresh_settings.enabled { "暂停" } else { "恢复" }),
                    ),
            )
            .child(footer_status("operation-status", self.status_message.clone()))
            .when(!self.update_message.is_empty(), |bar| {
                bar.child(footer_status("update-status", self.update_message.clone()))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .child(format!("v{}", update::CURRENT_VERSION))
                    .child(
                        div()
                            .id("check-update")
                            .text_color(rgb(if self.update_busy { TEXT_MUTED } else { ACCENT_BLUE }))
                            .when(!self.update_busy, |button| button.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| this.check_for_update(cx)))
                            .child("检查更新"),
                    )
                    .when_some(
                        self.available_update.as_ref().filter(|_| !self.update_busy),
                        |bar, update| {
                            bar.child(
                                div()
                                    .id("open-update")
                                    .text_color(rgb(ACCENT_BLUE))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| this.open_update(cx)))
                                    .child(update.action_label()),
                            )
                        },
                    ),
            );

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(BG_WINDOW))
            .text_color(rgb(TEXT_PRIMARY))
            .child(titlebar)
            .child(list)
            .child(footer)
            .when(self.export_modal.is_some(), |el| {
                el.child(self.render_export_modal(cx))
            })
    }
}
