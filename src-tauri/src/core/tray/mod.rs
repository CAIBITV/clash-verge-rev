use crate::config::{IProfilePreview, IProfiles, IVerge};
use crate::core::lightweight;
use crate::core::tray::menu_def::TrayAction;
use crate::process::AsyncHandler;
use crate::singleton;
use crate::utils::window_manager::WindowManager;
use crate::{
    Type, cmd,
    config::Config,
    core::lightweight::is_in_lightweight_mode,
    feat, logging,
    utils::{dirs::find_target_icons, help},
};
use clash_verge_limiter::{Limiter, SystemClock, SystemLimiter};
use clash_verge_logging::logging_error;
use clash_verge_proxy_view::{DelayHistory, ProxyGroupView, ProxyMemberRef, ProxyViewV1};
use clash_verge_task::scheduled_task::{self, CoalescingJob};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tokio::fs;

use super::handle;
use anyhow::Result;
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::Duration;
use tauri::{
    AppHandle, Wry,
    menu::{CheckMenuItem, IsMenuItem, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
};
use tristr::alias::String;

mod menu_def;
#[cfg(target_os = "macos")]
mod speed_task;
use menu_def::{MenuIds, MenuTexts};

// TODO: 是否需要将可变菜单抽离存储起来，后续直接更新对应菜单实例，无需重新创建菜单(待考虑)

type ProxyMenuItem = (Option<Submenu<Wry>>, Vec<Box<dyn IsMenuItem<Wry>>>);

const TRAY_CLICK_DEBOUNCE_MS: u64 = 300;
pub const TRAY_ID: &str = "clash-verge-rev-tray";

static TOOLTIP_VERSION: LazyLock<&'static str> = LazyLock::new(|| {
    let v = env!("CARGO_PKG_VERSION");
    v.split_once('+').map_or_else(
        || v,
        |(main, rest)| Box::leak(format!("{main}+{}", rest.split('.').next().unwrap_or("")).into_boxed_str()),
    )
});

static TRAY_MENU_REFRESH: LazyLock<CoalescingJob> = LazyLock::new(|| {
    AsyncHandler::start_driver(scheduled_task::coalescing(
        || async { logging_error!(Type::Tray, Tray::global().update_menu().await) },
        || logging!(error, Type::Tray, "Tray menu refresh panicked"),
    ))
});

#[derive(Clone, Copy)]
struct TrayMenuOptions<'a> {
    mode: Option<&'a str>,
    system_proxy_enabled: bool,
    tun_mode_enabled: bool,
    is_lightweight_mode: bool,
    include_proxy_groups: bool,
}

#[derive(Clone)]
struct TrayState {}

enum IconKind {
    Common,
    SysProxy,
    Tun,
}

pub struct Tray {
    limiter: SystemLimiter,
    #[cfg(target_os = "macos")]
    speed_controller: speed_task::TraySpeedController,
}

impl TrayState {
    async fn get_tray_icon(verge: &IVerge) -> (bool, Cow<'_, [u8]>) {
        let tun_mode = verge.enable_tun_mode.unwrap_or(false) && crate::core::runstate::RUN_STATE.state().tun_capable();
        let system_mode = verge.enable_system_proxy.unwrap_or(false);
        let kind = if tun_mode {
            IconKind::Tun
        } else if system_mode {
            IconKind::SysProxy
        } else {
            IconKind::Common
        };
        Self::load_icon(verge, kind).await
    }

    async fn load_icon(verge: &IVerge, kind: IconKind) -> (bool, Cow<'_, [u8]>) {
        let (custom_enabled, icon_name) = match kind {
            IconKind::Common => (verge.common_tray_icon.unwrap_or(false), "common"),
            IconKind::SysProxy => (verge.sysproxy_tray_icon.unwrap_or(false), "sysproxy"),
            IconKind::Tun => (verge.tun_tray_icon.unwrap_or(false), "tun"),
        };

        if custom_enabled
            && let Ok(Some(path)) = find_target_icons(icon_name)
            && let Ok(data) = fs::read(path).await
        {
            return (true, Cow::Owned(data));
        }

        Self::default_icon(verge, kind)
    }

    #[allow(clippy::missing_const_for_fn)]
    fn default_icon(verge: &IVerge, kind: IconKind) -> (bool, Cow<'_, [u8]>) {
        #[cfg(target_os = "macos")]
        {
            let is_mono = verge.tray_icon.as_deref().unwrap_or("monochrome") == "monochrome";
            if is_mono {
                return (
                    false,
                    match kind {
                        IconKind::Common => Cow::Borrowed(include_bytes!("../../../icons/tray-icon-mono.ico")),
                        IconKind::SysProxy => {
                            Cow::Borrowed(include_bytes!("../../../icons/tray-icon-sys-mono-new.ico"))
                        }
                        IconKind::Tun => Cow::Borrowed(include_bytes!("../../../icons/tray-icon-tun-mono-new.ico")),
                    },
                );
            }
        }

        #[cfg(not(target_os = "macos"))]
        let _ = verge;

        (
            false,
            match kind {
                IconKind::Common => Cow::Borrowed(include_bytes!("../../../icons/tray-icon.ico")),
                IconKind::SysProxy => Cow::Borrowed(include_bytes!("../../../icons/tray-icon-sys.ico")),
                IconKind::Tun => Cow::Borrowed(include_bytes!("../../../icons/tray-icon-tun.ico")),
            },
        )
    }
}

