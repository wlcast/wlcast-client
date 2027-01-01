use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wlcast_proto::{
    fnv1a64, split_bulk_c2s, AppEntry, AtlasSlot, BulkAssembler, BulkKind, C2S, CursorShape,
    MAX_BULK_BYTES, Rect, S2C, WindowKind, WindowMeta, WindowStateAction,
};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize, Position, Size};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
#[cfg(target_os = "windows")]
use winit::platform::windows::{WindowAttributesExtWindows, WindowExtWindows};
use winit::window::{
    CursorIcon, Fullscreen, ResizeDirection, UserAttentionType, Window, WindowAttributes, WindowId,
    WindowLevel,
};

use wlcast_core::webrtc::{ClientConnection, ClientEvent, ConnectOptions};
use wlcast_core::IrohRelayConfig;

use crate::keymap::winit_keycode_to_evdev_mapped;
use crate::renderer::{create_renderer, Renderer};
use crate::tray::{
    ManagerMenuAction, ManagerMenuState, PlatformTray, RunningAppGroup, TrayCommand,
};

#[derive(Debug, Clone)]
pub enum ConnectTarget {
    WebRtc {
        server: SocketAddr,
        local_ip: IpAddr,
    },
    Iroh {
        ticket: String,
        relay: IrohRelayConfig,
    },
}

#[derive(Debug, Clone)]
pub struct ConnectConfig {
    pub target: ConnectTarget,
    pub options: ConnectOptions,
}

impl ConnectConfig {
    pub fn connect(&self) -> Result<ClientConnection, String> {
        match &self.target {
            ConnectTarget::WebRtc { server, local_ip } => {
                ClientConnection::connect_with_options(*server, *local_ip, &self.options)
            }
            ConnectTarget::Iroh { ticket, relay } => {
                ClientConnection::connect_iroh(ticket, relay, &self.options)
            }
        }
    }

