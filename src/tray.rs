//! Cross-platform system tray & session manager for `wlcast`.
//!
//! - **Windows & macOS**: native system tray / menu bar via `tray-icon` (Win32 / Cocoa `NSStatusBar`).
//! - **Linux**: pure-Rust D-Bus StatusNotifierItem via `ksni` (zero GTK/libappindicator C dependencies).

use wlcast_proto::AppEntry;

/// Running remote windows grouped by `app_id` (or fallback window title) for the tray menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningAppGroup {
    pub label: String,
    pub win_ids: Vec<u32>,
    pub any_visible: bool,
}

/// Snapshot of client session state used to build/update the manager tray menu.
#[derive(Debug, Clone)]
pub struct ManagerMenuState {
    pub target: String,
    pub disconnected: bool,
    pub running_apps: Vec<RunningAppGroup>,
    pub remote_apps: Vec<AppEntry>,
    pub local_url_open: bool,
    pub swap_super_ctrl: bool,
    pub show_cmd_ctrl_toggle: bool,
}

/// Action triggered by clicking an item in the wlcast Session Manager tray menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagerMenuAction {
    ToggleAppVisible(Vec<u32>),
    BringAppFront(Vec<u32>),
    CloseApp(Vec<u32>),
    ForceQuitApp(Vec<u32>),
    LaunchApp(String),
    RefreshApps,
    ToggleLocalUrlOpen,
    ToggleSwapSuperCtrl,
    ShowAll,
    HideAll,
    Reconnect,
    QuitClient,
}

/// Unified tray event drained by the `winit` main loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayCommand {
    ActivateRemoteTray(String),
    RemoteTrayMenuClick { id: String, item_id: i32 },
    ManagerAction(ManagerMenuAction),
}

/// Programmatic 32×32 wlcast badge icon (RGBA8, teal-to-indigo rounded square with crisp white 'W').
pub fn build_wlcast_manager_icon_rgba() -> (Vec<u8>, u32, u32) {
    const W: usize = 32;
    const H: usize = 32;
    let mut rgba = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            let idx = (y * W + x) * 4;
            // Rounded square mask (radius 6px).
            let dx = if x < 6 {
                6 - x
            } else if x >= W - 6 {
                x - (W - 7)
            } else {
                0
            };
            let dy = if y < 6 {
                6 - y
            } else if y >= H - 6 {
                y - (H - 7)
            } else {
                0
            };
            if dx * dx + dy * dy > 36 {
                continue;
            }
            // Subtle teal-to-indigo gradient background.
            let t = (x + y) as f32 / (W + H - 2) as f32;
            let mut r = (24.0 + 36.0 * t) as u8;
            let mut g = (148.0 - 38.0 * t) as u8;
            let mut b = (196.0 + 32.0 * t) as u8;

            // Crisp white 'W' glyph.
            let in_w = ((8..=23).contains(&y) && (7..=9).contains(&x))
                || ((8..=23).contains(&y) && (22..=24).contains(&x))
                || ((14..=23).contains(&y) && (15..=16).contains(&x))
                || ((21..=23).contains(&y) && (7..=24).contains(&x));
            if in_w {
                r = 255;
                g = 255;
                b = 255;
            }
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }
    (rgba, W as u32, H as u32)
}

/// Convert RGBA8 pixel bytes into ARGB32 network byte order (used by Freedesktop/KDE SNI).
pub fn rgba_to_argb32(rgba: &[u8]) -> Option<Vec<u8>> {
    if rgba.is_empty() || rgba.len() % 4 != 0 {
        return None;
    }
    let mut argb = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        argb.push(px[3]);
        argb.push(px[0]);
        argb.push(px[1]);
        argb.push(px[2]);
    }
    Some(argb)
}

fn format_running_group_label(group: &RunningAppGroup) -> String {
    if group.win_ids.len() > 1 {
        format!(
            "{} ({}){}",
            group.label,
            group.win_ids.len(),
            if group.any_visible { "" } else { " [Hidden]" }
        )
    } else if group.any_visible {
        group.label.clone()
    } else {
        format!("{} [Hidden]", group.label)
    }
}

fn format_status_label(state: &ManagerMenuState) -> String {
    if state.disconnected {
        format!("wlcast · Reconnecting ({})...", state.target)
    } else {
        format!("wlcast · Connected ({})", state.target)
    }
}