impl Default for Tray {
    #[allow(clippy::unwrap_used)]
    fn default() -> Self {
        Self {
            limiter: Limiter::new(Duration::from_millis(TRAY_CLICK_DEBOUNCE_MS), SystemClock),
            #[cfg(target_os = "macos")]
            speed_controller: speed_task::TraySpeedController::new(),
        }
    }
}

singleton!(Tray, TRAY);

impl Tray {
    fn new() -> Self {
        Self::default()
    }

    pub async fn init(&self) -> Result<()> {
        if handle::Handle::global().is_exiting() {
            logging!(debug, Type::Tray, "应用正在退出，跳过托盘初始化");
            return Ok(());
        }

        let app_handle = handle::Handle::app_handle();

        match self.create_tray_from_handle(app_handle).await {
            Ok(_) => {
                logging!(info, Type::Tray, "System tray created successfully");
            }
            Err(e) => {
                logging!(
                    warn,
                    Type::Tray,
                    "System tray creation failed: {e}, Application will continue running without tray icon",
                );
            }
        }
        Ok(())
    }

    pub async fn update_click_behavior(&self) -> Result<()> {
        if handle::Handle::global().is_exiting() {
            logging!(debug, Type::Tray, "应用正在退出，跳过托盘点击行为更新");
            return Ok(());
        }

        let app_handle = handle::Handle::app_handle();
        let tray_event = { Config::verge().await.latest_arc().tray_event.clone() };
        let tray_event = TrayAction::from(tray_event.as_deref().unwrap_or("main_window"));
        let tray = app_handle
            .tray_by_id(TRAY_ID)
            .ok_or_else(|| anyhow::anyhow!("Failed to get main tray"))?;
        match tray_event {
            TrayAction::TrayMenu => tray.set_show_menu_on_left_click(true)?,
            _ => tray.set_show_menu_on_left_click(false)?,
        }
        Ok(())
    }

    pub fn request_menu_refresh() {
        if handle::Handle::global().is_exiting() {
            logging!(debug, Type::Tray, "应用正在退出，跳过托盘菜单刷新请求");
            return;
        }
        TRAY_MENU_REFRESH.request();
    }

    pub async fn update_menu(&self) -> Result<()> {
        if handle::Handle::global().is_exiting() {
            logging!(debug, Type::Tray, "应用正在退出，跳过托盘菜单更新");
            return Ok(());
        }
        let app_handle = handle::Handle::app_handle();
        self.update_menu_internal(app_handle, true).await
    }

    async fn update_menu_internal(&self, app_handle: &AppHandle, include_proxy_groups: bool) -> Result<()> {
        let Some(tray) = app_handle.tray_by_id(TRAY_ID) else {
            logging!(warn, Type::Tray, "Failed to update tray menu: tray not found");
            return Ok(());
        };

        let verge = Config::verge().await;
        let fetch_proxy_groups =
            include_proxy_groups && verge.latest_arc().tray_proxy_groups_display_mode.as_deref() != Some("disable");

        let proxy_view = if fetch_proxy_groups {
            let runtime = Config::runtime().await.latest_arc();
            let mihomo = handle::Handle::mihomo();
            let timeout = Duration::from_millis(1000);
            feat::proxy_view::load_proxy_view(
                runtime.config.as_ref(),
                async {
                    tokio::time::timeout(timeout, mihomo.get_proxies())
                        .await
                        .map_err(|_| tauri_plugin_mihomo::Error::FailedResponse("timeout".into()))?
                },
                async {
                    tokio::time::timeout(timeout, mihomo.get_proxy_providers())
                        .await
                        .map_err(|_| tauri_plugin_mihomo::Error::FailedResponse("timeout".into()))?
                },
            )
            .await
            .ok()
        } else {
            None
        };

        let clash = Config::clash().await;
        let profiles = Config::profiles().await;

        let (tx, rx) = tokio::sync::oneshot::channel();
        let dispatch_handle = app_handle.clone();
        app_handle
            .run_on_main_thread(move || {
                let _ = tx.send((|| -> Result<()> {
                    let verge = verge.latest_arc();
                    let clash = clash.latest_arc();
                    let mode = clash.0.get("mode").and_then(|mode| mode.as_str()).unwrap_or("rule");
                    let menu = build_tray_menu(
                        &dispatch_handle,
                        TrayMenuOptions {
                            mode: Some(mode),
                            system_proxy_enabled: verge.enable_system_proxy.unwrap_or(false),
                            tun_mode_enabled: verge.enable_tun_mode.unwrap_or(false),
                            is_lightweight_mode: is_in_lightweight_mode(),
                            include_proxy_groups,
                        },
                        &verge,
                        &profiles.latest_arc(),
                        proxy_view.as_ref(),
                    )?;
                    logging_error!(Type::Tray, tray.set_menu(Some(menu)));
                    Ok(())
                })());
            })
            .map_err(|e| anyhow::anyhow!("Failed to dispatch tray menu update: {e}"))?;
        rx.await
            .map_err(|_| anyhow::anyhow!("Tray menu update returned no result"))??;

        logging!(debug, Type::Tray, "托盘菜单更新成功");
        Ok(())
    }