    pub fn display_target(&self) -> String {
        match &self.target {
            ConnectTarget::WebRtc { server, .. } => server.to_string(),
            ConnectTarget::Iroh { ticket, .. } => {
                let short: String = ticket.chars().take(24).collect();
                if ticket.chars().count() > 24 {
                    format!("{short}…")
                } else {
                    short
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClientUiConfig {
    /// Exit client automatically once all remote windows and remote tray icons close.
    pub exit_when_empty: bool,
    /// Open external `http://`/`https://` links from remote apps in the local OS browser by default.
    pub local_url_open: bool,
    /// Additional host/domain rules (`exact.host`, `*.suffix`, `.suffix`) that stay in the remote browser.
    pub remote_url_domains: Vec<String>,
    /// Swap Super (Cmd) and Control keys when forwarding keyboard input to Linux.
    /// Defaults to `true` on macOS so `Cmd+C/V/A/Z/...` work natively in remote Linux apps.
    pub swap_super_ctrl: bool,
}

impl Default for ClientUiConfig {
    fn default() -> Self {
        Self {
            exit_when_empty: false,
            local_url_open: true,
            remote_url_domains: Vec::new(),
            swap_super_ctrl: cfg!(target_os = "macos"),
        }
    }
}

#[derive(Debug, Clone)]
struct LayoutSnapshot {
    epoch: u32,
    atlas_w: u16,
    atlas_h: u16,
    slots: Vec<AtlasSlot>,
}

struct SeamApp {
    conn: ClientConnection,
    connect_cfg: ConnectConfig,
    ui_cfg: ClientUiConfig,
    disconnected: bool,
    reconnect_at: Option<Instant>,
    reconnect_attempt: u32,
    renderer: Box<dyn Renderer>,
    windows_by_remote: HashMap<u32, Arc<Window>>,
    remote_by_winit: HashMap<WindowId, u32>,
    meta_by_remote: HashMap<u32, WindowMeta>,
    window_icons: HashMap<u32, (u16, u16, Vec<u8>)>,
    /// Remote windows currently hidden via the Seam tray Session Manager.
    hidden_windows: HashSet<u32>,
    /// True while "Hide All" mode is active (suppresses automatic pop-up of hidden windows).
    hide_all_active: bool,
    /// Remote `.desktop` GUI applications advertised by the server for `Launch App >`.
    remote_apps: Vec<AppEntry>,
    /// Runtime toggle for opening external `http://`/`https://` links in the local OS browser.
    local_url_open: bool,
    layouts: VecDeque<LayoutSnapshot>,
    active_layout: Option<LayoutSnapshot>,
    clipboard: Option<arboard::Clipboard>,
    last_clipboard: String,
    last_clipboard_img_hash: u64,
    last_clipboard_poll: Instant,
    bulk_rx: BulkAssembler,
    next_transfer_id: u32,
    /// Per-window deadline until which local `WindowEvent::Resized` is NOT
    /// forwarded as `C2S::WindowResize` (suppresses Windows transient WM_CREATE
    /// size spikes and server-initiated `WindowUpdate` echo loops).
    suppress_resize_until: HashMap<u32, Instant>,
    /// Timestamp of the last user-initiated local resize per window, used to
    /// prevent server `WindowUpdate` echoes from fighting active drags.
    last_local_resize: HashMap<u32, Instant>,
    /// Coalesced outbound resize requests flushed at most once every 50ms.
    pending_resize: HashMap<u32, (u16, u16, f32)>,
    /// Server-authoritative target sizes deferred while a window is minimized or mid-drag.
    /// `(target_size, from_minimized)`: `from_minimized == true` takes precedence on restore.
    pending_server_resize: HashMap<u32, (Size, bool)>,
    /// Last synced `(maximized, fullscreen)` state per remote window, for bidirectional OS sync.
    last_window_state: HashMap<u32, (bool, bool)>,
    last_resize_flush: Instant,
    /// Latest local logical cursor position per window, re-sent reliably before clicks/scrolls.
    last_cursor: HashMap<u32, (f32, f32)>,
    /// Last left-click logical position per window so the OS IME candidate box stays anchored.
    last_click_pos: HashMap<u32, (f32, f32)>,
    /// Remote windows where the primary (left) mouse button is currently held down.
    /// Guards OS `drag_window` / `drag_resize_window` so late async `WindowStartMove`
    /// messages after a quick click release never trap Windows in a modal move loop.
    left_button_down: HashSet<u32>,
    /// Tracks deferred parent blur and popup-held focus across event turns on platforms without `WS_EX_NOACTIVATE`.
    focus_tracker: PopupFocusTracker,
    /// Server-reported IME caret rectangle per window (takes precedence over `last_click_pos`).
    ime_cursor_rect: HashMap<u32, Rect>,
    /// True while the OS IME has an active preedit composition string (suppresses raw pinyin KeyEvents).
    ime_composing: bool,
    /// Physical keys suppressed on press by the OS IME so their matching release is also suppressed.
    suppressed_keys: HashSet<KeyCode>,
    /// Current OS modifier state (so Ctrl/Alt/Super shortcuts are never suppressed as IME keys).
    modifiers: ModifiersState,
    /// True once this connection has observed at least one local window or tray icon.
    had_remote_surface: bool,
    /// Debounced auto-exit deadline when both local windows and local tray icons reach zero.
    empty_exit_at: Option<Instant>,
    tray: PlatformTray,
    /// Lightweight `(title, tooltip)` index of remote tray icons so clicking a desktop
    /// notification can wake an app even when it is minimized to the system tray.
    remote_tray_labels: HashMap<String, (String, String)>,
    notif_click_tx: std::sync::mpsc::Sender<String>,
    notif_click_rx: std::sync::mpsc::Receiver<String>,
    manager_menu_dirty: bool,
}

const EMPTY_EXIT_DEBOUNCE: Duration = Duration::from_millis(1500);

fn next_empty_exit_deadline(
    current: Option<Instant>,
    now: Instant,
    disconnected: bool,
    had_remote_surface: bool,
    has_windows: bool,
    has_tray_icons: bool,
) -> Option<Instant> {
    if disconnected || !had_remote_surface || has_windows || has_tray_icons {
        None
    } else {
        Some(current.unwrap_or(now + EMPTY_EXIT_DEBOUNCE))
    }
}

impl SeamApp {
    fn new(
        conn: ClientConnection,
        connect_cfg: ConnectConfig,
        ui_cfg: ClientUiConfig,
        force_software: bool,
    ) -> Self {
        let clipboard = match arboard::Clipboard::new() {
            Ok(cb) => Some(cb),
            Err(e) => {
                tracing::warn!("local clipboard unavailable: {e}");
                None
            }
        };
        let local_url_open = ui_cfg.local_url_open;
        let (notif_click_tx, notif_click_rx) = std::sync::mpsc::channel();
        Self {
            conn,
            connect_cfg,
            ui_cfg,
            disconnected: false,
            reconnect_at: None,
            reconnect_attempt: 0,
            renderer: create_renderer(force_software),
            windows_by_remote: HashMap::new(),
            remote_by_winit: HashMap::new(),
            meta_by_remote: HashMap::new(),
            window_icons: HashMap::new(),
            hidden_windows: HashSet::new(),
            hide_all_active: false,
            remote_apps: Vec::new(),
            local_url_open,
            layouts: VecDeque::with_capacity(64),
            active_layout: None,
            clipboard,
            last_clipboard: String::new(),
            last_clipboard_img_hash: 0,
            last_clipboard_poll: Instant::now() - Duration::from_secs(1),
            bulk_rx: BulkAssembler::default(),
            next_transfer_id: 1,
            suppress_resize_until: HashMap::new(),
            last_local_resize: HashMap::new(),
            pending_resize: HashMap::new(),
            pending_server_resize: HashMap::new(),
            last_window_state: HashMap::new(),
            last_resize_flush: Instant::now() - Duration::from_secs(1),
            last_cursor: HashMap::new(),
            last_click_pos: HashMap::new(),
            left_button_down: HashSet::new(),
            focus_tracker: PopupFocusTracker::default(),
            ime_cursor_rect: HashMap::new(),
            ime_composing: false,
            suppressed_keys: HashSet::new(),
            modifiers: ModifiersState::empty(),
            had_remote_surface: false,
            empty_exit_at: None,
            tray: PlatformTray::new(),
            remote_tray_labels: HashMap::new(),
            notif_click_tx,
            notif_click_rx,
            manager_menu_dirty: true,
        }
    }

    fn mark_manager_menu_dirty(&mut self) {
        self.manager_menu_dirty = true;
    }

    fn has_manager_tray(&self) -> bool {
        self.tray.has_manager()
    }

    fn should_auto_exit_when_empty(&self) -> bool {
        self.ui_cfg.exit_when_empty || !self.has_manager_tray()
    }

    fn set_window_hidden(&mut self, win_id: u32, hidden: bool) {
        let changed = if hidden {
            self.hidden_windows.insert(win_id)
        } else {
            self.hidden_windows.remove(&win_id)
        };
        if !hidden {
            self.hide_all_active = false;
        }
        if let Some(win) = self.windows_by_remote.get(&win_id) {
            win.set_visible(!hidden);
            if !hidden {
                if win.is_minimized() == Some(true) {
                    win.set_minimized(false);
                }
                win.focus_window();
            }
        }
        // Keep transient popups/menus synchronized with their parent's visibility.
        let child_ids: Vec<u32> = self
            .meta_by_remote
            .values()
            .filter(|m| is_transient_kind(m.kind) && m.parent_id == Some(win_id))
            .map(|m| m.win_id)
            .collect();
        for cid in child_ids {
            if let Some(cwin) = self.windows_by_remote.get(&cid) {
                cwin.set_visible(!hidden);
            }
        }
        if changed {
            self.conn.send_reliable(C2S::WindowSetVisible {
                win_id,
                visible: !hidden,
            });
            self.mark_manager_menu_dirty();
        }
    }

    fn bring_window_to_front(&mut self, win_id: u32) {
        if self.hidden_windows.contains(&win_id) {
            self.set_window_hidden(win_id, false);
        } else if let Some(win) = self.windows_by_remote.get(&win_id) {
            if win.is_minimized() == Some(true) {
                win.set_minimized(false);
            }
            win.focus_window();
        }
        self.conn.send_reliable(C2S::WindowFocus {
            win_id,
            focused: true,
        });
    }

    fn hide_all_windows(&mut self) {
        self.hide_all_active = true;
        let toplevels: Vec<u32> = self
            .meta_by_remote
            .values()
            .filter(|m| !is_transient_kind(m.kind))
            .map(|m| m.win_id)
            .collect();
        for wid in toplevels {
            self.set_window_hidden(wid, true);
        }
        self.mark_manager_menu_dirty();
    }

    fn show_all_windows(&mut self) {
        self.hide_all_active = false;
        let hidden: Vec<u32> = self.hidden_windows.iter().copied().collect();
        for wid in hidden {
            self.set_window_hidden(wid, false);
        }
        self.mark_manager_menu_dirty();
    }

    fn force_reconnect_now(&mut self) {
        tracing::info!("user requested immediate reconnect from Seam tray");
        self.handle_disconnect();
        self.reconnect_attempt = 0;
        self.reconnect_at = Some(Instant::now());
        self.mark_manager_menu_dirty();
    }

    fn next_tid(&mut self) -> u32 {
        let id = self.next_transfer_id;
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
        id
    }

    fn poll_local_clipboard(&mut self) {
        if self.last_clipboard_poll.elapsed() < Duration::from_millis(450) {
            return;
        }
        self.last_clipboard_poll = Instant::now();
        let mut pending_png: Option<Vec<u8>> = None;
        if let Some(cb) = self.clipboard.as_mut() {
            // Check image before text: browsers/apps on Windows often populate both CF_DIB and
            // a text/URL fallback simultaneously when copying an image.
            if let Ok(img) = cb.get_image() {
                if img.width > 0 && img.height > 0 {
                    let h = fnv1a64(&img.bytes) ^ ((img.width as u64) << 32) ^ (img.height as u64);
                    if h != self.last_clipboard_img_hash {
                        self.last_clipboard_img_hash = h;
                        self.last_clipboard.clear();
                        if let Some(png_bytes) =
                            encode_rgba_to_png(img.width as u32, img.height as u32, &img.bytes)
                        {
                            if png_bytes.len() <= MAX_BULK_BYTES {
                                pending_png = Some(png_bytes);
                            } else {
                                tracing::warn!(
                                    "clipboard image too large to sync ({} > {} bytes)",
                                    png_bytes.len(),
                                    MAX_BULK_BYTES
                                );
                            }
                        }
                    }
                }
            } else if let Ok(text) = cb.get_text() {
                if !text.is_empty() && text != self.last_clipboard {
                    self.last_clipboard = text.clone();
                    self.last_clipboard_img_hash = 0;
                    tracing::debug!("clipboard sync client->server ({} bytes)", text.len());
                    self.conn.send(C2S::ClipboardUpdate { text });
                }
            }
        }
        if let Some(png_bytes) = pending_png {
            let tid = self.next_tid();
            let chunks = split_bulk_c2s(
                tid,
                BulkKind::ClipboardImagePng,
                0,
                "clipboard.png",
                &png_bytes,
            );
            tracing::info!(
                "image clipboard sync client->server: {} bytes ({} chunks)",
                png_bytes.len(),
                chunks.len()
            );
            for c in chunks {
                self.conn.send(c);
            }
        }
    }

    fn compute_popup_position(&self, parent_id: u32, rel_x: i32, rel_y: i32) -> Position {
        let parent_native = self
            .meta_by_remote
            .get(&parent_id)
            .map(|m| is_native_pixel_mode(m.scale))
            .unwrap_or(true);
        if parent_native {
            if let Some(parent_win) = self.windows_by_remote.get(&parent_id) {
                if let Ok(pos) = parent_win.inner_position() {
                    return Position::Physical(PhysicalPosition::new(pos.x + rel_x, pos.y + rel_y));
                }
            }
            if let Some(parent_meta) = self.meta_by_remote.get(&parent_id) {
                return Position::Physical(PhysicalPosition::new(
                    parent_meta.rel_x + rel_x,
                    parent_meta.rel_y + rel_y,
                ));
            }
            return Position::Physical(PhysicalPosition::new(rel_x.max(40), rel_y.max(40)));
        }
        if let Some(parent_win) = self.windows_by_remote.get(&parent_id) {
            let scale = parent_win.scale_factor();
            if let Ok(pos) = parent_win.inner_position() {
                let logical = pos.to_logical::<f64>(scale);
                return Position::Logical(LogicalPosition::new(
                    logical.x + rel_x as f64,
                    logical.y + rel_y as f64,
                ));
            }
        }
        if let Some(parent_meta) = self.meta_by_remote.get(&parent_id) {
            return Position::Logical(LogicalPosition::new(
                (parent_meta.rel_x + rel_x) as f64,
                (parent_meta.rel_y + rel_y) as f64,
            ));
        }
        Position::Logical(LogicalPosition::new(
            rel_x.max(40) as f64,
            rel_y.max(40) as f64,
        ))
    }

    fn find_layout(&self, epoch: Option<u32>) -> Option<&LayoutSnapshot> {
        if let Some(ep) = epoch {
            if let Some(l) = self.layouts.iter().rev().find(|l| l.epoch == ep) {
                return Some(l);
            }
        }
        self.layouts.back()
    }

    fn has_local_tray_icons(&self) -> bool {
        self.tray.has_remote_icons()
    }

    fn update_empty_exit_deadline(&mut self) {
        if !self.should_auto_exit_when_empty() {
            self.empty_exit_at = None;
            return;
        }
        self.empty_exit_at = next_empty_exit_deadline(
            self.empty_exit_at,
            Instant::now(),
            self.disconnected,
            self.had_remote_surface,
            !self.windows_by_remote.is_empty(),
            self.has_local_tray_icons(),
        );
    }

    fn handle_s2c(&mut self, event_loop: &ActiveEventLoop, msg: S2C) {
        match msg {
            S2C::WindowCreate(meta) => {
                let is_toplevel = !is_transient_kind(meta.kind);
                self.create_local_window(event_loop, meta);
                if !self.windows_by_remote.is_empty() {
                    self.had_remote_surface = true;
                    self.empty_exit_at = None;
                }
                if is_toplevel {
                    self.mark_manager_menu_dirty();
                }
            }
            S2C::WindowUpdate(patch) => {
                let mut moved_overlay: Option<(u32, i32, i32)> = None;
                let mut size_or_scale_changed =
                    patch.w.is_some() || patch.h.is_some() || patch.scale.is_some();
                let mut target_size: Option<Size> = None;
                let mut is_toplevel = false;
                if let Some(meta) = self.meta_by_remote.get_mut(&patch.win_id) {
                    if let Some(x) = patch.rel_x {
                        meta.rel_x = x;
                    }
                    if let Some(y) = patch.rel_y {
                        meta.rel_y = y;
                    }
                    if let Some(w) = patch.w {
                        meta.w = w;
                    }
                    if let Some(h) = patch.h {
                        meta.h = h;
                    }
                    if let Some(s) = patch.scale {
                        meta.scale = remote_scale_of(s);
                    }
                    if let Some(ref t) = patch.title {
                        meta.title = t.clone();
                    }
                    is_toplevel = !is_transient_kind(meta.kind);
                    if size_or_scale_changed {
                        target_size = Some(if is_native_pixel_mode(meta.scale) {
                            Size::Physical(PhysicalSize::new(
                                meta.w.max(1) as u32,
                                meta.h.max(1) as u32,
                            ))
                        } else {
                            let (lw, lh) = meta_logical_size(meta.w, meta.h, meta.scale);
                            Size::Logical(LogicalSize::new(lw as f64, lh as f64))
                        });
                    }
                    if !is_toplevel && (patch.rel_x.is_some() || patch.rel_y.is_some()) {
                        if let Some(pid) = meta.parent_id {
                            moved_overlay = Some((pid, meta.rel_x, meta.rel_y));
                        }
                    }
                } else {
                    size_or_scale_changed = false;
                }
                if let Some((pid, rx, ry)) = moved_overlay {
                    let pos = self.compute_popup_position(pid, rx, ry);
                    if let Some(win) = self.windows_by_remote.get(&patch.win_id) {
                        win.set_outer_position(pos);
                    }
                }
                if is_toplevel && patch.scale.is_some() {
                    self.update_toplevel_max_size(patch.win_id);
                }
                if let Some(win) = self.windows_by_remote.get(&patch.win_id) {
                    if size_or_scale_changed {
                        if let Some(target) = target_size {
                            if win.is_minimized() == Some(true) {
                                // Defer server resize until the window is unminimized so restore
                                // does not overwrite the remote size with stale pre-minimize dims.
                                self.pending_server_resize
                                    .insert(patch.win_id, (target, true));
                            } else {
                                let recently_dragged = self
                                    .last_local_resize
                                    .get(&patch.win_id)
                                    .is_some_and(|t| t.elapsed() < Duration::from_millis(800));
                                if recently_dragged {
                                    // Defer clamped/authoritative server size until drag settles.
                                    self.pending_server_resize
                                        .insert(patch.win_id, (target, false));
                                } else {
                                    self.pending_server_resize.remove(&patch.win_id);
                                    if Self::window_needs_resize(win, target) {
                                        self.suppress_resize_until.insert(
                                            patch.win_id,
                                            Instant::now() + Duration::from_millis(200),
                                        );
                                        let _ = win.request_inner_size(target);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(title) = patch.title {
                        win.set_title(&title);
                        if is_toplevel {
                            self.mark_manager_menu_dirty();
                        }
                    }
                }
            }
            S2C::WindowDestroy { win_id } => {
                let was_toplevel = self
                    .meta_by_remote
                    .remove(&win_id)
                    .is_some_and(|m| !is_transient_kind(m.kind));
                self.window_icons.remove(&win_id);
                self.hidden_windows.remove(&win_id);
                self.suppress_resize_until.remove(&win_id);
                self.last_local_resize.remove(&win_id);
                self.pending_resize.remove(&win_id);
                self.pending_server_resize.remove(&win_id);
                self.last_window_state.remove(&win_id);
                self.last_cursor.remove(&win_id);
                self.focus_tracker.on_window_destroyed(win_id);
                self.last_click_pos.remove(&win_id);
                self.left_button_down.remove(&win_id);
                self.ime_cursor_rect.remove(&win_id);
                if let Some(win) = self.windows_by_remote.remove(&win_id) {
                    self.remote_by_winit.remove(&win.id());
                    self.renderer.remove_window(win_id);
                }
                if was_toplevel {
                    self.mark_manager_menu_dirty();
                }
                self.update_empty_exit_deadline();
            }
            S2C::AtlasLayout {
                epoch,
                atlas_w,
                atlas_h,
                slots,
            } => {
                if self.layouts.len() >= 64 {
                    self.layouts.pop_front();
                }
                self.layouts.push_back(LayoutSnapshot {
                    epoch,
                    atlas_w,
                    atlas_h,
                    slots,
                });
                let win_ids: Vec<u32> = self.windows_by_remote.keys().copied().collect();
                for wid in win_ids {
                    self.update_toplevel_max_size(wid);
                }
            }
            S2C::ClipboardUpdate { text } => {
                if !text.is_empty() && text != self.last_clipboard {
                    self.last_clipboard = text.clone();
                    self.last_clipboard_img_hash = 0;
                    if let Some(cb) = self.clipboard.as_mut() {
                        if let Err(e) = cb.set_text(text) {
                            tracing::warn!("set local clipboard failed: {e}");
                        } else {
                            tracing::debug!("clipboard sync server->client applied");
                        }
                    }
                }
            }
            S2C::BulkChunk {
                transfer_id,
                kind,
                name,
                total_len,
                offset,
                data,
            } => {
                if let Some(done) = self.bulk_rx.push(
                    transfer_id,
                    kind,
                    0,
                    name,
                    total_len,
                    offset,
                    &data,
                ) {
                    if done.kind == BulkKind::ClipboardImagePng {
                        if let Some((w, h, rgba)) = decode_png_to_rgba(&done.bytes) {
                            let h_val = fnv1a64(&rgba) ^ ((w as u64) << 32) ^ (h as u64);
                            self.last_clipboard_img_hash = h_val;
                            self.last_clipboard.clear();
                            if let Some(cb) = self.clipboard.as_mut() {
                                let img = arboard::ImageData {
                                    width: w,
                                    height: h,
                                    bytes: Cow::Owned(rgba),
                                };
                                if let Err(e) = cb.set_image(img) {
                                    tracing::warn!("set local image clipboard failed: {e}");
                                } else {
                                    tracing::info!(
                                        "image clipboard sync server->client applied ({w}x{h})"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            S2C::DesktopNotification {
                app_name,
                summary,
                body,
            } => {
                tracing::info!("desktop notification [{app_name}] {summary}: {body}");
                show_desktop_notification(
                    &app_name,
                    &summary,
                    &body,
                    self.notif_click_tx.clone(),
                );
            }
            S2C::TrayUpdate {
                id,
                title,
                tooltip,
                icon_w,
                icon_h,
                icon_rgba,
            } => {
                self.upsert_tray_icon(id, title, tooltip, icon_w, icon_h, icon_rgba);
                if self.has_local_tray_icons() {
                    self.had_remote_surface = true;
                    self.empty_exit_at = None;
                }
            }
            S2C::WindowIcon {
                win_id,
                width,
                height,
                rgba,
            } => {
                let expected = width as usize * height as usize * 4;
                if width > 0 && height > 0 && rgba.len() == expected {
                    let is_transient = self
                        .meta_by_remote
                        .get(&win_id)
                        .is_some_and(|m| is_transient_kind(m.kind));
                    if !is_transient {
                        if let Some(win) = self.windows_by_remote.get(&win_id) {
                            if let Ok(icon) = winit::window::Icon::from_rgba(
                                rgba.clone(),
                                width as u32,
                                height as u32,
                            ) {
                                win.set_window_icon(Some(icon.clone()));
                                #[cfg(target_os = "windows")]
                                win.set_taskbar_icon(Some(icon));
                            }
                        }
                    }
                    self.window_icons.insert(win_id, (width, height, rgba));
                }
            }
            S2C::TrayRemove { id } => {
                self.remove_tray_icon(&id);
                self.update_empty_exit_deadline();
            }
            S2C::TrayMenuUpdate { id, items } => {
                self.tray.update_remote_menu(&id, items);
            }
            S2C::ImeState {
                win_id,
                enabled,
                cursor_rect,
            } => {
                if !enabled {
                    self.ime_cursor_rect.remove(&win_id);
                } else if cursor_rect.w > 0 || cursor_rect.h > 0 {
                    self.ime_cursor_rect.insert(win_id, cursor_rect);
                }
                if let Some(win) = self.windows_by_remote.get(&win_id) {
                    win.set_ime_allowed(enabled);
                }
                if enabled {
                    self.sync_ime_cursor_area(win_id);
                }
            }
            S2C::WindowStartMove { win_id } => {
                if self.left_button_down.remove(&win_id) {
                    if let Some(win) = self.windows_by_remote.get(&win_id) {
                        if let Err(e) = win.drag_window() {
                            tracing::debug!("drag_window(0x{win_id:x}) failed: {e}");
                        }
                    }
                }
            }
            S2C::WindowStartResize { win_id, direction } => {
                if let Some(dir) = ewmh_resize_direction(direction) {
                    if self.left_button_down.remove(&win_id) {
                        if let Some(win) = self.windows_by_remote.get(&win_id) {
                            if let Err(e) = win.drag_resize_window(dir) {
                                tracing::debug!(
                                    "drag_resize_window(0x{win_id:x}, {dir:?}) failed: {e}"
                                );
                            }
                        }
                    }
                }
            }
            S2C::WindowState { win_id, action } => {
                let Some(win) = self.windows_by_remote.get(&win_id).cloned() else {
                    return;
                };
                match action {
                    WindowStateAction::SetMinimized(minimized) => {
                        win.set_minimized(minimized);
                    }
                    WindowStateAction::SetMaximized(maximized) => {
                        self.pending_server_resize.remove(&win_id);
                        self.suppress_resize_until.remove(&win_id);
                        let target = maximized.unwrap_or_else(|| !win.is_maximized());
                        let cur_fs = win.fullscreen().is_some();
                        self.last_window_state.insert(win_id, (target, cur_fs));
                        win.set_maximized(target);
                    }
                    WindowStateAction::SetFullscreen(fullscreen) => {
                        self.pending_server_resize.remove(&win_id);
                        self.suppress_resize_until.remove(&win_id);
                        let target = fullscreen.unwrap_or_else(|| win.fullscreen().is_none());
                        let cur_max = win.is_maximized();
                        self.last_window_state.insert(win_id, (cur_max, target));
                        win.set_fullscreen(if target {
                            Some(Fullscreen::Borderless(None))
                        } else {
                            None
                        });
                    }
                    WindowStateAction::SetLevel(level) => {
                        let wl = if level > 0 {
                            WindowLevel::AlwaysOnTop
                        } else if level < 0 {
                            WindowLevel::AlwaysOnBottom
                        } else {
                            WindowLevel::Normal
                        };
                        win.set_window_level(wl);
                    }
                    WindowStateAction::Activate => {
                        let is_hidden = self.hidden_windows.contains(&win_id);
                        if should_auto_unhide(self.hide_all_active, is_hidden) {
                            tracing::info!(
                                "remote window 0x{win_id:x} activated while hidden -> auto-unhiding"
                            );
                            self.set_window_hidden(win_id, false);
                        } else if !is_hidden {
                            if win.is_minimized() == Some(true) {
                                win.set_minimized(false);
                            }
                            win.focus_window();
                        }
                    }
                    WindowStateAction::RequestAttention(critical) => {
                        let kind = if critical {
                            UserAttentionType::Critical
                        } else {
                            UserAttentionType::Informational
                        };
                        win.request_user_attention(Some(kind));
                    }
                }
            }
            S2C::AppList { apps } => {
                tracing::info!("received {} launchable remote apps", apps.len());
                self.remote_apps = apps;
                self.mark_manager_menu_dirty();
            }
            S2C::OpenUrl { url } => {
                if !is_valid_http_url(&url) {
                    tracing::warn!("ignoring invalid S2C::OpenUrl payload: {url}");
                } else if !self.local_url_open
                    || should_open_remotely(&url, &self.ui_cfg.remote_url_domains)
                {
                    tracing::info!("routing URL back to remote browser: {url}");
                    self.conn.send_reliable(C2S::OpenUrlRemote { url });
                } else {
                    tracing::info!("opening remote URL in local browser: {url}");
                    if let Err(e) = open_url_locally(&url) {
                        tracing::warn!(
                            "failed to open URL locally ({e}); falling back to remote browser"
                        );
                        self.conn.send_reliable(C2S::OpenUrlRemote { url });
                    }
                }
            }
            S2C::CursorShape { win_id, shape } => {
                if let Some(win) = self.windows_by_remote.get(&win_id) {
                    win.set_cursor(cursor_shape_to_winit(shape));
                }
            }
            _ => {}
        }
    }

    fn create_local_window(&mut self, event_loop: &ActiveEventLoop, meta: WindowMeta) {
        if self.windows_by_remote.contains_key(&meta.win_id) {
            return;
        }
        let is_transient_overlay = is_transient_kind(meta.kind);
        let native_px = is_native_pixel_mode(meta.scale);
        let (logical_w, logical_h) = meta_logical_size(meta.w, meta.h, meta.scale);
        let initial_size: Size = if native_px {
            Size::Physical(PhysicalSize::new(
                meta.w.max(1) as u32,
                meta.h.max(1) as u32,
            ))
        } else {
            Size::Logical(LogicalSize::new(logical_w as f64, logical_h as f64))
        };
        let pos: Option<Position> = if let Some(pid) = meta.parent_id {
            Some(self.compute_popup_position(pid, meta.rel_x, meta.rel_y))
        } else if meta.rel_x != 0 || meta.rel_y != 0 {
            if native_px {
                Some(Position::Physical(PhysicalPosition::new(
                    meta.rel_x, meta.rel_y,
                )))
            } else {
                Some(Position::Logical(LogicalPosition::new(
                    meta.rel_x as f64,
                    meta.rel_y as f64,
                )))
            }
        } else {
            // Wayland toplevels have no global desktop coordinates and report `(0, 0)`.
            // Explicitly center + cascade on the active/primary monitor so windows (especially
            // borderless `WS_POPUP` windows on Windows, which ignore `CW_USEDEFAULT`) do not
            // pile up at the top-left corner `(0, 0)`.
            let target_mon = self
                .windows_by_remote
                .values()
                .find(|w| w.has_focus())
                .and_then(|w| w.current_monitor())
                .or_else(|| {
                    self.windows_by_remote
                        .values()
                        .find_map(|w| w.current_monitor())
                })
                .or_else(|| event_loop.primary_monitor())
                .or_else(|| event_loop.available_monitors().next());
            target_mon.map(|mon| {
                let mon_scale = mon.scale_factor();
                let mon_pos = mon.position();
                let mon_size = mon.size();
                let (win_phys_w, win_phys_h) = if native_px {
                    (meta.w.max(1) as u32, meta.h.max(1) as u32)
                } else {
                    (
                        (logical_w as f64 * mon_scale).round().max(1.0) as u32,
                        (logical_h as f64 * mon_scale).round().max(1.0) as u32,
                    )
                };
                let existing_toplevels = self
                    .meta_by_remote
                    .values()
                    .filter(|m| !is_transient_kind(m.kind))
                    .count();
                let (x, y) = compute_centered_toplevel_position(
                    mon_pos.x,
                    mon_pos.y,
                    mon_size.width,
                    mon_size.height,
                    win_phys_w,
                    win_phys_h,
                    mon_scale,
                    existing_toplevels,
                );
                Position::Physical(PhysicalPosition::new(x, y))
            })
        };
        let start_hidden = if is_transient_overlay {
            meta.parent_id
                .is_some_and(|pid| self.hidden_windows.contains(&pid))
        } else {
            self.hide_all_active
        };
        let mut attrs = WindowAttributes::default()
            .with_title(meta.title.clone())
            .with_inner_size(initial_size)
            .with_visible(!start_hidden);
        if let Some(pos) = pos {
            attrs = attrs.with_position(pos);
        }
        if !is_transient_overlay {
            if let Some((iw, ih, rgba)) = self.window_icons.get(&meta.win_id) {
                if let Ok(icon) =
                    winit::window::Icon::from_rgba(rgba.clone(), *iw as u32, *ih as u32)
                {
                    attrs = attrs.with_window_icon(Some(icon.clone()));
                    #[cfg(target_os = "windows")]
                    {
                        attrs = attrs.with_taskbar_icon(Some(icon));
                    }
                }
            }
        }
        if is_transient_overlay {
            attrs = attrs
                .with_decorations(false)
                .with_active(false)
                .with_window_level(WindowLevel::AlwaysOnTop);
            #[cfg(target_os = "windows")]
            {
                attrs = attrs.with_skip_taskbar(true);
            }
        } else if !meta.decorated {
            attrs = attrs.with_decorations(false);
        }
        match event_loop.create_window(attrs) {
            Ok(win) => {
                #[cfg(target_os = "windows")]
                if is_transient_overlay && !meta.accept_focus {
                    set_window_no_activate(&win);
                }
                if !is_transient_overlay {
                    win.set_ime_allowed(true);
                    if let Some(l) = self.layouts.back() {
                        if native_px {
                            win.set_max_inner_size(Some(Size::Physical(PhysicalSize::new(
                                l.atlas_w.max(1) as u32,
                                l.atlas_h.max(1) as u32,
                            ))));
                        } else {
                            let (mw, mh) = atlas_max_logical_size(l.atlas_w, l.atlas_h, meta.scale);
                            win.set_max_inner_size(Some(Size::Logical(LogicalSize::new(mw, mh))));
                        }
                    }
                }
                let local_scale = win.scale_factor() as f32;
                let remote_scale = remote_scale_of(meta.scale);
                let win = Arc::new(win);
                let winit_id = win.id();
                if let Err(e) = self.renderer.register_window(meta.win_id, win.clone()) {
                    tracing::error!("register_window {} failed: {e}", meta.win_id);
                    return;
                }
                let win_id = meta.win_id;
                self.remote_by_winit.insert(winit_id, win_id);
                self.windows_by_remote.insert(win_id, win);
                self.suppress_resize_until
                    .insert(win_id, Instant::now() + Duration::from_millis(300));
                self.meta_by_remote.insert(win_id, meta);
                if start_hidden && !is_transient_overlay {
                    self.hidden_windows.insert(win_id);
                    self.conn.send_reliable(C2S::WindowSetVisible {
                        win_id,
                        visible: false,
                    });
                }
                if !is_transient_overlay && (local_scale - remote_scale).abs() > 0.05 {
                    let inner_logical = self
                        .windows_by_remote
                        .get(&win_id)
                        .map(|w| w.inner_size().to_logical::<u32>(local_scale as f64));
                    let (req_w, req_h) = inner_logical
                        .filter(|s| s.width > 0 && s.height > 0)
                        .map(|s| (s.width, s.height))
                        .unwrap_or((logical_w.max(1), logical_h.max(1)));
                    self.conn.send(C2S::WindowResize {
                        win_id,
                        w: req_w.min(u16::MAX as u32) as u16,
                        h: req_h.min(u16::MAX as u32) as u16,
                        scale: local_scale,
                    });
                }
            }
            Err(e) => tracing::error!("create_window {} failed: {e}", meta.win_id),
        }
    }

    fn drain_network(&mut self, event_loop: &ActiveEventLoop) {
        if self.disconnected {
            if let Some(due) = self.reconnect_at {
                if Instant::now() >= due {
                    tracing::info!(
                        "attempting reconnect #{} to {} ...",
                        self.reconnect_attempt,
                        self.connect_cfg.display_target()
                    );
                    match self.connect_cfg.connect() {
                        Ok(new_conn) => {
                            tracing::info!("reconnected to seam-server!");
                            self.conn = new_conn;
                            self.disconnected = false;
                            self.reconnect_at = None;
                            self.reconnect_attempt = 0;
                            self.mark_manager_menu_dirty();
                        }
                        Err(e) => {
                            self.reconnect_attempt = self.reconnect_attempt.saturating_add(1);
                            let delay_secs = (1u64 << self.reconnect_attempt.min(3)).min(5);
                            tracing::warn!(
                                "reconnect failed: {e}; retrying in {delay_secs}s"
                            );
                            self.reconnect_at =
                                Some(Instant::now() + Duration::from_secs(delay_secs));
                        }
                    }
                }
            }
            return;
        }

        let mut latest_frame = None;
        loop {
            match self.conn.events.try_recv() {
                Ok(ClientEvent::Control(msg)) => self.handle_s2c(event_loop, msg),
                Ok(ClientEvent::VideoFrame { epoch, frame }) => {
                    latest_frame = Some((epoch, frame));
                }
                Ok(ClientEvent::EncodedVideo { .. }) | Ok(ClientEvent::AudioPcmu(_)) => {}
                Ok(ClientEvent::Disconnected) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.handle_disconnect();
                    return;
                }
                Ok(ClientEvent::Connected) => {
                    self.conn.send_reliable(C2S::SetUrlForwarding {
                        enabled: self.local_url_open,
                    });
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
            }
        }

        if let Some((epoch, frame)) = latest_frame {
            self.renderer.upload_frame(&frame);
            if let Some(layout) = self.find_layout(epoch).cloned() {
                for slot in &layout.slots {
                    let remote_scale = self
                        .meta_by_remote
                        .get(&slot.win_id)
                        .map(|m| remote_scale_of(m.scale))
                        .unwrap_or(1.0);
                    let local_scale = self
                        .windows_by_remote
                        .get(&slot.win_id)
                        .map(|w| w.scale_factor() as f32)
                        .unwrap_or(1.0);
                    let eff_scale = effective_remote_scale(remote_scale, local_scale);
                    self.renderer.render_window(
                        slot.win_id,
                        slot,
                        layout.atlas_w,
                        layout.atlas_h,
                        eff_scale,
                        local_scale,
                    );
                }
                self.active_layout = Some(layout);
            }
        }
    }

    fn render_window_from_active_layout(&mut self, win_id: u32) {
        let Some(layout) = self.active_layout.clone() else {
            return;
        };
        let Some(slot) = layout.slots.iter().find(|s| s.win_id == win_id) else {
            return;
        };
        let remote_scale = self
            .meta_by_remote
            .get(&win_id)
            .map(|m| remote_scale_of(m.scale))
            .unwrap_or(1.0);
        let local_scale = self
            .windows_by_remote
            .get(&win_id)
            .map(|w| w.scale_factor() as f32)
            .unwrap_or(1.0);
        let eff_scale = effective_remote_scale(remote_scale, local_scale);
        self.renderer.render_window(
            win_id,
            slot,
            layout.atlas_w,
            layout.atlas_h,
            eff_scale,
            local_scale,
        );
    }

    fn update_toplevel_max_size(&self, win_id: u32) {
        let (Some(win), Some(meta), Some(layout)) = (
            self.windows_by_remote.get(&win_id),
            self.meta_by_remote.get(&win_id),
            self.layouts.back(),
        ) else {
            return;
        };
        if is_transient_kind(meta.kind) {
            return;
        }
        if is_native_pixel_mode(meta.scale) {
            win.set_max_inner_size(Some(Size::Physical(PhysicalSize::new(
                layout.atlas_w.max(1) as u32,
                layout.atlas_h.max(1) as u32,
            ))));
        } else {
            let (mw, mh) = atlas_max_logical_size(layout.atlas_w, layout.atlas_h, meta.scale);
            win.set_max_inner_size(Some(Size::Logical(LogicalSize::new(mw, mh))));
        }
    }

    fn reposition_child_overlays(&self, parent_id: u32) {
        let children: Vec<(u32, i32, i32)> = self
            .meta_by_remote
            .values()
            .filter(|m| is_transient_kind(m.kind) && m.parent_id == Some(parent_id))
            .map(|m| (m.win_id, m.rel_x, m.rel_y))
            .collect();
        for (child_id, rx, ry) in children {
            if let Some(child_win) = self.windows_by_remote.get(&child_id) {
                let pos = self.compute_popup_position(parent_id, rx, ry);
                child_win.set_outer_position(pos);
            }
        }
    }

    fn handle_disconnect(&mut self) {
        tracing::warn!("server disconnected, scheduling auto-reconnect in 1s");
        for win_id in self.windows_by_remote.keys().copied().collect::<Vec<_>>() {
            self.renderer.remove_window(win_id);
        }
        self.windows_by_remote.clear();
        self.remote_by_winit.clear();
        self.meta_by_remote.clear();
        self.window_icons.clear();
        self.hidden_windows.clear();
        self.hide_all_active = false;
        self.layouts.clear();
        self.active_layout = None;
        self.suppressed_keys.clear();
        self.ime_composing = false;
        self.ime_cursor_rect.clear();
        self.last_click_pos.clear();
        self.left_button_down.clear();
        self.focus_tracker.clear();
        self.pending_server_resize.clear();
        self.last_window_state.clear();
        self.had_remote_surface = false;
        self.empty_exit_at = None;
        self.tray.clear_remote_icons();
        self.remote_tray_labels.clear();
        self.disconnected = true;
        self.reconnect_attempt = 1;
        self.reconnect_at = Some(Instant::now() + Duration::from_secs(1));
        self.mark_manager_menu_dirty();
    }

    fn sync_ime_cursor_area(&self, remote_id: u32) {
        if let Some(win) = self.windows_by_remote.get(&remote_id) {
            let native_px = self
                .meta_by_remote
                .get(&remote_id)
                .map(|m| is_native_pixel_mode(m.scale))
                .unwrap_or(true);
            if let Some(&rect) = self.ime_cursor_rect.get(&remote_id) {
                if native_px {
                    win.set_ime_cursor_area(
                        Position::Physical(PhysicalPosition::new(rect.x, rect.y)),
                        Size::Physical(PhysicalSize::new(rect.w.max(1) as u32, rect.h.max(1) as u32)),
                    );
                } else {
                    win.set_ime_cursor_area(
                        Position::Logical(LogicalPosition::new(rect.x as f64, rect.y as f64)),
                        Size::Logical(LogicalSize::new(rect.w.max(1) as f64, rect.h.max(1) as f64)),
                    );
                }
            } else if let Some(&(x, y)) = self.last_click_pos.get(&remote_id) {
                if native_px {
                    win.set_ime_cursor_area(
                        Position::Physical(PhysicalPosition::new(x.round() as i32, y.round() as i32)),
                        Size::Physical(PhysicalSize::new(1, 24)),
                    );
                } else {
                    win.set_ime_cursor_area(
                        Position::Logical(LogicalPosition::new(x as f64, y as f64)),
                        Size::Logical(LogicalSize::new(1.0, 24.0)),
                    );
                }
            }
        }
    }

    fn manager_menu_state(&self) -> ManagerMenuState {
        ManagerMenuState {
            target: self.connect_cfg.display_target(),
            disconnected: self.disconnected,
            running_apps: group_running_apps(&self.meta_by_remote, &self.hidden_windows),
            remote_apps: self.remote_apps.clone(),
            local_url_open: self.local_url_open,
            swap_super_ctrl: self.ui_cfg.swap_super_ctrl,
            show_cmd_ctrl_toggle: cfg!(target_os = "macos"),
        }
    }

    fn upsert_tray_icon(
        &mut self,
        id: String,
        title: String,
        tooltip: String,
        icon_w: u16,
        icon_h: u16,
        icon_rgba: Vec<u8>,
    ) {
        self.remote_tray_labels
            .insert(id.clone(), (title.clone(), tooltip.clone()));
        self.tray
            .upsert_remote_icon(id, title, tooltip, icon_w, icon_h, icon_rgba);
    }

    fn remove_tray_icon(&mut self, id: &str) {
        self.remote_tray_labels.remove(id);
        self.tray.remove_remote_icon(id);
    }

    fn ensure_manager_tray(&mut self) {
        if self.tray.has_manager() || self.tray.manager_attempted() {
            return;
        }
        let state = self.manager_menu_state();
        self.tray.ensure_manager(|| state);
        if self.tray.has_manager() {
            self.manager_menu_dirty = false;
        }
    }

    fn refresh_manager_menu_if_dirty(&mut self) {
        if !self.manager_menu_dirty || !self.tray.has_manager() {
            return;
        }
        let state = self.manager_menu_state();
        self.tray.update_manager_menu(&state);
        self.manager_menu_dirty = false;
    }

    fn poll_notification_clicks(&mut self) {
        while let Ok(app_name) = self.notif_click_rx.try_recv() {
            tracing::info!("desktop notification clicked for app '{app_name}'");
            let needle = app_name.trim().to_lowercase();
            let mut matched_wins: Vec<u32> = self
                .meta_by_remote
                .values()
                .filter(|m| m.kind == WindowKind::Toplevel)
                .filter(|m| {
                    if needle.is_empty() {
                        return false;
                    }
                    let app = m.app_id.trim().to_lowercase();
                    let title = m.title.trim().to_lowercase();
                    (!app.is_empty() && (needle.contains(&app) || app.contains(&needle)))
                        || (!title.is_empty()
                            && (needle.contains(&title) || title.contains(&needle)))
                })
                .map(|m| m.win_id)
                .collect();
            // 1. Prefer open toplevels matching `app_name`.
            if !matched_wins.is_empty() {
                matched_wins.sort_unstable();
                for wid in matched_wins {
                    self.bring_window_to_front(wid);
                }
                continue;
            }
            // 2. Next, check remote tray icons matching `app_name` (e.g. an app minimized
            //    or closed to the tray while another unrelated app has an open window).
            let matched_tray = self
                .remote_tray_labels
                .iter()
                .find(|(id, (title, tooltip))| {
                    if needle.is_empty() {
                        return false;
                    }
                    let id_l = id.to_lowercase();
                    let t_l = title.trim().to_lowercase();
                    let tip_l = tooltip.trim().to_lowercase();
                    (!t_l.is_empty() && (needle.contains(&t_l) || t_l.contains(&needle)))
                        || (!tip_l.is_empty()
                            && (needle.contains(&tip_l) || tip_l.contains(&needle)))
                        || id_l.contains(&needle)
                })
                .map(|(id, _)| id.clone());
            if let Some(id) = matched_tray {
                tracing::info!("notification click -> C2S::TrayActivate '{id}'");
                self.conn.send_reliable(C2S::TrayActivate { id, x: 0, y: 0 });
                continue;
            }
            // 3. Fallback when neither name matched: if there is a single open toplevel
            //    or a single remote tray icon in the session, wake it.
            let all_toplevels: Vec<u32> = self
                .meta_by_remote
                .values()
                .filter(|m| m.kind == WindowKind::Toplevel)
                .map(|m| m.win_id)
                .collect();
            if all_toplevels.len() == 1 {
                self.bring_window_to_front(all_toplevels[0]);
            } else if self.remote_tray_labels.len() == 1 {
                if let Some(id) = self.remote_tray_labels.keys().next().cloned() {
                    tracing::info!("notification click fallback -> C2S::TrayActivate '{id}'");
                    self.conn.send_reliable(C2S::TrayActivate { id, x: 0, y: 0 });
                }
            }
        }
    }

    fn poll_tray_commands(&mut self, event_loop: &ActiveEventLoop) {
        for cmd in self.tray.poll_commands() {
            match cmd {
                TrayCommand::ActivateRemoteTray(remote_tray_id) => {
                    tracing::info!("tray left-click -> C2S::TrayActivate '{remote_tray_id}'");
                    let tray_label = self.remote_tray_labels.get(&remote_tray_id).cloned();
                    let minimized_windows: HashSet<u32> = self
                        .windows_by_remote
                        .iter()
                        .filter_map(|(&wid, w)| (w.is_minimized() == Some(true)).then_some(wid))
                        .collect();
                    let to_restore = tray_restore_target_wins(
                        &remote_tray_id,
                        tray_label.as_ref().map(|(t, tip)| (t.as_str(), tip.as_str())),
                        &self.meta_by_remote,
                        &self.hidden_windows,
                        &minimized_windows,
                        self.remote_tray_labels.len(),
                    );
                    self.conn.send_reliable(C2S::TrayActivate {
                        id: remote_tray_id,
                        x: 0,
                        y: 0,
                    });
                    // If a matching local toplevel is currently hidden or minimized on the host
                    // OS, restore it immediately (Wayland apps have no direct way to unminimize
                    // a remote client window when Activate(0, 0) fires). Leave already-visible
                    // windows untouched so apps that toggle-hide on tray click still work.
                    for wid in to_restore {
                        self.bring_window_to_front(wid);
                    }
                }
                TrayCommand::RemoteTrayMenuClick { id, item_id } => {
                    tracing::info!(
                        "tray menu click -> C2S::TrayMenuClick '{id}' item_id={item_id}"
                    );
                    self.conn
                        .send_reliable(C2S::TrayMenuClick { id, item_id });
                }
                TrayCommand::ManagerAction(action) => match action {
                    ManagerMenuAction::ToggleAppVisible(win_ids) => {
                        let any_visible =
                            win_ids.iter().any(|id| !self.hidden_windows.contains(id));
                        for wid in win_ids {
                            self.set_window_hidden(wid, any_visible);
                        }
                    }
                    ManagerMenuAction::BringAppFront(win_ids) => {
                        for wid in win_ids {
                            self.bring_window_to_front(wid);
                        }
                    }
                    ManagerMenuAction::CloseApp(win_ids) => {
                        for wid in win_ids {
                            self.conn.send_reliable(C2S::WindowClose { win_id: wid });
                        }
                    }
                    ManagerMenuAction::ForceQuitApp(win_ids) => {
                        for wid in win_ids {
                            self.conn
                                .send_reliable(C2S::WindowForceClose { win_id: wid });
                        }
                    }
                    ManagerMenuAction::LaunchApp(app_id) => {
                        tracing::info!("launching remote app via wlcast tray: {app_id}");
                        self.conn.send_reliable(C2S::LaunchApp { id: app_id });
                    }
                    ManagerMenuAction::RefreshApps => {
                        self.conn.send_reliable(C2S::RequestAppList);
                    }
                    ManagerMenuAction::ToggleLocalUrlOpen => {
                        self.local_url_open = !self.local_url_open;
                        tracing::info!("local URL opening toggled -> {}", self.local_url_open);
                        self.conn.send_reliable(C2S::SetUrlForwarding {
                            enabled: self.local_url_open,
                        });
                        self.mark_manager_menu_dirty();
                    }
                    ManagerMenuAction::ToggleSwapSuperCtrl => {
                        self.ui_cfg.swap_super_ctrl = !self.ui_cfg.swap_super_ctrl;
                        tracing::info!(
                            "Cmd<->Ctrl swap toggled -> {}",
                            self.ui_cfg.swap_super_ctrl
                        );
                        self.mark_manager_menu_dirty();
                    }
                    ManagerMenuAction::ShowAll => {
                        self.show_all_windows();
                    }
                    ManagerMenuAction::HideAll => {
                        self.hide_all_windows();
                    }
                    ManagerMenuAction::Reconnect => {
                        self.force_reconnect_now();
                    }
                    ManagerMenuAction::QuitClient => {
                        tracing::info!("Quit wlcast selected from tray");
                        event_loop.exit();
                        return;
                    }
                },
            }
        }
    }

    fn window_needs_resize(win: &Window, target: Size) -> bool {
        let scale = win.scale_factor();
        match target {
            Size::Physical(ps) => {
                let cur = win.inner_size();
                cur.width != ps.width || cur.height != ps.height
            }
            Size::Logical(ls) => {
                let cur = win.inner_size().to_logical::<u32>(scale);
                cur.width != ls.width as u32 || cur.height != ls.height as u32
            }
        }
    }

    fn apply_pending_server_resizes(&mut self) {
        if self.pending_server_resize.is_empty() {
            return;
        }
        let mut ready = Vec::new();
        for (&win_id, &(target, from_minimized)) in &self.pending_server_resize {
            let Some(win) = self.windows_by_remote.get(&win_id) else {
                ready.push((win_id, None));
                continue;
            };
            if win.is_minimized() == Some(true) {
                continue;
            }
            let drag_settled = from_minimized
                || self
                    .last_local_resize
                    .get(&win_id)
                    .map_or(true, |t| t.elapsed() >= Duration::from_millis(800));
            if drag_settled {
                ready.push((win_id, Some(target)));
            }
        }
        for (win_id, target) in ready {
            self.pending_server_resize.remove(&win_id);
            if let (Some(target), Some(win)) = (target, self.windows_by_remote.get(&win_id)) {
                if Self::window_needs_resize(win, target) {
                    self.suppress_resize_until
                        .insert(win_id, Instant::now() + Duration::from_millis(200));
                    let _ = win.request_inner_size(target);
                }
            }
        }
    }

    fn flush_pending_resizes(&mut self) {
        if self.pending_resize.is_empty()
            || self.last_resize_flush.elapsed() < Duration::from_millis(50)
        {
            return;
        }
        self.last_resize_flush = Instant::now();
        for (win_id, (w, h, scale)) in self.pending_resize.drain() {
            self.conn.send(C2S::WindowResize {
                win_id,
                w,
                h,
                scale,
            });
        }
    }
}

impl ApplicationHandler for SeamApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            std::time::Instant::now() + Duration::from_millis(8),
        ));
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some((win_id, focused)) = self.focus_tracker.flush_pending() {
            self.conn.send(C2S::WindowFocus { win_id, focused });
        }
        self.ensure_manager_tray();
        self.drain_network(event_loop);
        self.poll_tray_commands(event_loop);
        self.poll_notification_clicks();
        self.refresh_manager_menu_if_dirty();
        if let Some(deadline) = self.empty_exit_at {
            if Instant::now() >= deadline {
                tracing::info!(
                    "all remote windows and tray icons closed for {:?}; exiting client",
                    EMPTY_EXIT_DEBOUNCE
                );
                event_loop.exit();
                return;
            }
        }
        self.apply_pending_server_resizes();
        self.flush_pending_resizes();
        self.poll_local_clipboard();
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            std::time::Instant::now() + Duration::from_millis(8),
        ));
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(&remote_id) = self.remote_by_winit.get(&window_id) else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => {
                // Forward close to the remote app and wait for S2C::WindowDestroy
                // to tear down the local window (matching ManagerMenuAction::CloseApp
                // and standard X11/Wayland WM semantics). Optimistically destroying the
                // local winit window here permanently loses windows for apps that
                // intercept close (save prompts, close-to-tray keeping the surface alive).
                self.conn
                    .send_reliable(C2S::WindowClose { win_id: remote_id });
            }
            WindowEvent::Resized(size) => {
                self.renderer.resize_window(remote_id, size.width, size.height);
                if size.width == 0 || size.height == 0 {
                    return;
                }
                self.render_window_from_active_layout(remote_id);
                if self
                    .meta_by_remote
                    .get(&remote_id)
                    .is_some_and(|m| is_transient_kind(m.kind))
                {
                    return;
                }
                if let Some(&deadline) = self.suppress_resize_until.get(&remote_id) {
                    if Instant::now() < deadline {
                        return;
                    }
                }
                if let Some(win) = self.windows_by_remote.get(&remote_id) {
                    // Windows emits a small transient WM_SIZE (e.g. 160x28) when minimizing a
                    // window; never forward minimized sizes to the remote X11/Wayland server.
                    if win.is_minimized() == Some(true) {
                        return;
                    }
                    // Keep remote _NET_WM_STATE in sync when the user maximizes/restores or
                    // toggles fullscreen via local OS shortcuts (Win+Up/Down, Aero Snap, etc.).
                    let cur_state = (win.is_maximized(), win.fullscreen().is_some());
                    let prev_state = self
                        .last_window_state
                        .get(&remote_id)
                        .copied()
                        .unwrap_or((false, false));
                    if cur_state != prev_state {
                        self.last_window_state.insert(remote_id, cur_state);
                        self.conn.send(C2S::WindowStateSync {
                            win_id: remote_id,
                            maximized: cur_state.0,
                            fullscreen: cur_state.1,
                        });
                    }
                    // If the remote app resized while we were minimized, apply that authoritative
                    // size on restore instead of forwarding the stale pre-minimize dimensions back.
                    if matches!(self.pending_server_resize.get(&remote_id), Some(&(_, true))) {
                        if let Some((target, _)) = self.pending_server_resize.remove(&remote_id) {
                            if Self::window_needs_resize(win, target) {
                                self.suppress_resize_until.insert(
                                    remote_id,
                                    Instant::now() + Duration::from_millis(200),
                                );
                                let _ = win.request_inner_size(target);
                            }
                            return;
                        }
                    }
                    let scale = win.scale_factor();
                    let native_px = self
                        .meta_by_remote
                        .get(&remote_id)
                        .map(|m| is_native_pixel_mode(m.scale))
                        .unwrap_or(true);
                    let (req_w, req_h) = if native_px {
                        (
                            size.width.min(u16::MAX as u32) as u16,
                            size.height.min(u16::MAX as u32) as u16,
                        )
                    } else {
                        let logical = size.to_logical::<u32>(scale);
                        (
                            logical.width.min(u16::MAX as u32) as u16,
                            logical.height.min(u16::MAX as u32) as u16,
                        )
                    };
                    if req_w > 0 && req_h > 0 {
                        let changed = self
                            .meta_by_remote
                            .get(&remote_id)
                            .map(|m| {
                                if native_px {
                                    m.w != req_w || m.h != req_h
                                } else {
                                    let (cur_lw, cur_lh) = meta_logical_size(m.w, m.h, m.scale);
                                    cur_lw != req_w as u32 || cur_lh != req_h as u32
                                }
                            })
                            .unwrap_or(true);
                        if changed {
                            if let Some(m) = self.meta_by_remote.get_mut(&remote_id) {
                                if native_px {
                                    m.w = req_w;
                                    m.h = req_h;
                                } else {
                                    let rs = remote_scale_of(m.scale);
                                    m.w = ((req_w as f32 * rs)
                                        .round()
                                        .clamp(1.0, u16::MAX as f32))
                                        as u16;
                                    m.h = ((req_h as f32 * rs)
                                        .round()
                                        .clamp(1.0, u16::MAX as f32))
                                        as u16;
                                }
                            }
                            self.pending_server_resize.remove(&remote_id);
                            self.last_local_resize.insert(remote_id, Instant::now());
                            self.pending_resize
                                .insert(remote_id, (req_w, req_h, scale as f32));
                            self.flush_pending_resizes();
                        }
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                tracing::info!(
                    "window 0x{:x} scale factor changed to {:.2}x",
                    remote_id,
                    scale_factor
                );
                self.update_toplevel_max_size(remote_id);
                self.reposition_child_overlays(remote_id);
                let is_overlay = self
                    .meta_by_remote
                    .get(&remote_id)
                    .is_some_and(|m| is_transient_kind(m.kind));
                if !is_overlay {
                    let logical_dims = self
                        .meta_by_remote
                        .get(&remote_id)
                        .map(|m| meta_logical_size(m.w, m.h, m.scale))
                        .or_else(|| {
                            self.windows_by_remote.get(&remote_id).and_then(|win| {
                                let size = win.inner_size();
                                if size.width > 0 && size.height > 0 {
                                    let l = size.to_logical::<u32>(win.scale_factor());
                                    (l.width > 0 && l.height > 0).then_some((l.width, l.height))
                                } else {
                                    None
                                }
                            })
                        });
                    if let Some((lw, lh)) = logical_dims {
                        self.pending_resize.insert(
                            remote_id,
                            (
                                lw.min(u16::MAX as u32) as u16,
                                lh.min(u16::MAX as u32) as u16,
                                scale_factor as f32,
                            ),
                        );
                        self.flush_pending_resizes();
                    }
                }
                if let Some(win) = self.windows_by_remote.get(&remote_id) {
                    win.request_redraw();
                }
            }
            WindowEvent::Moved(_) => {
                self.reposition_child_overlays(remote_id);
            }
            WindowEvent::CursorMoved { position, .. } => {
                let native_px = self
                    .meta_by_remote
                    .get(&remote_id)
                    .map(|m| is_native_pixel_mode(m.scale))
                    .unwrap_or(true);
                let (lx, ly) = if native_px {
                    (position.x as f32, position.y as f32)
                } else {
                    let scale = self
                        .windows_by_remote
                        .get(&remote_id)
                        .map(|w| w.scale_factor())
                        .unwrap_or(1.0);
                    ((position.x / scale) as f32, (position.y / scale) as f32)
                };
                self.last_cursor.insert(remote_id, (lx, ly));
                self.conn.send(C2S::PointerMove {
                    win_id: remote_id,
                    x: lx,
                    y: ly,
                });
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if button == MouseButton::Left {
                    match state {
                        ElementState::Pressed => {
                            self.left_button_down.insert(remote_id);
                        }
                        ElementState::Released => {
                            self.left_button_down.remove(&remote_id);
                        }
                    }
                }
                let btn = match button {
                    MouseButton::Left => 1,
                    MouseButton::Right => 2,
                    MouseButton::Middle => 3,
                    _ => 0,
                };
                if let Some(&(x, y)) = self.last_cursor.get(&remote_id) {
                    self.conn.send_reliable(C2S::PointerMove {
                        win_id: remote_id,
                        x,
                        y,
                    });
                    if button == MouseButton::Left && state == ElementState::Pressed {
                        self.last_click_pos.insert(remote_id, (x, y));
                        self.sync_ime_cursor_area(remote_id);
                    }
                }
                self.conn.send(C2S::PointerButton {
                    win_id: remote_id,
                    button: btn,
                    pressed: state == ElementState::Pressed,
                });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(p) => (p.x as f32 / 32.0, p.y as f32 / 32.0),
                };
                if let Some(&(x, y)) = self.last_cursor.get(&remote_id) {
                    self.conn.send_reliable(C2S::PointerMove {
                        win_id: remote_id,
                        x,
                        y,
                    });
                }
                self.conn.send(C2S::PointerScroll {
                    win_id: remote_id,
                    dx,
                    dy,
                });
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    let has_shortcut_mod = self.modifiers.control_key()
                        || self.modifiers.alt_key()
                        || self.modifiers.super_key();
                    let is_ime_key = !has_shortcut_mod
                        && (self.ime_composing
                            || matches!(
                                event.logical_key,
                                Key::Named(NamedKey::Process) | Key::Unidentified(_)
                            ));
                    match event.state {
                        ElementState::Pressed if is_ime_key => {
                            self.suppressed_keys.insert(code);
                            return;
                        }
                        ElementState::Released if self.suppressed_keys.remove(&code) => {
                            return;
                        }
                        _ => {}
                    }
                    if let Some(evdev) =
                        winit_keycode_to_evdev_mapped(code, self.ui_cfg.swap_super_ctrl)
                    {
                        self.conn.send(C2S::KeyEvent {
                            keycode: evdev,
                            pressed: event.state == ElementState::Pressed,
                            modifiers: 0,
                        });
                    }
                }
            }
            WindowEvent::Focused(focused) => {
                if focused {
                    self.sync_ime_cursor_area(remote_id);
                } else {
                    self.ime_composing = false;
                    self.suppressed_keys.clear();
                    self.modifiers = ModifiersState::empty();
                    self.left_button_down.remove(&remote_id);
                }
                for (win_id, f) in self
                    .focus_tracker
                    .on_focused(&self.meta_by_remote, remote_id, focused)
                {
                    self.conn.send(C2S::WindowFocus { win_id, focused: f });
                }
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Enabled => {
                    // Ime::Enabled only means IME is turned on for this window, NOT that an
                    // active preedit composition is in progress. Setting ime_composing=true here
                    // would swallow Backspace/Enter/Arrows when not composing.
                    self.sync_ime_cursor_area(remote_id);
                }
                Ime::Commit(text) => {
                    self.ime_composing = false;
                    if !text.is_empty() {
                        tracing::info!("IME commit -> server: {} bytes", text.len());
                        self.conn.send(C2S::ImeCommit {
                            win_id: remote_id,
                            text,
                        });
                    }
                }
                Ime::Preedit(text, cursor) => {
                    self.ime_composing = !text.is_empty();
                    if self.ime_composing {
                        self.sync_ime_cursor_area(remote_id);
                    }
                    self.conn.send(C2S::ImePreedit {
                        win_id: remote_id,
                        text,
                        cursor: cursor.map(|(a, b)| (a as u32, b as u32)),
                    });
                }
                Ime::Disabled => {
                    self.ime_composing = false;
                    self.suppressed_keys.clear();
                }
            },
            WindowEvent::DroppedFile(path) => {
                let meta = match std::fs::metadata(&path) {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::warn!("failed inspecting dropped file {}: {e}", path.display());
                        return;
                    }
                };
                if !meta.is_file() {
                    tracing::warn!("ignoring non-regular dropped path: {}", path.display());
                    return;
                }
                if meta.len() == 0 {
                    tracing::warn!("ignoring empty dropped file: {}", path.display());
                    return;
                }
                if meta.len() > MAX_BULK_BYTES as u64 {
                    tracing::warn!(
                        "dropped file {} exceeds {} MiB limit ({} bytes)",
                        path.display(),
                        MAX_BULK_BYTES / (1024 * 1024),
                        meta.len()
                    );
                    return;
                }
                match std::fs::read(&path) {
                    Ok(bytes) if bytes.is_empty() => {
                        tracing::warn!("ignoring empty dropped file: {}", path.display());
                    }
                    Ok(bytes) if bytes.len() > MAX_BULK_BYTES => {
                        tracing::warn!(
                            "dropped file {} exceeds {} MiB limit ({} bytes)",
                            path.display(),
                            MAX_BULK_BYTES / (1024 * 1024),
                            bytes.len()
                        );
                    }
                    Ok(bytes) => {
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("dropped-file")
                            .to_string();
                        let tid = self.next_tid();
                        let chunks = split_bulk_c2s(
                            tid,
                            BulkKind::FileDrop,
                            remote_id,
                            &name,
                            &bytes,
                        );
                        tracing::info!(
                            "file drop client->server: {} ({} bytes, {} chunks) -> win=0x{:x}",
                            name,
                            bytes.len(),
                            chunks.len(),
                            remote_id
                        );
                        for c in chunks {
                            self.conn.send(c);
                        }
                    }
                    Err(e) => {
                        tracing::warn!("failed reading dropped file {}: {e}", path.display());
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                self.render_window_from_active_layout(remote_id);
            }
            _ => {}
        }
    }
}

pub fn run_gui(
    conn: ClientConnection,
    connect_cfg: ConnectConfig,
    ui_cfg: ClientUiConfig,
    force_software: bool,
) -> Result<(), String> {
    let event_loop = EventLoop::new().map_err(|e| format!("event loop init failed: {e}"))?;
    let mut app = SeamApp::new(conn, connect_cfg, ui_cfg, force_software);
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("event loop failed: {e}"))
}

fn encode_rgba_to_png(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(rgba).ok()?;
    }
    Some(out)
}

fn decode_png_to_rgba(png_bytes: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(png_bytes));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let w = info.width as usize;
    let h = info.height as usize;
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(w * h * 4);
            for chunk in raw.chunks_exact(3) {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(w * h * 4);
            for chunk in raw.chunks_exact(2) {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(w * h * 4);
            for &g in raw {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        _ => return None,
    };
    Some((w, h, rgba))
}

/// Compute a centered (with gentle cascade) initial physical position on a monitor
/// for a toplevel window that did not provide explicit desktop coordinates (`(0, 0)`).
fn compute_centered_toplevel_position(
    mon_x: i32,
    mon_y: i32,
    mon_w: u32,
    mon_h: u32,
    win_w: u32,
    win_h: u32,
    mon_scale: f64,
    existing_toplevels: usize,
) -> (i32, i32) {
    let mw = mon_w as i64;
    let mh = mon_h as i64;
    let ww = win_w as i64;
    let wh = win_h as i64;
    let base_x = mon_x as i64 + ((mw - ww) / 2).max(0);
    let base_y = mon_y as i64 + ((mh - wh) / 2).max(0);
    let step = (32.0 * mon_scale.max(0.5)).round() as i64;
    let cascade = (existing_toplevels % 6) as i64 * step;
    let max_x = (mon_x as i64 + mw - ww).max(mon_x as i64);
    let max_y = (mon_y as i64 + mh - wh).max(mon_y as i64);
    let x = (base_x + cascade).clamp(mon_x as i64, max_x) as i32;
    let y = (base_y + cascade).clamp(mon_y as i64, max_y) as i32;
    (x, y)
}

/// Encode `text` into a NUL-terminated fixed-size UTF-16 buffer without splitting
/// surrogate pairs.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn write_utf16_fixed<const N: usize>(dst: &mut [u16; N], text: &str) {
    dst.fill(0);
    if N <= 1 {
        return;
    }
    let mut pos = 0;
    for ch in text.chars() {
        let len = ch.len_utf16();
        if pos + len >= N {
            break;
        }
        ch.encode_utf16(&mut dst[pos..pos + len]);
        pos += len;
    }
}

fn show_desktop_notification(
    app_name: &str,
    summary: &str,
    body: &str,
    click_tx: std::sync::mpsc::Sender<String>,
) {
    #[cfg(target_os = "windows")]
    {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::OnceLock;
        use windows::core::w;
        use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::UI::Shell::{
            Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD,
            NIM_DELETE, NOTIFYICONDATAW,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
            GetWindowLongPtrW, KillTimer, LoadIconW, PostQuitMessage, RegisterClassW, SetTimer,
            SetWindowLongPtrW, TranslateMessage, GWLP_USERDATA, HWND_MESSAGE, IDI_APPLICATION, MSG,
            WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_NCDESTROY, WM_TIMER, WNDCLASSW,
        };

        const WM_NOTIF_CALLBACK: u32 = WM_APP + 1;
        const NIN_BALLOONHIDE: isize = 0x0403;
        const NIN_BALLOONTIMEOUT: isize = 0x0404;
        const NIN_BALLOONUSERCLICK: isize = 0x0405;
        const NOTIF_TIMER_ID: usize = 1;

        struct NotifState {
            click_tx: std::sync::mpsc::Sender<String>,
            app_name: String,
        }

        unsafe extern "system" fn notif_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            match msg {
                WM_NOTIF_CALLBACK => {
                    if lparam.0 == NIN_BALLOONUSERCLICK {
                        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const NotifState;
                        if !ptr.is_null() {
                            let st = unsafe { &*ptr };
                            let _ = st.click_tx.send(st.app_name.clone());
                        }
                        unsafe { PostQuitMessage(0) };
                        return LRESULT(0);
                    }
                    if lparam.0 == NIN_BALLOONTIMEOUT || lparam.0 == NIN_BALLOONHIDE {
                        unsafe { PostQuitMessage(0) };
                        return LRESULT(0);
                    }
                }
                WM_TIMER => {
                    unsafe { PostQuitMessage(0) };
                    return LRESULT(0);
                }
                WM_NCDESTROY => {
                    let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *mut NotifState;
                    if !ptr.is_null() {
                        drop(unsafe { Box::from_raw(ptr) });
                    }
                }
                _ => {}
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        static NEXT_NOTIFY_ID: AtomicU32 = AtomicU32::new(0x574C_0001);
        static CLASS_REGISTERED: OnceLock<()> = OnceLock::new();

        let clean = |s: &str| s.replace(['\r', '\n'], " ");
        let title = if app_name.is_empty() {
            clean(summary)
        } else if summary.is_empty() {
            clean(app_name)
        } else {
            clean(&format!("{app_name} · {summary}"))
        };
        let mut msg = clean(body);
        if msg.trim().is_empty() {
            msg = if title.is_empty() {
                "Notification".to_string()
            } else {
                title.clone()
            };
        }
        let tip = if app_name.is_empty() {
            "wlcast".to_string()
        } else {
            clean(app_name)
        };
        let clicked_app = app_name.to_string();
        let uid = NEXT_NOTIFY_ID.fetch_add(1, Ordering::Relaxed);

        // Display the notification natively via Win32 `Shell_NotifyIconW` with a message
        // loop so Windows attributes the toast to `wlcast` and clicking it wakes the app.
        std::thread::spawn(move || unsafe {
            CLASS_REGISTERED.get_or_init(|| {
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(notif_wnd_proc),
                    lpszClassName: w!("wlcast_notif_wnd"),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
            });
            let Ok(hwnd) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("wlcast_notif_wnd"),
                w!("wlcast"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            ) else {
                return;
            };
            let state_ptr = Box::into_raw(Box::new(NotifState {
                click_tx,
                app_name: clicked_app,
            }));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

            let mut nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: uid,
                uFlags: NIF_INFO | NIF_TIP | NIF_ICON | NIF_MESSAGE,
                uCallbackMessage: WM_NOTIF_CALLBACK,
                hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
                dwInfoFlags: NIIF_INFO,
                ..Default::default()
            };
            write_utf16_fixed(&mut nid.szTip, &tip);
            write_utf16_fixed(&mut nid.szInfoTitle, &title);
            write_utf16_fixed(&mut nid.szInfo, &msg);
            if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                let _ = SetTimer(Some(hwnd), NOTIF_TIMER_ID, 15_000, None);
                let mut win_msg = MSG::default();
                while GetMessageW(&mut win_msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&win_msg);
                    DispatchMessageW(&win_msg);
                }
                let _ = KillTimer(Some(hwnd), NOTIF_TIMER_ID);
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            let _ = DestroyWindow(hwnd);
        });
    }
    #[cfg(not(target_os = "windows"))]
    let _ = click_tx;
    #[cfg(target_os = "macos")]
    {
        let title = if app_name.is_empty() {
            "wlcast"
        } else {
            app_name
        };
        let _ = std::process::Command::new("osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display notification (item 1 of argv) with title (item 2 of argv) subtitle (item 3 of argv)",
                "-e",
                "end run",
                "--",
                body,
                title,
                summary,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let title = if app_name.is_empty() {
            summary.to_string()
        } else {
            format!("{app_name}: {summary}")
        };
        let _ = std::process::Command::new("notify-send")
            .args(["--", &title, body])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (app_name, summary, body);
    }
}

#[inline]
fn is_transient_kind(kind: WindowKind) -> bool {
    matches!(kind, WindowKind::Popup | WindowKind::Menu | WindowKind::Tooltip)
}

#[inline]
fn remote_scale_of(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.max(0.25)
    } else {
        1.0
    }
}

/// Returns true when the remote window is rendered at 1x (e.g. standard X11 apps) and should be
/// mapped 1:1 to local physical pixels rather than DPI-upscaled on HiDPI displays.
#[inline]
fn is_native_pixel_mode(remote_scale: f32) -> bool {
    (remote_scale_of(remote_scale) - 1.0).abs() <= 0.05
}

/// Effective remote scale passed to the renderer so 1x windows draw 1:1 to local physical pixels.
#[inline]
fn effective_remote_scale(remote_scale: f32, local_scale: f32) -> f32 {
    if is_native_pixel_mode(remote_scale) {
        remote_scale_of(local_scale)
    } else {
        remote_scale_of(remote_scale)
    }
}

/// Convert remote window buffer dimensions `(w, h)` and `scale` into logical points.
fn meta_logical_size(w: u16, h: u16, scale: f32) -> (u32, u32) {
    let rs = remote_scale_of(scale) as f64;
    let lw = ((w as f64) / rs).round().max(1.0) as u32;
    let lh = ((h as f64) / rs).round().max(1.0) as u32;
    (lw, lh)
}

/// Compute the maximum logical size a toplevel window can grow to without exceeding the atlas.
fn atlas_max_logical_size(atlas_w: u16, atlas_h: u16, remote_scale: f32) -> (f64, f64) {
    let rs = remote_scale_of(remote_scale) as f64;
    (
        ((atlas_w as f64) / rs).floor().max(1.0),
        ((atlas_h as f64) / rs).floor().max(1.0),
    )
}

/// Map protocol `CursorShape` to winit `CursorIcon`.
fn cursor_shape_to_winit(shape: CursorShape) -> CursorIcon {
    match shape {
        CursorShape::Default => CursorIcon::Default,
        CursorShape::ContextMenu => CursorIcon::ContextMenu,
        CursorShape::Help => CursorIcon::Help,
        CursorShape::Pointer => CursorIcon::Pointer,
        CursorShape::Progress => CursorIcon::Progress,
        CursorShape::Wait => CursorIcon::Wait,
        CursorShape::Cell => CursorIcon::Cell,
        CursorShape::Crosshair => CursorIcon::Crosshair,
        CursorShape::Text => CursorIcon::Text,
        CursorShape::VerticalText => CursorIcon::VerticalText,
        CursorShape::Alias => CursorIcon::Alias,
        CursorShape::Copy => CursorIcon::Copy,
        CursorShape::Move => CursorIcon::Move,
        CursorShape::NoDrop => CursorIcon::NoDrop,
        CursorShape::NotAllowed => CursorIcon::NotAllowed,
        CursorShape::Grab => CursorIcon::Grab,
        CursorShape::Grabbing => CursorIcon::Grabbing,
        CursorShape::EResize => CursorIcon::EResize,
        CursorShape::NResize => CursorIcon::NResize,
        CursorShape::NeResize => CursorIcon::NeResize,
        CursorShape::NwResize => CursorIcon::NwResize,
        CursorShape::SResize => CursorIcon::SResize,
        CursorShape::SeResize => CursorIcon::SeResize,
        CursorShape::SwResize => CursorIcon::SwResize,
        CursorShape::WResize => CursorIcon::WResize,
        CursorShape::EwResize => CursorIcon::EwResize,
        CursorShape::NsResize => CursorIcon::NsResize,
        CursorShape::NeswResize => CursorIcon::NeswResize,
        CursorShape::NwseResize => CursorIcon::NwseResize,
        CursorShape::ColResize => CursorIcon::ColResize,
        CursorShape::RowResize => CursorIcon::RowResize,
        CursorShape::AllScroll => CursorIcon::AllScroll,
        CursorShape::ZoomIn => CursorIcon::ZoomIn,
        CursorShape::ZoomOut => CursorIcon::ZoomOut,
    }
}

/// Map EWMH `_NET_WM_MOVERESIZE` direction (0..=7) to winit `ResizeDirection`.
fn ewmh_resize_direction(direction: u8) -> Option<ResizeDirection> {
    match direction {
        0 => Some(ResizeDirection::NorthWest),
        1 => Some(ResizeDirection::North),
        2 => Some(ResizeDirection::NorthEast),
        3 => Some(ResizeDirection::East),
        4 => Some(ResizeDirection::SouthEast),
        5 => Some(ResizeDirection::South),
        6 => Some(ResizeDirection::SouthWest),
        7 => Some(ResizeDirection::West),
        _ => None,
    }
}

/// Returns true when a hidden window should automatically pop back into view on activation.
/// When "Hide All" mode is active, automatic unhide is suppressed until the user explicitly shows windows.
#[inline]
fn should_auto_unhide(hide_all_active: bool, is_hidden: bool) -> bool {
    is_hidden && !hide_all_active
}

/// Group running toplevel remote windows by `app_id` (or fallback window title) for the tray menu.
#[allow(dead_code)]
fn group_running_apps(
    meta_by_remote: &HashMap<u32, WindowMeta>,
    hidden_windows: &HashSet<u32>,
) -> Vec<RunningAppGroup> {
    let mut by_key: std::collections::BTreeMap<String, (String, Vec<u32>)> =
        std::collections::BTreeMap::new();
    for meta in meta_by_remote.values() {
        if is_transient_kind(meta.kind) {
            continue;
        }
        let raw_label = if !meta.app_id.trim().is_empty() {
            meta.app_id.trim().to_string()
        } else if !meta.title.trim().is_empty() {
            meta.title.trim().to_string()
        } else {
            format!("Window 0x{:x}", meta.win_id)
        };
        let key = raw_label.to_ascii_lowercase();
        let entry = by_key.entry(key).or_insert_with(|| (raw_label, Vec::new()));
        entry.1.push(meta.win_id);
    }
    by_key
        .into_values()
        .map(|(label, mut win_ids)| {
            win_ids.sort_unstable();
            let any_visible = win_ids.iter().any(|id| !hidden_windows.contains(id));
            RunningAppGroup {
                label,
                win_ids,
                any_visible,
            }
        })
        .collect()
}

/// Validate that a URL uses `http://` or `https://` and contains no control characters.
fn is_valid_http_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 {
        return false;
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && extract_url_host(trimmed).is_some()
}

/// Extract lowercase hostname (without port or IPv6 brackets) from an `http://` or `https://` URL.
fn extract_url_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let rest = if let Some(r) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    {
        r
    } else {
        let idx = trimmed.find("://")?;
        let scheme = &trimmed[..idx];
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        &trimmed[idx + 3..]
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Returns true when a URL should be opened inside the remote host instead of the local browser.
fn should_open_remotely(url: &str, remote_domains: &[String]) -> bool {
    let Some(host) = extract_url_host(url) else {
        return true;
    };
    if host == "localhost"
        || host.ends_with(".localhost")
        || host == "127.0.0.1"
        || host.starts_with("127.")
        || host == "::1"
        || host == "0.0.0.0"
    {
        return true;
    }
    for raw_rule in remote_domains {
        let rule = raw_rule.trim().trim_end_matches('.').to_ascii_lowercase();
        if rule.is_empty() {
            continue;
        }
        if let Some(suffix) = rule.strip_prefix("*.") {
            if !suffix.is_empty()
                && (host == suffix || host.ends_with(&format!(".{suffix}")))
            {
                return true;
            }
        } else if let Some(suffix) = rule.strip_prefix('.') {
            if !suffix.is_empty() && host.ends_with(&format!(".{suffix}")) {
                return true;
            }
        } else if host == rule {
            return true;
        }
    }
    false
}

/// Open an `http://` or `https://` URL in the local operating system's default browser.
fn open_url_locally(url: &str) -> Result<(), String> {
    if !is_valid_http_url(url) {
        return Err("invalid http/https url".into());
    }
    #[cfg(target_os = "windows")]
    {
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        let res = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(wide.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        if (res.0 as isize) <= 32 {
            return Err(format!("ShellExecuteW failed with code {}", res.0 as isize));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("open failed: {e}"))
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("xdg-open failed: {e}"))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = url;
        Err("unsupported platform".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ewmh_resize_direction_maps_all_eight_edges() {
        assert_eq!(ewmh_resize_direction(0), Some(ResizeDirection::NorthWest));
        assert_eq!(ewmh_resize_direction(3), Some(ResizeDirection::East));
        assert_eq!(ewmh_resize_direction(4), Some(ResizeDirection::SouthEast));
        assert_eq!(ewmh_resize_direction(7), Some(ResizeDirection::West));
        assert_eq!(cursor_shape_to_winit(CursorShape::Pointer), CursorIcon::Pointer);
        assert_eq!(cursor_shape_to_winit(CursorShape::Text), CursorIcon::Text);
        assert_eq!(cursor_shape_to_winit(CursorShape::EwResize), CursorIcon::EwResize);
        assert_eq!(ewmh_resize_direction(8), None);
    }

    #[test]
    fn meta_logical_size_divides_hidpi_buffer_dimensions() {
        assert_eq!(meta_logical_size(800, 600, 1.0), (800, 600));
        assert_eq!(meta_logical_size(1600, 1200, 2.0), (800, 600));
        assert_eq!(meta_logical_size(1200, 900, 1.5), (800, 600));
        assert_eq!(meta_logical_size(0, 0, f32::NAN), (1, 1));
    }

    #[test]
    fn atlas_max_logical_size_accounts_for_remote_scale() {
        assert_eq!(atlas_max_logical_size(1920, 1080, 1.0), (1920.0, 1080.0));
        assert_eq!(atlas_max_logical_size(1920, 1080, 2.0), (960.0, 540.0));
        assert_eq!(atlas_max_logical_size(1920, 1080, 1.5), (1280.0, 720.0));
    }

    #[test]
    fn native_pixel_mode_maps_1x_windows_one_to_one_on_hidpi_monitors() {
        assert!(is_native_pixel_mode(1.0));
        assert!(is_native_pixel_mode(f32::NAN));
        assert!(!is_native_pixel_mode(0.5));
        assert!(!is_native_pixel_mode(0.75));
        assert!(!is_native_pixel_mode(1.5));
        assert!(!is_native_pixel_mode(2.0));
        assert_eq!(effective_remote_scale(1.0, 1.5), 1.5);
        assert_eq!(effective_remote_scale(1.0, 2.0), 2.0);
        assert_eq!(effective_remote_scale(0.5, 1.5), 0.5);
        assert_eq!(effective_remote_scale(1.5, 1.5), 1.5);
        assert_eq!(effective_remote_scale(2.0, 1.5), 2.0);
    }

    #[test]
    fn empty_exit_deadline_requires_seen_surface_and_no_windows_or_tray() {
        let now = Instant::now();
        // Before any window or tray icon arrives, never schedule exit.
        assert_eq!(
            next_empty_exit_deadline(None, now, false, false, false, false),
            None
        );
        // While disconnected (reconnecting), never schedule exit.
        assert_eq!(
            next_empty_exit_deadline(None, now, true, true, false, false),
            None
        );
        // Active tray icon (e.g. minimized to systray) keeps client alive.
        assert_eq!(
            next_empty_exit_deadline(None, now, false, true, false, true),
            None
        );
        // Active window keeps client alive.
        assert_eq!(
            next_empty_exit_deadline(None, now, false, true, true, false),
            None
        );
        // 0 windows + 0 tray after having seen a surface schedules debounced exit.
        let deadline = next_empty_exit_deadline(None, now, false, true, false, false)
            .expect("should schedule debounced exit");
        assert_eq!(deadline, now + EMPTY_EXIT_DEBOUNCE);
        // Repeated checks preserve the original deadline instead of resetting it.
        assert_eq!(
            next_empty_exit_deadline(
                Some(deadline),
                now + Duration::from_millis(500),
                false,
                true,
                false,
                false
            ),
            Some(deadline)
        );
        // A new window or tray icon cancels the pending exit.
        assert_eq!(
            next_empty_exit_deadline(Some(deadline), now, false, true, true, false),
            None
        );
        assert_eq!(
            next_empty_exit_deadline(Some(deadline), now, false, true, false, true),
            None
        );
    }

    #[test]
    fn auto_unhide_triggers_when_hidden_unless_hide_all_active() {
        assert!(should_auto_unhide(false, true));
        assert!(!should_auto_unhide(false, false));
        assert!(!should_auto_unhide(true, true));
        assert!(!should_auto_unhide(true, false));
    }

    #[test]
    fn group_running_apps_groups_toplevels_and_ignores_transients() {
        let mut metas = HashMap::new();
        metas.insert(
            10,
            WindowMeta {
                win_id: 10,
                parent_id: None,
                kind: WindowKind::Toplevel,
                title: "WeChat".into(),
                app_id: "wechat".into(),
                w: 900,
                h: 600,
                rel_x: 0,
                rel_y: 0,
                scale: 1.0,
                decorated: true,
                accept_focus: true,
                input_region: None,
            },
        );
        metas.insert(
            11,
            WindowMeta {
                win_id: 11,
                parent_id: Some(10),
                kind: WindowKind::Popup,
                title: "Menu".into(),
                app_id: "wechat".into(),
                w: 150,
                h: 200,
                rel_x: 10,
                rel_y: 10,
                scale: 1.0,
                decorated: false,
                accept_focus: false,
                input_region: None,
            },
        );
        metas.insert(
            12,
            WindowMeta {
                win_id: 12,
                parent_id: None,
                kind: WindowKind::Toplevel,
                title: "Photo Viewer".into(),
                app_id: "WeChat".into(),
                w: 800,
                h: 600,
                rel_x: 0,
                rel_y: 0,
                scale: 1.0,
                decorated: true,
                accept_focus: true,
                input_region: None,
            },
        );
        metas.insert(
            20,
            WindowMeta {
                win_id: 20,
                parent_id: None,
                kind: WindowKind::Toplevel,
                title: "Chromium".into(),
                app_id: "chromium".into(),
                w: 1200,
                h: 800,
                rel_x: 0,
                rel_y: 0,
                scale: 1.0,
                decorated: true,
                accept_focus: true,
                input_region: None,
            },
        );

        let mut hidden = HashSet::new();
        hidden.insert(20);

        let groups = group_running_apps(&metas, &hidden);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].label.to_ascii_lowercase(), "chromium");
        assert_eq!(groups[0].win_ids, vec![20]);
        assert!(!groups[0].any_visible);
        assert_eq!(groups[1].label.to_ascii_lowercase(), "wechat");
        assert_eq!(groups[1].win_ids, vec![10, 12]);
        assert!(groups[1].any_visible);
    }

    #[test]
    fn client_url_routing_matches_loopback_and_domains() {
        let rules = vec!["*.corp.internal".to_string(), "sso.example.org".to_string()];
        assert!(is_valid_http_url("https://github.com/stkevintan/seam"));
        assert!(!is_valid_http_url("file:///etc/passwd"));
        assert!(!is_valid_http_url("https://evil.com/\nfoo"));
        assert!(should_open_remotely("http://127.0.0.1:8080/cb", &rules));
        assert!(should_open_remotely("http://localhost:3000", &rules));
        assert!(should_open_remotely("https://git.corp.internal/pr", &rules));
        assert!(should_open_remotely("https://sso.example.org/login", &rules));
        assert!(!should_open_remotely("https://github.com/stkevintan/seam", &rules));
    }

    #[test]
    fn centered_toplevel_position_centers_and_cascades_within_monitor() {
        // First window on a 2560x1440 monitor at (0, 0) with 1.5x scale: centered.
        assert_eq!(
            compute_centered_toplevel_position(0, 0, 2560, 1440, 630, 855, 1.5, 0),
            (965, 292)
        );
        // Second window cascades by 32 * 1.5 = 48 px.
        assert_eq!(
            compute_centered_toplevel_position(0, 0, 2560, 1440, 630, 855, 1.5, 1),
            (1013, 340)
        );
        // Secondary monitor with non-zero origin and window larger than monitor clamps to origin.
        assert_eq!(
            compute_centered_toplevel_position(1920, 100, 800, 600, 1000, 700, 1.0, 2),
            (1920, 100)
        );
    }

    #[test]
    fn write_utf16_fixed_truncates_safely_without_splitting_surrogates() {
        let mut buf = [0u16; 4];
        // "A😀B" -> 'A' (1 unit) + '😀' (2 units) = 3 units + NUL fits in 4.
        write_utf16_fixed(&mut buf, "A😀B");
        assert_eq!(buf[3], 0);
        assert_eq!(String::from_utf16(&buf[..3]).unwrap(), "A😀");

        // "AB😀" -> 'A' + 'B' = 2 units; '😀' needs 2 units which would leave no room for NUL.
        write_utf16_fixed(&mut buf, "AB😀");
        assert_eq!(buf[2], 0);
        assert_eq!(buf[3], 0);
        assert_eq!(String::from_utf16(&buf[..2]).unwrap(), "AB");
    }

    fn test_meta(win_id: u32, title: &str, app_id: &str) -> WindowMeta {
        WindowMeta {
            win_id,
            kind: WindowKind::Toplevel,
            parent_id: None,
            rel_x: 0,
            rel_y: 0,
            w: 800,
            h: 600,
            scale: 1.0,
            title: title.into(),
            app_id: app_id.into(),
            accept_focus: true,
            input_region: None,
            decorated: true,
        }
    }

    #[test]
    fn tray_restore_scopes_to_clicked_app_in_multi_app_session() {
        let mut metas = HashMap::new();
        metas.insert(1, test_meta(1, "微信", "wechat"));
        metas.insert(2, test_meta(2, "Firefox", "firefox"));
        let hidden = HashSet::from([1, 2]);
        let minimized = HashSet::new();

        // Clicking WeChat tray restores only WeChat (win 1), leaving Firefox (win 2) hidden.
        assert_eq!(
            tray_restore_target_wins(
                ":1.42/StatusNotifierItem",
                Some(("WeChat", "微信")),
                &metas,
                &hidden,
                &minimized,
                2,
            ),
            vec![1]
        );

        // When App A (WeChat) is closed-to-tray (no local window), clicking WeChat tray
        // must NOT restore unrelated App B (Firefox).
        metas.remove(&1);
        let hidden_only_b = HashSet::from([2]);
        assert_eq!(
            tray_restore_target_wins(
                ":1.42/StatusNotifierItem",
                Some(("WeChat", "微信")),
                &metas,
                &hidden_only_b,
                &minimized,
                2,
            ),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn tray_restore_falls_back_in_single_app_session_with_mismatched_label() {
        let mut metas = HashMap::new();
        metas.insert(10, test_meta(10, "Main Window", "custom-app"));
        let hidden = HashSet::new();
        let minimized = HashSet::from([10]);

        // Single tray + single app group falls back even when tray label does not match window metadata.
        assert_eq!(
            tray_restore_target_wins(
                ":1.99/StatusNotifierItem",
                Some(("StatusIcon", "")),
                &metas,
                &hidden,
                &minimized,
                1,
            ),
            vec![10]
        );
    }

    #[test]
    fn popup_focus_tracker_handles_focus_out_before_focus_in_and_external_blur() {
        let mut metas = HashMap::new();
        metas.insert(1, test_meta(1, "微信", "wechat"));
        metas.insert(
            2,
            WindowMeta {
                win_id: 2,
                kind: WindowKind::Popup,
                parent_id: Some(1),
                rel_x: 10,
                rel_y: 20,
                w: 256,
                h: 380,
                scale: 1.0,
                title: String::new(),
                app_id: "wayland-popup".into(),
                accept_focus: false,
                input_region: None,
                decorated: false,
            },
        );
        metas.insert(
            3,
            WindowMeta {
                win_id: 3,
                kind: WindowKind::Popup,
                parent_id: Some(2),
                rel_x: 20,
                rel_y: 30,
                w: 200,
                h: 120,
                scale: 1.0,
                title: String::new(),
                app_id: "wayland-popup".into(),
                accept_focus: false,
                input_region: None,
                decorated: false,
            },
        );

        let mut tracker = PopupFocusTracker::default();

        // Realistic winit sequence on macOS/Linux: parent blurs before child popup gains focus.
        assert_eq!(tracker.on_focused(&metas, 1, false), vec![]);
        assert_eq!(tracker.on_focused(&metas, 2, true), vec![]);
        assert_eq!(tracker.flush_pending(), None);

        // Focus moves from popup 2 to nested submenu popup 3 in the same turn.
        assert_eq!(tracker.on_focused(&metas, 2, false), vec![]);
        assert_eq!(tracker.on_focused(&metas, 3, true), vec![]);
        assert_eq!(tracker.flush_pending(), None);

        // User switches to an external app while popup 3 holds focus: parent blur MUST flush.
        assert_eq!(tracker.on_focused(&metas, 3, false), vec![]);
        assert_eq!(tracker.flush_pending(), Some((1, false)));

        // Parent regains focus, then user switches directly to an external app while popups exist.
        assert_eq!(tracker.on_focused(&metas, 1, true), vec![(1, true)]);
        assert_eq!(tracker.on_focused(&metas, 1, false), vec![]);
        assert_eq!(tracker.flush_pending(), Some((1, false)));

        // Focus returns from popup back to parent in the same turn: no spurious blur or re-focus.
        assert_eq!(tracker.on_focused(&metas, 1, true), vec![(1, true)]);
        assert_eq!(tracker.on_focused(&metas, 1, false), vec![]);
        assert_eq!(tracker.on_focused(&metas, 2, true), vec![]);
        assert_eq!(tracker.on_focused(&metas, 2, false), vec![]);
        assert_eq!(tracker.on_focused(&metas, 1, true), vec![]);
        assert_eq!(tracker.flush_pending(), None);

        // Without any child popups open, parent blur forwards immediately.
        metas.remove(&2);
        metas.remove(&3);
        assert_eq!(tracker.on_focused(&metas, 1, false), vec![(1, false)]);
    }
}

/// Adds `WS_EX_NOACTIVATE` to non-focusable transient popups/menus on Windows so
/// clicking inside them delivers pointer input without stealing OS focus from the
/// parent toplevel (which would otherwise emit `Focused(false)` and cause Wayland
/// toolkits like Qt to dismiss the popup before the click is processed).
#[cfg(target_os = "windows")]
fn set_window_no_activate(win: &Window) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_NOACTIVATE,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    if let Ok(handle) = win.window_handle() {
        if let RawWindowHandle::Win32(h) = handle.as_raw() {
            let hwnd = HWND(h.hwnd.get() as *mut core::ffi::c_void);
            unsafe {
                let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let new_style = ex_style | (WS_EX_NOACTIVATE.0 as isize);
                if new_style != ex_style {
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_style);
                }
            }
        }
    }
}

/// Tracks deferred parent blur and popup-held focus across a single `winit` event turn.
///
/// On platforms without `WS_EX_NOACTIVATE` (macOS, Linux X11/Wayland), clicking a child
/// popup dispatches `Focused(false)` on the parent *before* `Focused(true)` on the popup.
/// Deferring the parent's blur until `about_to_wait` lets the same-turn popup `Focused(true)`
/// absorb it, while remembering which parent's blur was suppressed so that switching to an
/// external app later still sends `C2S::WindowFocus { win_id: parent, focused: false }`.
#[derive(Default)]
struct PopupFocusTracker {
    pending_blur: Option<u32>,
    held_focus_parent: Option<(u32, u32)>,
}

impl PopupFocusTracker {
    fn clear(&mut self) {
        self.pending_blur = None;
        self.held_focus_parent = None;
    }

    fn on_window_destroyed(&mut self, win_id: u32) {
        if let Some((popup_id, parent_id)) = self.held_focus_parent {
            if popup_id == win_id {
                self.held_focus_parent = None;
                self.pending_blur = Some(parent_id);
            } else if parent_id == win_id {
                self.held_focus_parent = None;
            }
        }
        if self.pending_blur == Some(win_id) {
            self.pending_blur = None;
        }
    }

    fn flush_pending(&mut self) -> Option<(u32, bool)> {
        self.pending_blur.take().map(|id| (id, false))
    }

    fn on_focused(
        &mut self,
        metas: &HashMap<u32, WindowMeta>,
        remote_id: u32,
        focused: bool,
    ) -> Vec<(u32, bool)> {
        let is_non_focusable_transient = metas
            .get(&remote_id)
            .is_some_and(|m| is_transient_kind(m.kind) && !m.accept_focus);

        if is_non_focusable_transient {
            if focused {
                if let Some(parent_id) = self.pending_blur {
                    if is_descendant_of(metas, remote_id, parent_id) {
                        self.pending_blur = None;
                        self.held_focus_parent = Some((remote_id, parent_id));
                        return Vec::new();
                    }
                }
                if let Some((_, parent_id)) = self.held_focus_parent {
                    if is_descendant_of(metas, remote_id, parent_id) {
                        self.held_focus_parent = Some((remote_id, parent_id));
                    }
                }
            } else if let Some((popup_id, parent_id)) = self.held_focus_parent {
                if popup_id == remote_id {
                    self.held_focus_parent = None;
                    self.pending_blur = Some(parent_id);
                }
            }
            return Vec::new();
        }

        let mut out = Vec::new();
        if focused {
            if self.pending_blur == Some(remote_id) {
                self.pending_blur = None;
                return out;
            }
            if let Some(other) = self.pending_blur.take() {
                out.push((other, false));
            }
            if let Some((_, held_parent)) = self.held_focus_parent.take() {
                if held_parent != remote_id {
                    out.push((held_parent, false));
                } else {
                    return out;
                }
            }
            out.push((remote_id, true));
        } else {
            let has_transient_child = metas.values().any(|m| {
                is_transient_kind(m.kind)
                    && !m.accept_focus
                    && is_descendant_of(metas, m.win_id, remote_id)
            });
            if has_transient_child {
                if let Some(other) = self.pending_blur.replace(remote_id) {
                    if other != remote_id {
                        out.push((other, false));
                    }
                }
            } else {
                if let Some(other) = self.pending_blur.take() {
                    if other != remote_id {
                        out.push((other, false));
                    }
                }
                out.push((remote_id, false));
            }
        }
        out
    }
}

fn is_descendant_of(metas: &HashMap<u32, WindowMeta>, child_id: u32, ancestor_id: u32) -> bool {
    let mut cur = metas.get(&child_id).and_then(|m| m.parent_id);
    for _ in 0..16 {
        match cur {
            Some(pid) if pid == ancestor_id => return true,
            Some(pid) => cur = metas.get(&pid).and_then(|m| m.parent_id),
            None => break,
        }
    }
    false
}

/// Computes which hidden/minimized non-transient local windows should be restored
/// when the user left-clicks `remote_tray_id`.
fn tray_restore_target_wins(
    remote_tray_id: &str,
    tray_label: Option<(&str, &str)>,
    metas: &HashMap<u32, WindowMeta>,
    hidden_windows: &HashSet<u32>,
    minimized_windows: &HashSet<u32>,
    remote_tray_count: usize,
) -> Vec<u32> {
    let mut needles: Vec<String> = Vec::new();
    if let Some((title, tooltip)) = tray_label {
        for raw in [title, tooltip] {
            let s = raw.trim().to_lowercase();
            if !s.is_empty() {
                needles.push(s);
            }
        }
    }
    let id_l = remote_tray_id.trim().to_lowercase();
    if !id_l.is_empty() {
        needles.push(id_l);
    }

    let is_restorable = |wid: u32| hidden_windows.contains(&wid) || minimized_windows.contains(&wid);

    let mut matched: Vec<u32> = metas
        .values()
        .filter(|m| !is_transient_kind(m.kind) && is_restorable(m.win_id))
        .filter(|m| {
            let app = m.app_id.trim().to_lowercase();
            let title = m.title.trim().to_lowercase();
            needles.iter().any(|needle| {
                (!app.is_empty() && (needle.contains(&app) || app.contains(needle)))
                    || (!title.is_empty() && (needle.contains(&title) || title.contains(needle)))
            })
        })
        .map(|m| m.win_id)
        .collect();

    if matched.is_empty()
        && remote_tray_count <= 1
        && group_running_apps(metas, hidden_windows).len() == 1
    {
        matched = metas
            .values()
            .filter(|m| !is_transient_kind(m.kind) && is_restorable(m.win_id))
            .map(|m| m.win_id)
            .collect();
    }

    matched.sort_unstable();
    matched
}