// ============================================================================
// Windows & macOS implementation (`tray-icon`)
// ============================================================================

#[cfg(any(windows, target_os = "macos"))]
mod imp {
    use super::*;
    use std::collections::HashMap;

    pub struct PlatformTray {
        remote_icons: HashMap<String, tray_icon::TrayIcon>,
        remote_id_by_icon_id: HashMap<tray_icon::TrayIconId, String>,
        remote_menus: HashMap<String, Vec<wlcast_proto::TrayMenuItem>>,
        remote_menu_actions: HashMap<tray_icon::menu::MenuId, (String, i32)>,
        remote_menu_ids: HashMap<String, Vec<tray_icon::menu::MenuId>>,
        manager_tray: Option<tray_icon::TrayIcon>,
        manager_attempted: bool,
        manager_menu_actions: HashMap<tray_icon::menu::MenuId, ManagerMenuAction>,
    }

    impl PlatformTray {
        pub fn new() -> Self {
            Self {
                remote_icons: HashMap::new(),
                remote_id_by_icon_id: HashMap::new(),
                remote_menus: HashMap::new(),
                remote_menu_actions: HashMap::new(),
                remote_menu_ids: HashMap::new(),
                manager_tray: None,
                manager_attempted: false,
                manager_menu_actions: HashMap::new(),
            }
        }

        pub fn has_manager(&self) -> bool {
            self.manager_tray.is_some()
        }

        pub fn manager_attempted(&self) -> bool {
            self.manager_attempted
        }

        pub fn has_remote_icons(&self) -> bool {
            !self.remote_icons.is_empty()
        }

        pub fn ensure_manager(&mut self, build_state: impl FnOnce() -> ManagerMenuState) {
            if self.manager_attempted || self.manager_tray.is_some() {
                return;
            }
            self.manager_attempted = true;
            let state = build_state();
            let (rgba, w, h) = build_wlcast_manager_icon_rgba();
            let icon = match tray_icon::Icon::from_rgba(rgba, w, h) {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!("failed building wlcast manager tray icon: {e}");
                    return;
                }
            };
            let (menu, actions) = build_tray_icon_menu(&state);
            let tooltip = format!("wlcast — {}", state.target);
            match tray_icon::TrayIconBuilder::new()
                .with_icon(icon)
                .with_tooltip(tooltip)
                .with_menu(Box::new(menu))
                .build()
            {
                Ok(tray) => {
                    self.manager_tray = Some(tray);
                    self.manager_menu_actions = actions;
                    tracing::info!("initialized wlcast Session Manager tray icon");
                }
                Err(e) => {
                    tracing::warn!("failed creating wlcast manager tray icon: {e}");
                }
            }
        }

        pub fn update_manager_menu(&mut self, state: &ManagerMenuState) {
            let Some(tray) = self.manager_tray.as_ref() else {
                return;
            };
            let (menu, actions) = build_tray_icon_menu(state);
            tray.set_menu(Some(Box::new(menu)));
            let _ = tray.set_tooltip(Some(format!("wlcast — {}", state.target)));
            self.manager_menu_actions = actions;
        }

        pub fn upsert_remote_icon(
            &mut self,
            id: String,
            title: String,
            tooltip: String,
            icon_w: u16,
            icon_h: u16,
            icon_rgba: Vec<u8>,
        ) {
            let tip = if !tooltip.is_empty() { tooltip } else { title };
            let Ok(icon) = tray_icon::Icon::from_rgba(icon_rgba, icon_w as u32, icon_h as u32)
            else {
                return;
            };
            if let Some(existing) = self.remote_icons.get(&id) {
                let _ = existing.set_icon(Some(icon));
                let _ = existing.set_tooltip(Some(tip));
                return;
            }
            let mut builder = tray_icon::TrayIconBuilder::new()
                .with_icon(icon)
                .with_tooltip(tip)
                .with_menu_on_left_click(false);
            let mut pending_actions: Vec<(tray_icon::menu::MenuId, (String, i32))> = Vec::new();
            if let Some(items) = self.remote_menus.get(&id) {
                if !items.is_empty() {
                    let (menu, actions) = build_native_remote_menu(&id, items);
                    builder = builder.with_menu(Box::new(menu));
                    pending_actions = actions;
                }
            }
            match builder.build() {
                Ok(tray) => {
                    tracing::info!("system tray icon created for remote SNI '{id}'");
                    self.clear_remote_menu_bindings(&id);
                    if !pending_actions.is_empty() {
                        let mut ids = Vec::with_capacity(pending_actions.len());
                        for (mid, target) in pending_actions {
                            ids.push(mid.clone());
                            self.remote_menu_actions.insert(mid, target);
                        }
                        self.remote_menu_ids.insert(id.clone(), ids);
                    }
                    self.remote_id_by_icon_id
                        .insert(tray.id().clone(), id.clone());
                    self.remote_icons.insert(id, tray);
                }
                Err(e) => tracing::warn!("create system tray icon failed: {e}"),
            }
        }