    pub async fn update_icon(&self, verge: &IVerge) -> Result<()> {
        if handle::Handle::global().is_exiting() {
            logging!(debug, Type::Tray, "应用正在退出，跳过托盘图标更新");
            return Ok(());
        }

        let app_handle = handle::Handle::app_handle();

        let Some(tray) = app_handle.tray_by_id(TRAY_ID) else {
            logging!(warn, Type::Tray, "Failed to update tray icon: tray not found");
            return Ok(());
        };

        let (_is_custom_icon, icon_bytes) = TrayState::get_tray_icon(verge).await;

        let icon = Some(tauri::image::Image::from_bytes(&icon_bytes)?);
        #[cfg(target_os = "macos")]
        let result = if verge.tray_icon.as_ref().is_none_or(|v| v == "monochrome") {
            tray.set_icon_templated(icon)
        } else {
            tray.set_icon(icon)
        };
        #[cfg(not(target_os = "macos"))]
        let result = tray.set_icon(icon);
        logging_error!(Type::Tray, result);

        Ok(())
    }

    pub async fn update_tooltip(&self) -> Result<()> {
        if handle::Handle::global().is_exiting() {
            logging!(debug, Type::Tray, "应用正在退出，跳过托盘提示更新");
            return Ok(());
        }

        let app_handle = handle::Handle::app_handle();

        let verge = Config::verge().await.latest_arc();
        let system_proxy = verge.enable_system_proxy.unwrap_or(false);
        let tun_mode = verge.enable_tun_mode.unwrap_or(false) && crate::core::runstate::RUN_STATE.state().tun_capable();

        let switch_str = |flag: bool| {
            if flag { "on" } else { "off" }
        };

        let mut current_profile_name = "None".into();
        {
            let profiles = Config::profiles().await;
            let profiles = profiles.latest_arc();
            if let Some(current_profile_uid) = profiles.current.as_ref()
                && let Ok(profile) = profiles.get_item(current_profile_uid)
            {
                current_profile_name = match &profile.name {
                    Some(profile_name) => profile_name.to_string(),
                    None => current_profile_name,
                };
            }
        }

        let sys_proxy_text = clash_verge_i18n::t!("tray.tooltip.systemProxy");
        let tun_text = clash_verge_i18n::t!("tray.tooltip.tun");
        let profile_text = clash_verge_i18n::t!("tray.tooltip.profile");

        let reassembled_version = *TOOLTIP_VERSION;

        let tooltip = format!(
            "Clash Verge {}\n{}: {}\n{}: {}\n{}: {}",
            reassembled_version,
            sys_proxy_text,
            switch_str(system_proxy),
            tun_text,
            switch_str(tun_mode),
            profile_text,
            current_profile_name
        );

        let Some(tray) = app_handle.tray_by_id(TRAY_ID) else {
            logging!(warn, Type::Tray, "Failed to update tray tooltip: tray not found");
            return Ok(());
        };

        logging_error!(Type::Tray, tray.set_tooltip(Some(&tooltip)));

        Ok(())
    }

    pub async fn update_part(&self) -> Result<()> {
        if handle::Handle::global().is_exiting() {
            logging!(debug, Type::Tray, "应用正在退出，跳过托盘局部更新");
            return Ok(());
        }
        let verge = Config::verge().await.data_arc();
        let app_handle = handle::Handle::app_handle();
        self.update_menu_internal(app_handle, false).await?;
        self.update_icon(&verge).await?;
        #[cfg(target_os = "macos")]
        self.update_speed_task(verge.enable_tray_speed.unwrap_or(false));
        self.update_tooltip().await?;
        Ok(())
    }

    pub async fn update_menu_and_icon(&self) {
        logging_error!(Type::Tray, self.update_menu().await);
        let verge = Config::verge().await.data_arc();
        logging_error!(Type::Tray, self.update_icon(&verge).await);
    }

    async fn create_tray_from_handle(&self, app_handle: &AppHandle) -> Result<()> {
        if handle::Handle::global().is_exiting() {
            logging!(debug, Type::Tray, "应用正在退出，跳过托盘创建");
            return Ok(());
        }

        logging!(info, Type::Tray, "正在从AppHandle创建系统托盘");

        let verge = Config::verge().await.data_arc();

        let icon_bytes = TrayState::get_tray_icon(&verge).await.1;
        let icon = tauri::image::Image::from_bytes(&icon_bytes)?;

        let builder = TrayIconBuilder::with_id(TRAY_ID);
        #[cfg(target_os = "macos")]
        let builder = if verge.tray_icon.as_ref().is_none_or(|v| v == "monochrome") {
            builder.icon_templated(icon)
        } else {
            builder.icon(icon)
        };
        #[cfg(not(target_os = "macos"))]
        let builder = builder.icon(icon);

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let show_menu_on_left_click = verge.tray_event.as_ref().is_some_and(|v| v == "tray_menu");

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let builder = builder.show_menu_on_left_click(show_menu_on_left_click);

        let tray = builder.build(app_handle)?;
        tray.on_tray_icon_event(on_tray_icon_event);
        tray.on_menu_event(on_menu_event);
        Ok(())
    }

    fn should_handle_tray_click(&self) -> bool {
        let allow = self.limiter.check();
        if !allow {
            logging!(debug, Type::Tray, "tray click rate limited");
        }
        allow
    }

    #[cfg(target_os = "macos")]
    pub fn update_speed_task(&self, enable_tray_speed: bool) {
        self.speed_controller.update_task(enable_tray_speed);
    }
}

fn create_hotkeys(hotkeys: &Option<Vec<String>>) -> HashMap<&str, &str> {
    hotkeys.as_ref().map_or_default(|h| {
        h.iter()
            .filter_map(|item| {
                let mut parts = item.split(',');
                match (parts.next(), parts.next()) {
                    (Some(func), Some(key)) => {
                        // 托盘菜单的 `accelerator` 在 Linux/Windows 下不支持小键盘按键，Windows 下也不支持 Win 键（前端上报为 `CMD`）
                        let uppercase_key = key.to_uppercase();
                        let unsupported =
                            uppercase_key.contains("NUMPAD") || (cfg!(windows) && uppercase_key.contains("CMD"));
                        if unsupported { None } else { Some((func, key)) }
                    }
                    _ => None,
                }
            })
            .collect::<HashMap<&str, &str>>()
    })
}

fn create_profile_menu_item(
    app_handle: &AppHandle,
    profiles_preview: Vec<IProfilePreview<'_>>,
) -> Result<Vec<CheckMenuItem<Wry>>> {
    profiles_preview
        .into_iter()
        .map(|profile| {
            CheckMenuItem::with_id(
                app_handle,
                format!("profiles_{}", profile.uid),
                profile.name,
                true,
                profile.is_current,
                None::<&str>,
            )
            .map_err(|e| e.into())
        })
        .collect()
}

const TRAY_GROUP_DEPTH_LIMIT: usize = 8;

fn last_delay(history: &[DelayHistory]) -> Option<u16> {
    history.last().map(|history| history.delay)
}

/// Prefers the group's own history, as the dashboard does; the core rarely writes one for
/// selector groups, so the chain of selected members is followed down to a node otherwise.
fn group_delay(groups: &HashMap<&str, &ProxyGroupView>, view: &ProxyViewV1, name: &str) -> Option<u16> {
    let mut group = *groups.get(name)?;
    let mut visited = [""; TRAY_GROUP_DEPTH_LIMIT];
    for depth in 0..TRAY_GROUP_DEPTH_LIMIT {
        if visited[..depth].contains(&group.name.as_str()) {
            return None;
        }
        visited[depth] = group.name.as_str();
        if let Some(delay) = last_delay(&group.history) {
            return Some(delay);
        }
        let now = group.now.as_deref()?;
        match group.members.iter().find(|member| member.name() == now)? {
            ProxyMemberRef::Node { record_id, .. } => return last_delay(&view.records.get(record_id)?.history),
            ProxyMemberRef::Group { name } => group = *groups.get(name.as_str())?,
            ProxyMemberRef::Unresolved { .. } => return None,
        }
    }
    None
}

fn tray_member_delay(
    member: &ProxyMemberRef,
    view: &ProxyViewV1,
    groups: &HashMap<&str, &ProxyGroupView>,
) -> Option<u16> {
    match member {
        ProxyMemberRef::Group { name } => group_delay(groups, view, name),
        ProxyMemberRef::Node { record_id, .. } => last_delay(&view.records.get(record_id)?.history),
        ProxyMemberRef::Unresolved { .. } => None,
    }
}