        pub fn update_remote_menu(&mut self, id: &str, items: Vec<wlcast_proto::TrayMenuItem>) {
            self.clear_remote_menu_bindings(id);
            if items.is_empty() {
                self.remote_menus.remove(id);
                if let Some(tray) = self.remote_icons.get(id) {
                    tray.set_menu(None);
                }
                return;
            }
            if let Some(tray) = self.remote_icons.get(id) {
                let (menu, actions) = build_native_remote_menu(id, &items);
                let mut ids = Vec::with_capacity(actions.len());
                for (mid, target) in actions {
                    ids.push(mid.clone());
                    self.remote_menu_actions.insert(mid, target);
                }
                self.remote_menu_ids.insert(id.to_string(), ids);
                tray.set_menu(Some(Box::new(menu)));
            }
            self.remote_menus.insert(id.to_string(), items);
        }

        fn clear_remote_menu_bindings(&mut self, id: &str) {
            if let Some(mids) = self.remote_menu_ids.remove(id) {
                for mid in mids {
                    self.remote_menu_actions.remove(&mid);
                }
            }
        }

        pub fn remove_remote_icon(&mut self, id: &str) {
            if let Some(tray) = self.remote_icons.remove(id) {
                self.remote_id_by_icon_id.remove(tray.id());
            }
            self.remote_menus.remove(id);
            self.clear_remote_menu_bindings(id);
        }

        pub fn clear_remote_icons(&mut self) {
            self.remote_icons.clear();
            self.remote_id_by_icon_id.clear();
            self.remote_menus.clear();
            self.remote_menu_actions.clear();
            self.remote_menu_ids.clear();
        }