fn create_proxy_submenus(app_handle: &AppHandle, proxy_mode: &str, view: &ProxyViewV1) -> Vec<Submenu<Wry>> {
    let groups = view
        .groups
        .iter()
        .chain(view.global.iter())
        .map(|group| (group.name.as_str(), group))
        .collect::<HashMap<_, _>>();

    view.groups
        .iter()
        .chain(view.global.iter())
        .filter(|group| (proxy_mode == "global") == (group.name == "GLOBAL") && !group.hidden.unwrap_or_default())
        .filter_map(|group| {
            let group_name = &group.name;
            let now_proxy = group.now.as_deref().unwrap_or_default();
            let group_items: Vec<_> = group
                .members
                .iter()
                .filter_map(|member| {
                    let name = member.name();
                    let item_id = format!("proxy_{group_name}_{name}");
                    let display_text = match tray_member_delay(member, view, &groups) {
                        Some(delay @ 1..=9999) => format!("{name}   | {delay}ms"),
                        _ => format!("{name}   | -ms"),
                    };

                    CheckMenuItem::with_id(app_handle, item_id, display_text, true, name == now_proxy, None::<&str>)
                        .map_err(|e| logging!(warn, Type::Tray, "Failed to create proxy menu item: {}", e))
                        .ok()
                })
                .collect();

            if group_items.is_empty() {
                return None;
            }

            let group_items_refs: Vec<&dyn IsMenuItem<Wry>> =
                group_items.iter().map(|item| item as &dyn IsMenuItem<Wry>).collect();

            Submenu::with_id_and_items(
                app_handle,
                format!("proxy_group_{group_name}"),
                group_name.as_str(),
                true,
                &group_items_refs,
            )
            .map_err(|e| {
                logging!(
                    warn,
                    Type::Tray,
                    "Failed to create proxy group submenu {group_name}: {e}"
                )
            })
            .ok()
        })
        .collect()
}

fn create_proxy_menu_item(
    app_handle: &AppHandle,
    show_proxy_groups_inline: bool,
    proxy_submenus: Vec<Submenu<Wry>>,
    proxies_text: &str,
) -> Result<ProxyMenuItem> {
    let (proxies_submenu, inline_proxy_items) = if show_proxy_groups_inline {
        (
            None,
            proxy_submenus
                .into_iter()
                .map(|submenu| Box::new(submenu) as Box<dyn IsMenuItem<Wry>>)
                .collect(),
        )
    } else if !proxy_submenus.is_empty() {
        let proxy_submenu_refs: Vec<&dyn IsMenuItem<Wry>> = proxy_submenus
            .iter()
            .map(|submenu| submenu as &dyn IsMenuItem<Wry>)
            .collect();

        (
            Some(Submenu::with_id_and_items(
                app_handle,
                MenuIds::PROXIES,
                proxies_text,
                true,
                &proxy_submenu_refs,
            )?),
            Vec::new(),
        )
    } else {
        (None, Vec::new())
    };
    Ok((proxies_submenu, inline_proxy_items))
}

fn build_tray_menu(
    app_handle: &AppHandle,
    options: TrayMenuOptions<'_>,
    verge_settings: &IVerge,
    profiles_config: &IProfiles,
    proxy_view: Option<&ProxyViewV1>,
) -> Result<tauri::menu::Menu<Wry>> {
    let current_proxy_mode = options.mode.unwrap_or("");
    let tun_mode_available = crate::core::runstate::RUN_STATE.state().tun_capable();

    let tray_proxy_groups_display_mode = verge_settings
        .tray_proxy_groups_display_mode
        .as_deref()
        .unwrap_or("default");
    let include_proxy_groups =
        options.include_proxy_groups && verge_settings.tray_proxy_groups_display_mode.as_deref() != Some("disable");

    let show_outbound_modes_inline = verge_settings.tray_inline_outbound_modes.unwrap_or(false);

    let version = env!("CARGO_PKG_VERSION");

    let hotkeys = create_hotkeys(&verge_settings.hotkeys);

    let profile_menu_items: Vec<CheckMenuItem<Wry>> =
        create_profile_menu_item(app_handle, profiles_config.profiles_preview().unwrap_or_default())?;

    let texts = MenuTexts::new();
    let profile_menu_items_refs: Vec<&dyn IsMenuItem<Wry>> = profile_menu_items
        .iter()
        .map(|item| item as &dyn IsMenuItem<Wry>)
        .collect();

    let open_window = &MenuItem::with_id(
        app_handle,
        MenuIds::DASHBOARD,
        &texts.dashboard,
        true,
        hotkeys.get("open_or_close_dashboard").copied(),
    )?;

    let rule_mode = &CheckMenuItem::with_id(
        app_handle,
        MenuIds::RULE_MODE,
        &texts.rule_mode,
        true,
        current_proxy_mode == "rule",
        hotkeys.get("clash_mode_rule").copied(),
    )?;

    let global_mode = &CheckMenuItem::with_id(
        app_handle,
        MenuIds::GLOBAL_MODE,
        &texts.global_mode,
        true,
        current_proxy_mode == "global",
        hotkeys.get("clash_mode_global").copied(),
    )?;

    let direct_mode = &CheckMenuItem::with_id(
        app_handle,
        MenuIds::DIRECT_MODE,
        &texts.direct_mode,
        true,
        current_proxy_mode == "direct",
        hotkeys.get("clash_mode_direct").copied(),
    )?;

    let outbound_modes = if show_outbound_modes_inline {
        None
    } else {
        let current_mode_text = match current_proxy_mode {
            "global" => clash_verge_i18n::t!("tray.global"),
            "direct" => clash_verge_i18n::t!("tray.direct"),
            _ => clash_verge_i18n::t!("tray.rule"),
        };
        let outbound_modes_label = format!("{} ({})", texts.outbound_modes, current_mode_text);
        Some(Submenu::with_id_and_items(
            app_handle,
            MenuIds::OUTBOUND_MODES,
            outbound_modes_label.as_str(),
            true,
            &[
                rule_mode as &dyn IsMenuItem<Wry>,
                global_mode as &dyn IsMenuItem<Wry>,
                direct_mode as &dyn IsMenuItem<Wry>,
            ],
        )?)
    };

    let profiles = &Submenu::with_id_and_items(
        app_handle,
        MenuIds::PROFILES,
        &texts.profiles,
        true,
        &profile_menu_items_refs,
    )?;

    let (proxies_menu, inline_proxy_items) = if include_proxy_groups {
        let proxy_sub_menus = proxy_view.map_or_else(Vec::new, |view| {
            create_proxy_submenus(app_handle, current_proxy_mode, view)
        });

        match tray_proxy_groups_display_mode {
            "default" => create_proxy_menu_item(app_handle, false, proxy_sub_menus, &texts.proxies)?,
            "inline" => create_proxy_menu_item(app_handle, true, proxy_sub_menus, &texts.proxies)?,
            _ => (None, Vec::new()),
        }
    } else {
        (None, Vec::new())
    };

    let system_proxy = &CheckMenuItem::with_id(
        app_handle,
        MenuIds::SYSTEM_PROXY,
        &texts.system_proxy,
        true,
        options.system_proxy_enabled,
        hotkeys.get("toggle_system_proxy").copied(),
    )?;

    let tun_mode = &CheckMenuItem::with_id(
        app_handle,
        MenuIds::TUN_MODE,
        &texts.tun_mode,
        tun_mode_available,
        options.tun_mode_enabled,
        hotkeys.get("toggle_tun_mode").copied(),
    )?;

    let close_all_connections = &MenuItem::with_id(
        app_handle,
        MenuIds::CLOSE_ALL_CONNECTIONS,
        &texts.close_all_connections,
        true,
        None::<&str>,
    )?;

    let lightweight_mode = &CheckMenuItem::with_id(
        app_handle,
        MenuIds::LIGHTWEIGHT_MODE,
        &texts.lightweight_mode,
        true,
        options.is_lightweight_mode,
        hotkeys.get("entry_lightweight_mode").copied(),
    )?;

    let copy_env = &MenuItem::with_id(app_handle, MenuIds::COPY_ENV, &texts.copy_env, true, None::<&str>)?;

    let open_app_dir = &MenuItem::with_id(app_handle, MenuIds::CONF_DIR, &texts.conf_dir, true, None::<&str>)?;

    let open_core_dir = &MenuItem::with_id(app_handle, MenuIds::CORE_DIR, &texts.core_dir, true, None::<&str>)?;

    let open_logs_dir = &MenuItem::with_id(app_handle, MenuIds::LOGS_DIR, &texts.logs_dir, true, None::<&str>)?;

    let open_app_log = &MenuItem::with_id(app_handle, MenuIds::APP_LOG, &texts.app_log, true, None::<&str>)?;

    let open_core_log = &MenuItem::with_id(app_handle, MenuIds::CORE_LOG, &texts.core_log, true, None::<&str>)?;

    let open_dir = &Submenu::with_id_and_items(
        app_handle,
        MenuIds::OPEN_DIR,
        &texts.open_dir,
        true,
        &[open_app_dir, open_core_dir, open_logs_dir, open_app_log, open_core_log],
    )?;

    let restart_clash = &MenuItem::with_id(
        app_handle,
        MenuIds::RESTART_CLASH,
        &texts.restart_clash,
        true,
        None::<&str>,
    )?;

    let restart_app = &MenuItem::with_id(app_handle, MenuIds::RESTART_APP, &texts.restart_app, true, None::<&str>)?;

    let app_version = &MenuItem::with_id(
        app_handle,
        MenuIds::VERGE_VERSION,
        format!("{} {version}", texts.verge_version),
        true,
        None::<&str>,
    )?;

    let more = &Submenu::with_id_and_items(
        app_handle,
        MenuIds::MORE,
        &texts.more,
        true,
        &[
            copy_env as &dyn IsMenuItem<Wry>,
            close_all_connections,
            restart_clash,
            restart_app,
            app_version,
        ],
    )?;

    let quit_accelerator = hotkeys.get("quit").copied();

    #[cfg(target_os = "macos")]
    let quit_accelerator = quit_accelerator.or(Some("Cmd+Q"));

    let quit = &MenuItem::with_id(app_handle, MenuIds::EXIT, &texts.exit, true, quit_accelerator)?;

    let separator = &PredefinedMenuItem::separator(app_handle)?;

    let mut menu_items: Vec<&dyn IsMenuItem<Wry>> = vec![open_window, separator];

    if show_outbound_modes_inline {
        menu_items.extend_from_slice(&[
            rule_mode as &dyn IsMenuItem<Wry>,
            global_mode as &dyn IsMenuItem<Wry>,
            direct_mode as &dyn IsMenuItem<Wry>,
        ]);
    } else if let Some(ref outbound_modes) = outbound_modes {
        menu_items.push(outbound_modes);
    }

    menu_items.extend_from_slice(&[separator, profiles]);

    match tray_proxy_groups_display_mode {
        "default" => {
            menu_items.extend(proxies_menu.iter().map(|item| item as &dyn IsMenuItem<_>));
        }
        "inline" if !inline_proxy_items.is_empty() => {
            menu_items.extend(inline_proxy_items.iter().map(|item| item.as_ref()));
        }
        _ => {}
    }

    menu_items.extend_from_slice(&[
        separator,
        system_proxy as &dyn IsMenuItem<Wry>,
        tun_mode as &dyn IsMenuItem<Wry>,
        separator,
        lightweight_mode as &dyn IsMenuItem<Wry>,
        open_dir as &dyn IsMenuItem<Wry>,
        more as &dyn IsMenuItem<Wry>,
        separator,
        quit as &dyn IsMenuItem<Wry>,
    ]);

    let menu = tauri::menu::MenuBuilder::new(app_handle).items(&menu_items).build()?;
    Ok(menu)
}