        pub fn poll_commands(&mut self) -> Vec<TrayCommand> {
            let mut out = Vec::new();
            while let Ok(ev) = tray_icon::TrayIconEvent::receiver().try_recv() {
                if let tray_icon::TrayIconEvent::Click {
                    id,
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                } = ev
                {
                    if let Some(remote_id) = self.remote_id_by_icon_id.get(&id).cloned() {
                        out.push(TrayCommand::ActivateRemoteTray(remote_id));
                    }
                }
            }
            while let Ok(ev) = tray_icon::menu::MenuEvent::receiver().try_recv() {
                if let Some(action) = self.manager_menu_actions.get(&ev.id).cloned() {
                    out.push(TrayCommand::ManagerAction(action));
                } else if let Some((remote_id, item_id)) = self.remote_menu_actions.get(&ev.id).cloned() {
                    out.push(TrayCommand::RemoteTrayMenuClick {
                        id: remote_id,
                        item_id,
                    });
                }
            }
            out
        }
    }

    fn append_native_menu_items(
        remote_id: &str,
        items: &[wlcast_proto::TrayMenuItem],
        actions: &mut Vec<(tray_icon::menu::MenuId, (String, i32))>,
        append: &mut dyn FnMut(&dyn tray_icon::menu::IsMenuItem),
    ) {
        use tray_icon::menu::{CheckMenuItem, MenuItem, PredefinedMenuItem, Submenu};

        for item in items {
            if item.is_separator {
                let sep = PredefinedMenuItem::separator();
                append(&sep);
            } else if !item.children.is_empty() {
                let sub = Submenu::new(&item.label, item.enabled);
                append_native_menu_items(remote_id, &item.children, actions, &mut |child| {
                    let _ = sub.append(child);
                });
                append(&sub);
            } else if let Some(checked) = item.checked {
                let ci = CheckMenuItem::new(&item.label, item.enabled, checked, None);
                actions.push((ci.id().clone(), (remote_id.to_string(), item.id)));
                append(&ci);
            } else {
                let mi = MenuItem::new(&item.label, item.enabled, None);
                actions.push((mi.id().clone(), (remote_id.to_string(), item.id)));
                append(&mi);
            }
        }
    }

    fn build_native_remote_menu(
        remote_id: &str,
        items: &[wlcast_proto::TrayMenuItem],
    ) -> (
        tray_icon::menu::Menu,
        Vec<(tray_icon::menu::MenuId, (String, i32))>,
    ) {
        let menu = tray_icon::menu::Menu::new();
        let mut actions = Vec::new();
        append_native_menu_items(remote_id, items, &mut actions, &mut |child| {
            let _ = menu.append(child);
        });
        (menu, actions)
    }

    fn build_tray_icon_menu(
        state: &ManagerMenuState,
    ) -> (
        tray_icon::menu::Menu,
        HashMap<tray_icon::menu::MenuId, ManagerMenuAction>,
    ) {
        use tray_icon::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};

        let menu = Menu::new();
        let mut actions = HashMap::new();

        let status_item = MenuItem::new(format_status_label(state), false, None);
        let _ = menu.append(&status_item);
        let _ = menu.append(&PredefinedMenuItem::separator());

        if state.running_apps.is_empty() {
            let empty_item = MenuItem::new("No running remote apps", false, None);
            let _ = menu.append(&empty_item);
        } else {
            for group in &state.running_apps {
                let sub = Submenu::new(format_running_group_label(group), true);

                let vis_item = CheckMenuItem::new("Show Window", true, group.any_visible, None);
                actions.insert(
                    vis_item.id().clone(),
                    ManagerMenuAction::ToggleAppVisible(group.win_ids.clone()),
                );
                let _ = sub.append(&vis_item);

                let front_item = MenuItem::new("Bring to Front", true, None);
                actions.insert(
                    front_item.id().clone(),
                    ManagerMenuAction::BringAppFront(group.win_ids.clone()),
                );
                let _ = sub.append(&front_item);

                let _ = sub.append(&PredefinedMenuItem::separator());

                let close_item = MenuItem::new("Close App", true, None);
                actions.insert(
                    close_item.id().clone(),
                    ManagerMenuAction::CloseApp(group.win_ids.clone()),
                );
                let _ = sub.append(&close_item);

                let force_item = MenuItem::new("Force Quit", true, None);
                actions.insert(
                    force_item.id().clone(),
                    ManagerMenuAction::ForceQuitApp(group.win_ids.clone()),
                );
                let _ = sub.append(&force_item);

                let _ = menu.append(&sub);
            }
        }

        let _ = menu.append(&PredefinedMenuItem::separator());

        let launch_sub = Submenu::new("Launch Remote App", !state.disconnected);
        if state.remote_apps.is_empty() {
            let none_item = MenuItem::new("(No .desktop apps discovered)", false, None);
            let _ = launch_sub.append(&none_item);
        } else {
            for app in &state.remote_apps {
                let item = MenuItem::new(&app.name, !state.disconnected, None);
                actions.insert(
                    item.id().clone(),
                    ManagerMenuAction::LaunchApp(app.id.clone()),
                );
                let _ = launch_sub.append(&item);
            }
        }
        let _ = launch_sub.append(&PredefinedMenuItem::separator());
        let refresh_item = MenuItem::new("Refresh App List", !state.disconnected, None);
        actions.insert(refresh_item.id().clone(), ManagerMenuAction::RefreshApps);
        let _ = launch_sub.append(&refresh_item);
        let _ = menu.append(&launch_sub);

        let url_item = CheckMenuItem::new("Open Links Locally", true, state.local_url_open, None);
        actions.insert(url_item.id().clone(), ManagerMenuAction::ToggleLocalUrlOpen);
        let _ = menu.append(&url_item);

        if state.show_cmd_ctrl_toggle {
            let cmd_item =
                CheckMenuItem::new("Swap Cmd ↔ Ctrl", true, state.swap_super_ctrl, None);
            actions.insert(
                cmd_item.id().clone(),
                ManagerMenuAction::ToggleSwapSuperCtrl,
            );
            let _ = menu.append(&cmd_item);
        }

        let _ = menu.append(&PredefinedMenuItem::separator());

        let show_all = MenuItem::new("Show All Windows", !state.disconnected, None);
        actions.insert(show_all.id().clone(), ManagerMenuAction::ShowAll);
        let _ = menu.append(&show_all);

        let hide_all = MenuItem::new("Hide All Windows", !state.disconnected, None);
        actions.insert(hide_all.id().clone(), ManagerMenuAction::HideAll);
        let _ = menu.append(&hide_all);

        let reconnect = MenuItem::new("Reconnect", true, None);
        actions.insert(reconnect.id().clone(), ManagerMenuAction::Reconnect);
        let _ = menu.append(&reconnect);

        let _ = menu.append(&PredefinedMenuItem::separator());

        let quit = MenuItem::new("Quit wlcast", true, None);
        actions.insert(quit.id().clone(), ManagerMenuAction::QuitClient);
        let _ = menu.append(&quit);

        (menu, actions)
    }
}

// ============================================================================
// Linux implementation (`ksni` StatusNotifierItem over D-Bus)
// ============================================================================

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use ksni::blocking::{Handle, TrayMethods};
    use ksni::menu::{CheckmarkItem, MenuItem, StandardItem, SubMenu};
    use std::collections::HashMap;
    use std::sync::mpsc;

    struct ManagerSniTray {
        state: ManagerMenuState,
        icon: ksni::Icon,
        tx: mpsc::Sender<TrayCommand>,
    }

    impl ksni::Tray for ManagerSniTray {
        const MENU_ON_ACTIVATE: bool = true;

        fn id(&self) -> String {
            "wlcast-session-manager".to_string()
        }

        fn title(&self) -> String {
            format!("wlcast — {}", self.state.target)
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: "wlcast".to_string(),
                description: format_status_label(&self.state),
                ..Default::default()
            }
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![self.icon.clone()]
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            let mut items: Vec<MenuItem<Self>> = Vec::new();
            items.push(MenuItem::Standard(StandardItem {
                label: format_status_label(&self.state),
                enabled: false,
                ..Default::default()
            }));
            items.push(MenuItem::Separator);

            if self.state.running_apps.is_empty() {
                items.push(MenuItem::Standard(StandardItem {
                    label: "No running remote apps".to_string(),
                    enabled: false,
                    ..Default::default()
                }));
            } else {
                for group in &self.state.running_apps {
                    let ids_vis = group.win_ids.clone();
                    let ids_front = group.win_ids.clone();
                    let ids_close = group.win_ids.clone();
                    let ids_force = group.win_ids.clone();
                    items.push(MenuItem::SubMenu(SubMenu {
                        label: format_running_group_label(group),
                        submenu: vec![
                            MenuItem::Checkmark(CheckmarkItem {
                                label: "Show Window".to_string(),
                                checked: group.any_visible,
                                activate: Box::new(move |this: &mut Self| {
                                    let _ = this.tx.send(TrayCommand::ManagerAction(
                                        ManagerMenuAction::ToggleAppVisible(ids_vis.clone()),
                                    ));
                                }),
                                ..Default::default()
                            }),
                            MenuItem::Standard(StandardItem {
                                label: "Bring to Front".to_string(),
                                activate: Box::new(move |this: &mut Self| {
                                    let _ = this.tx.send(TrayCommand::ManagerAction(
                                        ManagerMenuAction::BringAppFront(ids_front.clone()),
                                    ));
                                }),
                                ..Default::default()
                            }),
                            MenuItem::Separator,
                            MenuItem::Standard(StandardItem {
                                label: "Close App".to_string(),
                                activate: Box::new(move |this: &mut Self| {
                                    let _ = this.tx.send(TrayCommand::ManagerAction(
                                        ManagerMenuAction::CloseApp(ids_close.clone()),
                                    ));
                                }),
                                ..Default::default()
                            }),
                            MenuItem::Standard(StandardItem {
                                label: "Force Quit".to_string(),
                                activate: Box::new(move |this: &mut Self| {
                                    let _ = this.tx.send(TrayCommand::ManagerAction(
                                        ManagerMenuAction::ForceQuitApp(ids_force.clone()),
                                    ));
                                }),
                                ..Default::default()
                            }),
                        ],
                        ..Default::default()
                    }));
                }
            }

            items.push(MenuItem::Separator);

            let connected = !self.state.disconnected;
            let mut launch_items: Vec<MenuItem<Self>> = Vec::new();
            if self.state.remote_apps.is_empty() {
                launch_items.push(MenuItem::Standard(StandardItem {
                    label: "(No .desktop apps discovered)".to_string(),
                    enabled: false,
                    ..Default::default()
                }));
            } else {
                for app in &self.state.remote_apps {
                    let app_id = app.id.clone();
                    launch_items.push(MenuItem::Standard(StandardItem {
                        label: app.name.clone(),
                        enabled: connected,
                        activate: Box::new(move |this: &mut Self| {
                            let _ = this.tx.send(TrayCommand::ManagerAction(
                                ManagerMenuAction::LaunchApp(app_id.clone()),
                            ));
                        }),
                        ..Default::default()
                    }));
                }
            }
            launch_items.push(MenuItem::Separator);
            launch_items.push(MenuItem::Standard(StandardItem {
                label: "Refresh App List".to_string(),
                enabled: connected,
                activate: Box::new(|this: &mut Self| {
                    let _ = this
                        .tx
                        .send(TrayCommand::ManagerAction(ManagerMenuAction::RefreshApps));
                }),
                ..Default::default()
            }));
            items.push(MenuItem::SubMenu(SubMenu {
                label: "Launch Remote App".to_string(),
                enabled: connected,
                submenu: launch_items,
                ..Default::default()
            }));

            items.push(MenuItem::Checkmark(CheckmarkItem {
                label: "Open Links Locally".to_string(),
                checked: self.state.local_url_open,
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::ManagerAction(
                        ManagerMenuAction::ToggleLocalUrlOpen,
                    ));
                }),
                ..Default::default()
            }));

            items.push(MenuItem::Separator);

            items.push(MenuItem::Standard(StandardItem {
                label: "Show All Windows".to_string(),
                enabled: connected,
                activate: Box::new(|this: &mut Self| {
                    let _ = this
                        .tx
                        .send(TrayCommand::ManagerAction(ManagerMenuAction::ShowAll));
                }),
                ..Default::default()
            }));
            items.push(MenuItem::Standard(StandardItem {
                label: "Hide All Windows".to_string(),
                enabled: connected,
                activate: Box::new(|this: &mut Self| {
                    let _ = this
                        .tx
                        .send(TrayCommand::ManagerAction(ManagerMenuAction::HideAll));
                }),
                ..Default::default()
            }));
            items.push(MenuItem::Standard(StandardItem {
                label: "Reconnect".to_string(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this
                        .tx
                        .send(TrayCommand::ManagerAction(ManagerMenuAction::Reconnect));
                }),
                ..Default::default()
            }));

            items.push(MenuItem::Separator);

            items.push(MenuItem::Standard(StandardItem {
                label: "Quit wlcast".to_string(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this
                        .tx
                        .send(TrayCommand::ManagerAction(ManagerMenuAction::QuitClient));
                }),
                ..Default::default()
            }));

            items
        }
    }

    struct RemoteSniTray {
        remote_id: String,
        title: String,
        tooltip: String,
        icon: ksni::Icon,
        menu_items: Vec<wlcast_proto::TrayMenuItem>,
        tx: mpsc::Sender<TrayCommand>,
    }

    fn convert_ksni_menu(items: &[wlcast_proto::TrayMenuItem]) -> Vec<MenuItem<RemoteSniTray>> {
        items
            .iter()
            .map(|item| {
                if item.is_separator {
                    MenuItem::Separator
                } else if !item.children.is_empty() {
                    MenuItem::SubMenu(SubMenu {
                        label: item.label.clone(),
                        enabled: item.enabled,
                        submenu: convert_ksni_menu(&item.children),
                        ..Default::default()
                    })
                } else if let Some(checked) = item.checked {
                    let item_id = item.id;
                    MenuItem::Checkmark(CheckmarkItem {
                        label: item.label.clone(),
                        enabled: item.enabled,
                        checked,
                        activate: Box::new(move |this: &mut RemoteSniTray| {
                            let _ = this.tx.send(TrayCommand::RemoteTrayMenuClick {
                                id: this.remote_id.clone(),
                                item_id,
                            });
                        }),
                        ..Default::default()
                    })
                } else {
                    let item_id = item.id;
                    MenuItem::Standard(StandardItem {
                        label: item.label.clone(),
                        enabled: item.enabled,
                        activate: Box::new(move |this: &mut RemoteSniTray| {
                            let _ = this.tx.send(TrayCommand::RemoteTrayMenuClick {
                                id: this.remote_id.clone(),
                                item_id,
                            });
                        }),
                        ..Default::default()
                    })
                }
            })
            .collect()
    }

    impl ksni::Tray for RemoteSniTray {
        fn id(&self) -> String {
            format!("wlcast-remote-{}", self.remote_id)
        }

        fn title(&self) -> String {
            self.title.clone()
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: self.title.clone(),
                description: self.tooltip.clone(),
                ..Default::default()
            }
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![self.icon.clone()]
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            let _ = self
                .tx
                .send(TrayCommand::ActivateRemoteTray(self.remote_id.clone()));
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            convert_ksni_menu(&self.menu_items)
        }
    }

    pub struct PlatformTray {
        tx: mpsc::Sender<TrayCommand>,
        rx: mpsc::Receiver<TrayCommand>,
        manager: Option<Handle<ManagerSniTray>>,
        manager_attempted: bool,
        remote_icons: HashMap<String, Handle<RemoteSniTray>>,
        remote_menus: HashMap<String, Vec<wlcast_proto::TrayMenuItem>>,
    }

    impl PlatformTray {
        pub fn new() -> Self {
            let (tx, rx) = mpsc::channel();
            Self {
                tx,
                rx,
                manager: None,
                manager_attempted: false,
                remote_icons: HashMap::new(),
                remote_menus: HashMap::new(),
            }
        }

        pub fn has_manager(&self) -> bool {
            self.manager.as_ref().is_some_and(|h| !h.is_closed())
        }

        pub fn manager_attempted(&self) -> bool {
            self.manager_attempted
        }

        pub fn has_remote_icons(&self) -> bool {
            !self.remote_icons.is_empty()
        }

        pub fn ensure_manager(&mut self, build_state: impl FnOnce() -> ManagerMenuState) {
            if self.manager_attempted {
                return;
            }
            self.manager_attempted = true;
            let state = build_state();
            let (rgba, w, h) = build_wlcast_manager_icon_rgba();
            let Some(argb) = rgba_to_argb32(&rgba) else {
                return;
            };
            let tray = ManagerSniTray {
                state,
                icon: ksni::Icon {
                    width: w as i32,
                    height: h as i32,
                    data: argb,
                },
                tx: self.tx.clone(),
            };
            match tray.spawn() {
                Ok(handle) => {
                    self.manager = Some(handle);
                    tracing::info!("initialized Linux StatusNotifierItem Session Manager tray");
                }
                Err(e) => {
                    tracing::warn!(
                        "Linux SNI tray unavailable (no StatusNotifierWatcher on D-Bus): {e}"
                    );
                }
            }
        }

        pub fn update_manager_menu(&mut self, state: &ManagerMenuState) {
            if let Some(handle) = self.manager.as_ref() {
                let next = state.clone();
                handle.update(|tray| {
                    tray.state = next;
                });
            }
        }

        pub fn upsert_remote_icon(
            &mut self,
            id: String,
            title: String,
            tooltip: String,
            icon_w: u16,
            icon_h: u16,
            icon_rgba: Vec<u8>,
        ) {
            if icon_w == 0 || icon_h == 0 {
                return;
            }
            let expected = (icon_w as usize) * (icon_h as usize) * 4;
            if icon_rgba.len() != expected {
                return;
            }
            let Some(argb) = rgba_to_argb32(&icon_rgba) else {
                return;
            };
            let icon = ksni::Icon {
                width: icon_w as i32,
                height: icon_h as i32,
                data: argb,
            };
            let display_title = if !title.is_empty() {
                title
            } else if !tooltip.is_empty() {
                tooltip.clone()
            } else {
                id.clone()
            };
            if let Some(existing) = self.remote_icons.get(&id) {
                existing.update(|tray| {
                    tray.title = display_title;
                    tray.tooltip = tooltip;
                    tray.icon = icon;
                });
                return;
            }
            let tray = RemoteSniTray {
                remote_id: id.clone(),
                title: display_title,
                tooltip,
                icon,
                menu_items: self.remote_menus.get(&id).cloned().unwrap_or_default(),
                tx: self.tx.clone(),
            };
            match tray.spawn() {
                Ok(handle) => {
                    tracing::info!("Linux SNI tray icon created for remote '{id}'");
                    self.remote_icons.insert(id, handle);
                }
                Err(e) => {
                    tracing::warn!("failed creating Linux SNI tray icon for '{id}': {e}");
                }
            }
        }

        pub fn update_remote_menu(&mut self, id: &str, items: Vec<wlcast_proto::TrayMenuItem>) {
            if let Some(handle) = self.remote_icons.get(id) {
                let next = items.clone();
                handle.update(|tray| {
                    tray.menu_items = next;
                });
            }
            if items.is_empty() {
                self.remote_menus.remove(id);
            } else {
                self.remote_menus.insert(id.to_string(), items);
            }
        }

        pub fn remove_remote_icon(&mut self, id: &str) {
            if let Some(handle) = self.remote_icons.remove(id) {
                handle.shutdown();
            }
            self.remote_menus.remove(id);
        }

        pub fn clear_remote_icons(&mut self) {
            for (_, handle) in self.remote_icons.drain() {
                handle.shutdown();
            }
            self.remote_menus.clear();
        }

        pub fn poll_commands(&mut self) -> Vec<TrayCommand> {
            let mut out = Vec::new();
            while let Ok(cmd) = self.rx.try_recv() {
                out.push(cmd);
            }
            out
        }
    }

    impl Drop for PlatformTray {
        fn drop(&mut self) {
            self.clear_remote_icons();
            if let Some(handle) = self.manager.take() {
                handle.shutdown();
            }
        }
    }
}