fn on_tray_icon_event(_tray_icon: &TrayIcon, tray_event: TrayIconEvent) {
    if matches!(
        tray_event,
        TrayIconEvent::Move { .. } | TrayIconEvent::Leave { .. } | TrayIconEvent::Enter { .. }
    ) {
        return;
    }

    const CLICK_STATE: MouseButtonState = if cfg!(target_os = "linux") {
        MouseButtonState::Up
    } else {
        MouseButtonState::Down
    };
    if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: CLICK_STATE,
        ..
    } = tray_event
    {
        #[allow(clippy::use_self)]
        if !Tray::global().should_handle_tray_click() {
            return;
        }

        AsyncHandler::spawn(|| async move {
            let configured_event = if cfg!(target_os = "linux") {
                None
            } else {
                Config::verge().await.data_arc().tray_event.clone()
            };
            let verge_tray_event = configured_event.as_deref().unwrap_or("main_window");
            let verge_tray_action = TrayAction::from(verge_tray_event);
            logging!(debug, Type::Tray, "tray event: {verge_tray_action:?}");
            match verge_tray_action {
                TrayAction::SystemProxy => {
                    let _ = feat::toggle_system_proxy().await;
                }
                TrayAction::TunMode => {
                    let _ = feat::toggle_tun_mode(None).await;
                }
                TrayAction::MainWindow => {
                    if !lightweight::exit_lightweight_mode().await {
                        WindowManager::show_main_window().await;
                    };
                }
                // tray_menu 模式下菜单由系统原生展示（见 set_show_menu_on_left_click），
                // 左键点击事件无需额外处理
                TrayAction::TrayMenu => {}
                TrayAction::Unknown => {
                    logging!(warn, Type::Tray, "invalid tray event: {}", verge_tray_event);
                }
            };
        });
    }
}

fn on_menu_event(_: &AppHandle, event: MenuEvent) {
    if !Tray::global().should_handle_tray_click() {
        return;
    }
    if event.id.as_ref().is_empty() {
        return;
    }
    AsyncHandler::spawn(|| async move {
        match event.id.as_ref() {
            mode @ (MenuIds::RULE_MODE | MenuIds::GLOBAL_MODE | MenuIds::DIRECT_MODE) => {
                if let Some(final_mode) = mode.strip_circumfix("tray_", "_mode") {
                    logging!(info, Type::ProxyMode, "Switch Proxy Mode To: {}", final_mode);
                    let _ = feat::change_clash_mode(final_mode.into()).await;
                }
            }
            MenuIds::DASHBOARD => {
                logging!(info, Type::Tray, "托盘菜单点击: 打开窗口");
                if !lightweight::exit_lightweight_mode().await {
                    WindowManager::show_main_window().await;
                };
            }
            MenuIds::SYSTEM_PROXY => {
                let _ = feat::toggle_system_proxy().await;
            }
            MenuIds::TUN_MODE => {
                feat::toggle_tun_mode(None).await;
            }
            MenuIds::CLOSE_ALL_CONNECTIONS => {
                if let Err(err) = handle::Handle::mihomo().close_all_connections().await {
                    logging!(error, Type::Tray, "Failed to close all connections from tray: {err}");
                }
            }
            MenuIds::COPY_ENV => {
                if let Err(err) = feat::copy_clash_env().await {
                    logging!(
                        error,
                        Type::Tray,
                        "Failed to copy proxy environment variables from tray: {err:#}"
                    );
                }
            }
            MenuIds::CONF_DIR => {
                let _ = cmd::open_app_dir().await;
            }
            MenuIds::CORE_DIR => {
                let _ = cmd::open_core_dir().await;
            }
            MenuIds::LOGS_DIR => {
                let _ = cmd::open_logs_dir().await;
            }
            MenuIds::APP_LOG => {
                let _ = help::open_app_latest_log();
            }
            MenuIds::CORE_LOG => {
                let _ = help::open_core_latest_log().await;
            }
            MenuIds::RESTART_CLASH => feat::restart_clash_core().await,
            MenuIds::RESTART_APP => feat::restart_app().await,
            MenuIds::LIGHTWEIGHT_MODE => {
                if !is_in_lightweight_mode() {
                    lightweight::entry_lightweight_mode().await;
                } else {
                    lightweight::exit_lightweight_mode().await;
                }
            }
            MenuIds::EXIT => {
                feat::quit().await;
            }
            id if id.starts_with("profiles_") => {
                let profile_index = match id.strip_prefix("profiles_") {
                    Some(index_str) => index_str,
                    None => return,
                };
                feat::toggle_proxy_profile(profile_index.into()).await;
            }
            id if id.starts_with("proxy_") => {
                let rest = match id.strip_prefix("proxy_") {
                    Some(r) => r,
                    None => return,
                };
                let (group_name, proxy_name) = match rest.split_once('_') {
                    Some((g, p)) => (g, p),
                    None => return,
                };
                if let Err(err) = feat::switch_proxy_node(group_name, proxy_name, false).await {
                    logging!(error, Type::Tray, "Failed to switch proxy: {err:#}");
                }
            }
            _ => {
                logging!(debug, Type::Tray, "Unhandled tray menu event: {:?}", event.id);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    #[tokio::test]
    async fn tray_member_delays_follow_dashboard_sources() -> anyhow::Result<()> {
        let proxies = serde_json::from_value(serde_json::json!({
            "proxies": {
                "Local": {"history": [{"delay": 23}]},
                "Group A": {"all": ["Local", "Shared", "Missing"]},
                "Group B": {"all": ["Shared"], "now": "Shared"},
                "Tested": {"all": ["Local"], "now": "Local", "history": [{"delay": 5}]},
                "Outer": {"all": ["Group B", "Tested"], "now": "Group B"},
                "Nested": {"all": ["Outer"], "now": "Outer"}
            }
        }))?;
        let providers = serde_json::from_value(serde_json::json!({
            "providers": {
                "A": {"vehicleType": "HTTP", "proxies": [{"name": "Shared", "history": [{"delay": 81}]}]},
                "B": {"vehicleType": "File", "proxies": [{"name": "Shared", "history": [{"delay": 137}]}]}
            }
        }))?;
        let config = serde_yaml_ng::from_str(
            "proxy-groups:\n- {name: Group A, use: [A]}\n- {name: Group B, use: [B]}\n- {name: Tested}\n- {name: Outer}\n- {name: Nested}\n",
        )?;

        let view = feat::proxy_view::load_proxy_view(Some(&config), ready(Ok(proxies)), ready(Ok(providers))).await?;
        let groups = view
            .groups
            .iter()
            .chain(view.global.iter())
            .map(|group| (group.name.as_str(), group))
            .collect::<HashMap<_, _>>();
        let delays: Vec<_> = view
            .groups
            .iter()
            .map(|group| {
                group
                    .members
                    .iter()
                    .map(|member| (member.name(), tray_member_delay(member, &view, &groups)))
                    .collect::<Vec<_>>()
            })
            .collect();

        assert_eq!(
            delays,
            [
                vec![("Local", Some(23)), ("Shared", Some(81)), ("Missing", None)],
                vec![("Shared", Some(137))],
                vec![("Local", Some(23))],
                vec![("Group B", Some(137)), ("Tested", Some(5))],
                vec![("Outer", Some(137))],
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn tray_group_delay_stops_on_cycles_and_preserves_unconfigured_group_order() -> anyhow::Result<()> {
        let proxies = serde_json::from_value(serde_json::json!({
            "proxies": {
                "Loop A": {"all": ["Loop B"], "now": "Loop B"},
                "Loop B": {"all": ["Loop A"], "now": "Loop A"},
                "Self": {"all": ["Self"], "now": "Self"},
                "Entry": {"all": ["Loop A", "Self"], "now": "Loop A"},
                "Extra Z": {"all": ["Self"], "now": "Self"},
                "Extra A": {"all": ["Self"], "now": "Self"}
            }
        }))?;
        let config = serde_yaml_ng::from_str(
            "proxy-groups:\n- {name: Entry}\n- {name: Loop A}\n- {name: Loop B}\n- {name: Self}\n",
        )?;

        let view = feat::proxy_view::load_proxy_view(
            Some(&config),
            ready(Ok(proxies)),
            ready(Err(tauri_plugin_mihomo::Error::FailedResponse("none".into()))),
        )
        .await?;
        let names: Vec<_> = view.groups.iter().map(|group| group.name.as_str()).collect();
        assert_eq!(names, ["Entry", "Loop A", "Loop B", "Self", "Extra A", "Extra Z"]);

        let groups = view
            .groups
            .iter()
            .map(|group| (group.name.as_str(), group))
            .collect::<HashMap<_, _>>();
        let entry_delays: Vec<_> = view.groups[0]
            .members
            .iter()
            .map(|member| (member.name(), tray_member_delay(member, &view, &groups)))
            .collect();
        assert_eq!(entry_delays, vec![("Loop A", None), ("Self", None)]);
        Ok(())
    }
}