// ============================================================================
// Fallback no-op implementation (non-Win/macOS/Linux targets)
// ============================================================================

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod imp {
    use super::*;

    pub struct PlatformTray;

    impl PlatformTray {
        pub fn new() -> Self {
            Self
        }
        pub fn has_manager(&self) -> bool {
            false
        }
        pub fn manager_attempted(&self) -> bool {
            true
        }
        pub fn has_remote_icons(&self) -> bool {
            false
        }
        pub fn ensure_manager(&mut self, _build_state: impl FnOnce() -> ManagerMenuState) {}
        pub fn update_manager_menu(&mut self, _state: &ManagerMenuState) {}
        pub fn upsert_remote_icon(
            &mut self,
            _id: String,
            _title: String,
            _tooltip: String,
            _icon_w: u16,
            _icon_h: u16,
            _icon_rgba: Vec<u8>,
        ) {
        }
        pub fn update_remote_menu(&mut self, _id: &str, _items: Vec<wlcast_proto::TrayMenuItem>) {}
        pub fn remove_remote_icon(&mut self, _id: &str) {}
        pub fn clear_remote_icons(&mut self) {}
        pub fn poll_commands(&mut self) -> Vec<TrayCommand> {
            Vec::new()
        }
    }
}

pub use imp::PlatformTray;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_icon_has_expected_dimensions_and_visible_pixels() {
        let (rgba, w, h) = build_wlcast_manager_icon_rgba();
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);
        let opaque_pixels = rgba.chunks_exact(4).filter(|p| p[3] == 255).count();
        assert!(opaque_pixels > 500);
    }

    #[test]
    fn rgba_to_argb32_rotates_channels_and_rejects_invalid_len() {
        assert_eq!(rgba_to_argb32(&[]), None);
        assert_eq!(rgba_to_argb32(&[1, 2, 3]), None);
        assert_eq!(
            rgba_to_argb32(&[10, 20, 30, 255, 1, 2, 3, 128]),
            Some(vec![255, 10, 20, 30, 128, 1, 2, 3])
        );
    }

    #[test]
    fn formats_status_and_running_group_labels() {
        let state = ManagerMenuState {
            target: "10.0.0.2:9000".into(),
            disconnected: false,
            running_apps: vec![],
            remote_apps: vec![],
            local_url_open: true,
            swap_super_ctrl: false,
            show_cmd_ctrl_toggle: false,
        };
        assert_eq!(format_status_label(&state), "wlcast · Connected (10.0.0.2:9000)");

        let hidden_multi = RunningAppGroup {
            label: "Firefox".into(),
            win_ids: vec![1, 2],
            any_visible: false,
        };
        assert_eq!(format_running_group_label(&hidden_multi), "Firefox (2) [Hidden]");
    }
}
