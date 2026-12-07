use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::gdk::prelude::ToplevelExt;
use gtk::gio;
use gtk::glib;
use gtk::glib::variant::ToVariant;
use gtk4 as gtk;
use libadwaita as adw;

use crate::app_config;
use crate::control_bridge::{BridgeError, ControlCommand, WorkspaceTarget};
use crate::keybind_editor;
use crate::layout_state::{
    self, AppSessionState, LayoutNodeState, LoadedSession, PaneState, WorkspaceState,
};
use crate::pane::{self, PaneCallbacks};
use crate::settings_editor::SidebarMode;
use crate::shortcut_config::{
    self, EditableCapturePolicy, ResolvedShortcutConfig, ShortcutCommand, ShortcutId,
};

const SURFACE_WRITE_RETRY_INTERVAL_MS: u64 = 50;
const SURFACE_WRITE_RETRY_ATTEMPTS: u32 = 40;

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

struct Workspace {
    id: String,
    name: String,
    /// The root widget in the content stack for this workspace.
    root: gtk::Widget,
    /// The sidebar row widget.
    sidebar_row: gtk::ListBoxRow,
    /// Name label in sidebar row.
    name_label: gtk::Label,
    /// Initials shown instead of the row's details in the compact sidebar.
    avatar: gtk::Label,
    /// Favorite star button in sidebar row.
    favorite_button: gtk::Button,
    /// Button and badge for tabs needing attention.
    bell_button: gtk::Button,
    attention_badge: gtk::Label,
    /// Whether this workspace is favorited/pinned to top.
    favorite: bool,
    /// Last known working directory from the terminal (via OSC 7).
    cwd: Rc<RefCell<Option<String>>>,
    /// The folder path this workspace was opened with.
    folder_path: Option<String>,
    /// Path label shown below workspace name in sidebar.
    #[allow(dead_code)]
    path_label: gtk::Label,
}

const WINDOW_CLOSE_BUTTON_CANCEL: i32 = 0;
const WINDOW_CLOSE_BUTTON_CONFIRM: i32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowCloseAction {
    Proceed,
    Confirm,
    Ignore,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WindowCloseState {
    confirmed: bool,
    dialog_open: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TabFocusTarget {
    workspace_id: String,
    pane_id: u32,
    tab_id: String,
}

const TAB_FOCUS_HISTORY_LIMIT: usize = 128;

fn record_tab_focus(history: &mut Vec<TabFocusTarget>, target: TabFocusTarget) -> Option<usize> {
    history.retain(|entry| entry != &target);
    history.push(target);
    if history.len() > TAB_FOCUS_HISTORY_LIMIT {
        history.remove(0);
    }
    history.len().checked_sub(1)
}

fn finish_tab_switch(state: &State) {
    let mut s = state.borrow_mut();
    s.tab_switch_modifiers = None;
    if let Some(target) = s
        .tab_focus_history_index
        .and_then(|index| s.tab_focus_history.get(index).cloned())
    {
        s.tab_focus_history_index = record_tab_focus(&mut s.tab_focus_history, target);
    }
}

impl WindowCloseState {
    fn request(&mut self) -> WindowCloseAction {
        if self.confirmed {
            WindowCloseAction::Proceed
        } else if self.dialog_open {
            WindowCloseAction::Ignore
        } else {
            self.dialog_open = true;
            WindowCloseAction::Confirm
        }
    }

    fn resolve(&mut self, response: i32) -> bool {
        *self = window_close_state_from_response(response);
        self.confirmed
    }
}

fn window_close_state_from_response(response: i32) -> WindowCloseState {
    WindowCloseState {
        confirmed: response == WINDOW_CLOSE_BUTTON_CONFIRM,
        dialog_open: false,
    }
}

pub(crate) struct AppState {
    app: adw::Application,
    app_started_at: i64,
    window: adw::ApplicationWindow,
    top_bar: Option<adw::HeaderBar>,
    top_bar_visible: bool,
    config: Rc<RefCell<app_config::AppConfig>>,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    workspaces: Vec<Workspace>,
    active_idx: usize,
    focused_tab: Option<TabFocusTarget>,
    tab_focus_history: Vec<TabFocusTarget>,
    tab_focus_history_index: Option<usize>,
    tab_switch_modifiers: Option<gtk::gdk::ModifierType>,
    focus_jump_target: Option<TabFocusTarget>,
    unread_until_focus_leaves: Option<TabFocusTarget>,
    shortcuts: Rc<ResolvedShortcutConfig>,
    stack: gtk::Stack,
    sidebar_list: gtk::ListBox,
    sidebar_shell: gtk::Box,
    sidebar_handle: gtk::Box,
    new_ws_btn: gtk::Button,
    sidebar_title: gtk::Box,
    sidebar_mode_btn: gtk::Button,
    sidebar_animation: Option<adw::TimedAnimation>,
    sidebar_animation_epoch: u64,
    sidebar_expanded_width: i32,
    sidebar_compact: bool,
    persistence_suspended: bool,
    save_queued: bool,
    workspace_dragging: Option<String>,
    desktop_notification_routes: HashMap<u32, DesktopNotificationRoute>,
    agent_hooked_tabs: HashSet<String>,
    window_close: WindowCloseState,
    _theme_portal_signal: Option<gio::SignalSubscription>,
    _theme_gnome_settings: Option<gio::Settings>,
    _theme_gnome_signal: Option<glib::SignalHandlerId>,
    _desktop_notification_token_signal: Option<gio::SignalSubscription>,
    _desktop_notification_action_signal: Option<gio::SignalSubscription>,
    _desktop_notification_closed_signal: Option<gio::SignalSubscription>,
}

impl AppState {
    fn active_workspace(&self) -> Option<&Workspace> {
        self.workspaces.get(self.active_idx)
    }

    fn workspace_for_widget(&self, widget: &gtk::Widget) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .find(|workspace| widget == &workspace.root || widget.is_ancestor(&workspace.root))
    }
}

fn workspace_ref(id: &str) -> String {
    format!("workspace:{id}")
}

fn pane_ref(id: u32) -> String {
    format!("pane:{id}")
}

fn surface_ref(id: &str) -> String {
    format!("surface:{id}")
}

fn surface_add_response_payload(
    workspace_id: &str,
    workspace_name: &str,
    surface: pane::SurfaceSummary,
) -> serde_json::Value {
    let surface_id = surface.surface_id;
    serde_json::json!({
        "workspace_id": workspace_id,
        "workspace_ref": workspace_ref(workspace_id),
        "workspace": {
            "id": workspace_id,
            "ref": workspace_ref(workspace_id),
            "workspace_id": workspace_id,
            "workspace_ref": workspace_ref(workspace_id),
            "title": workspace_name,
            "name": workspace_name,
        },
        "title": workspace_name,
        "name": workspace_name,
        "pane_id": surface.pane_id.to_string(),
        "pane_ref": pane_ref(surface.pane_id),
        "surface_id": surface_id.clone(),
        "surface_ref": surface_ref(&surface_id),
        "surface_title": surface.title,
        "surface_type": surface.kind,
        "ok": true,
    })
}

fn terminal_pane_widget_for_tab(root: &gtk::Widget, tab_id: &str) -> Option<gtk::Widget> {
    let pane_id = pane::surface_summaries_for_root(root)
        .into_iter()
        .find(|surface| surface.surface_id.split(':').nth(1) == Some(tab_id))?
        .pane_id;
    pane::pane_widget_for_root(root, pane_id)
}

fn terminal_tab_target(
    state: &State,
    target: &crate::control_bridge::WorkspaceTarget,
    tab_id: &str,
) -> Result<(String, String, gtk::Widget), BridgeError> {
    let app_state = state.borrow();
    let index = workspace_index_for_target(&app_state, target)
        .ok_or_else(|| BridgeError::not_found("workspace not found"))?;
    let workspace = &app_state.workspaces[index];
    let pane_widget = terminal_pane_widget_for_tab(&workspace.root, tab_id)
        .ok_or_else(|| BridgeError::not_found("terminal tab not found"))?;
    Ok((workspace.id.clone(), workspace.name.clone(), pane_widget))
}

fn terminal_tab_surface_error(error: pane::TerminalTabSurfaceError) -> BridgeError {
    match error {
        pane::TerminalTabSurfaceError::PaneNotFound => BridgeError::not_found("pane not found"),
        pane::TerminalTabSurfaceError::TabNotFound => {
            BridgeError::not_found("terminal tab not found")
        }
        pane::TerminalTabSurfaceError::NotTerminal => {
            BridgeError::invalid_params("surface operation requires a terminal tab")
        }
        pane::TerminalTabSurfaceError::SourceNotFound => {
            BridgeError::not_found("source surface was not found in the caller tab")
        }
        pane::TerminalTabSurfaceError::SurfaceNotFound => {
            BridgeError::not_found("target surface was not found in the caller tab")
        }
        pane::TerminalTabSurfaceError::SurfaceNotOwned => {
            BridgeError::conflict("target surface was not created by the caller")
        }
        pane::TerminalTabSurfaceError::CannotCloseSource => {
            BridgeError::invalid_params("cannot close the caller's source surface")
        }
    }
}

/// Writes `text` (then Return when `submit`) and replies with `response`.
/// A surface that was just added realizes within a few frames, so retry
/// briefly before reporting that it is not ready.
fn write_when_ready(
    handle: crate::terminal::TerminalHandle,
    text: String,
    submit: bool,
    response: serde_json::Value,
    reply: std::sync::mpsc::Sender<Result<serde_json::Value, BridgeError>>,
) {
    let write = move || handle.send_text(&text) && (!submit || handle.send_key("Return"));
    if write() {
        let _ = reply.send(Ok(response));
        return;
    }
    let mut attempts = 0;
    glib::timeout_add_local(
        std::time::Duration::from_millis(SURFACE_WRITE_RETRY_INTERVAL_MS),
        move || {
            attempts += 1;
            if write() {
                let _ = reply.send(Ok(response.clone()));
            } else if attempts >= SURFACE_WRITE_RETRY_ATTEMPTS {
                let _ = reply.send(Err(BridgeError::conflict(
                    "target surface is not ready for input; it starts once its tab is shown",
                )));
            } else {
                return glib::ControlFlow::Continue;
            }
            glib::ControlFlow::Break
        },
    );
}

fn normalize_workspace_handle(raw: &str) -> &str {
    raw.trim()
        .strip_prefix("workspace:")
        .unwrap_or_else(|| raw.trim())
}

fn normalize_pane_handle(raw: &str) -> &str {
    raw.trim()
        .strip_prefix("pane:")
        .unwrap_or_else(|| raw.trim())
}

fn parse_pane_handle(raw: &str) -> Option<u32> {
    normalize_pane_handle(raw).parse::<u32>().ok()
}

/// The terminal surface a control request targets, with its ids for the reply.
fn resolve_surface(
    state: &Rc<RefCell<AppState>>,
    target: &WorkspaceTarget,
    surface_hint: Option<&str>,
) -> Result<(serde_json::Value, crate::terminal::TerminalHandle), crate::control_bridge::BridgeError>
{
    let app_state = state.borrow();
    let workspace = workspace_index_for_target(&app_state, target)
        .map(|index| &app_state.workspaces[index])
        .ok_or_else(|| crate::control_bridge::BridgeError::not_found("workspace not found"))?;
    let (surface_id, handle) = pane::terminal_handle_for_root(&workspace.root, surface_hint)
        .ok_or_else(|| {
            crate::control_bridge::BridgeError::not_found("terminal surface not found")
        })?;
    let payload = serde_json::json!({
        "workspace_id": workspace.id.as_str(),
        "workspace_ref": workspace_ref(&workspace.id),
        "surface_id": surface_id.as_str(),
        "surface_ref": surface_ref(&surface_id),
    });
    Ok((payload, handle))
}

fn workspace_index_for_target(state: &AppState, target: &WorkspaceTarget) -> Option<usize> {
    match target {
        WorkspaceTarget::Active => (!state.workspaces.is_empty()).then_some(state.active_idx),
        WorkspaceTarget::Handle(handle) => {
            let normalized = normalize_workspace_handle(handle);
            state
                .workspaces
                .iter()
                .position(|workspace| workspace.id == normalized)
        }
        WorkspaceTarget::Name(name) => state
            .workspaces
            .iter()
            .position(|workspace| workspace.name == *name),
        WorkspaceTarget::Index(index) => (*index < state.workspaces.len()).then_some(*index),
    }
}

fn workspace_row(index: usize, selected_idx: usize, workspace: &Workspace) -> serde_json::Value {
    let cwd = workspace.cwd.borrow().clone().unwrap_or_default();
    serde_json::json!({
        "index": index,
        "id": workspace.id.as_str(),
        "ref": workspace_ref(&workspace.id),
        "workspace_id": workspace.id.as_str(),
        "workspace_ref": workspace_ref(&workspace.id),
        "title": workspace.name.as_str(),
        "name": workspace.name.as_str(),
        "selected": index == selected_idx,
        "focused": index == selected_idx,
        "cwd": cwd,
    })
}

fn workspace_payload(state: &AppState, index: usize) -> Option<serde_json::Value> {
    let workspace = state.workspaces.get(index)?;
    Some(serde_json::json!({
        "workspace_id": workspace.id.as_str(),
        "workspace_ref": workspace_ref(&workspace.id),
        "workspace": workspace_row(index, state.active_idx, workspace),
        "title": workspace.name.as_str(),
        "name": workspace.name.as_str(),
    }))
}

fn focused_surface_payload(state: &State) -> Option<serde_json::Value> {
    let (workspace_id, workspace_name, pane_widget) = {
        let app_state = state.borrow();
        let workspace = app_state.active_workspace()?;
        let pane_widget = find_focused_pane(state).map(|(_, pane_widget)| pane_widget)?;
        (workspace.id.clone(), workspace.name.clone(), pane_widget)
    };
    let surface = pane::active_surface_summary(&pane_widget)?;
    let mut payload = serde_json::Map::new();
    payload.insert(
        "workspace_id".to_string(),
        serde_json::Value::String(workspace_id.clone()),
    );
    payload.insert(
        "workspace_ref".to_string(),
        serde_json::Value::String(workspace_ref(&workspace_id)),
    );
    payload.insert(
        "title".to_string(),
        serde_json::Value::String(workspace_name.clone()),
    );
    payload.insert(
        "name".to_string(),
        serde_json::Value::String(workspace_name),
    );
    payload.insert(
        "pane_id".to_string(),
        serde_json::Value::String(surface.pane_id.to_string()),
    );
    payload.insert(
        "pane_ref".to_string(),
        serde_json::Value::String(pane_ref(surface.pane_id)),
    );
    payload.insert(
        "surface_id".to_string(),
        serde_json::Value::String(surface.surface_id.clone()),
    );
    payload.insert(
        "surface_ref".to_string(),
        serde_json::Value::String(surface_ref(&surface.surface_id)),
    );
    if !surface.title.is_empty() {
        payload.insert(
            "surface_title".to_string(),
            serde_json::Value::String(surface.title),
        );
    }
    payload.insert(
        "surface_type".to_string(),
        serde_json::Value::String(surface.kind),
    );
    if let Some(cwd) = surface.cwd.filter(|cwd| !cwd.is_empty()) {
        payload.insert("cwd".to_string(), serde_json::Value::String(cwd));
    }
    Some(serde_json::Value::Object(payload))
}

fn focused_ids_for_workspace(state: &State, workspace_id: &str) -> (Option<u32>, Option<String>) {
    let is_active = {
        let app_state = state.borrow();
        app_state
            .active_workspace()
            .map(|workspace| workspace.id == workspace_id)
            .unwrap_or(false)
    };
    if !is_active {
        return (None, None);
    }

    let Some((_focused_workspace_id, pane_widget)) = find_focused_pane(state) else {
        return (None, None);
    };
    let Some(surface) = pane::active_surface_summary(&pane_widget) else {
        return (None, None);
    };
    (Some(surface.pane_id), Some(surface.surface_id))
}

fn pane_list_payload(state: &State, workspace: &Workspace) -> serde_json::Value {
    let (focused_pane_id, _) = focused_ids_for_workspace(state, &workspace.id);
    let panes = pane::pane_summaries_for_root(&workspace.root)
        .into_iter()
        .enumerate()
        .map(|(index, pane)| {
            let mut row = serde_json::Map::new();
            row.insert(
                "pane_id".to_string(),
                serde_json::Value::String(pane.pane_id.to_string()),
            );
            row.insert(
                "pane_ref".to_string(),
                serde_json::Value::String(pane_ref(pane.pane_id)),
            );
            row.insert("index".to_string(), serde_json::json!(index));
            row.insert(
                "surface_count".to_string(),
                serde_json::json!(pane.surface_count),
            );
            let focused = focused_pane_id == Some(pane.pane_id);
            row.insert("focused".to_string(), serde_json::Value::Bool(focused));
            row.insert("selected".to_string(), serde_json::Value::Bool(focused));
            if let Some(surface_id) = pane.active_surface_id {
                row.insert(
                    "surface_id".to_string(),
                    serde_json::Value::String(surface_id.clone()),
                );
                row.insert(
                    "surface_ref".to_string(),
                    serde_json::Value::String(surface_ref(&surface_id)),
                );
            }
            serde_json::Value::Object(row)
        })
        .collect::<Vec<_>>();
    serde_json::json!({ "panes": panes })
}

fn surface_list_payload(
    state: &State,
    workspace: &Workspace,
    pane_filter: Option<u32>,
) -> serde_json::Value {
    let (_, focused_surface_id) = focused_ids_for_workspace(state, &workspace.id);
    let surfaces = pane::surface_summaries_for_root(&workspace.root)
        .into_iter()
        .filter(|surface| pane_filter.is_none_or(|pane_id| surface.pane_id == pane_id))
        .enumerate()
        .map(|(index, surface)| {
            let mut row = serde_json::Map::new();
            row.insert(
                "surface_id".to_string(),
                serde_json::Value::String(surface.surface_id.clone()),
            );
            row.insert(
                "surface_ref".to_string(),
                serde_json::Value::String(surface_ref(&surface.surface_id)),
            );
            row.insert(
                "pane_id".to_string(),
                serde_json::Value::String(surface.pane_id.to_string()),
            );
            row.insert(
                "pane_ref".to_string(),
                serde_json::Value::String(pane_ref(surface.pane_id)),
            );
            row.insert("index".to_string(), serde_json::json!(index));
            row.insert(
                "title".to_string(),
                serde_json::Value::String(surface.title.clone()),
            );
            row.insert(
                "type".to_string(),
                serde_json::Value::String(surface.kind.clone()),
            );
            row.insert(
                "selected".to_string(),
                serde_json::Value::Bool(surface.selected),
            );
            row.insert(
                "focused".to_string(),
                serde_json::Value::Bool(
                    focused_surface_id.as_deref() == Some(surface.surface_id.as_str()),
                ),
            );
            if let Some(cwd) = surface.cwd.filter(|cwd| !cwd.is_empty()) {
                row.insert("cwd".to_string(), serde_json::Value::String(cwd));
            }
            serde_json::Value::Object(row)
        })
        .collect::<Vec<_>>();
    serde_json::json!({ "surfaces": surfaces })
}

fn surface_health_row(
    state: &State,
    workspace: &Workspace,
    index: usize,
    surface: pane::SurfaceSummary,
) -> serde_json::Value {
    let (_, focused_surface_id) = focused_ids_for_workspace(state, &workspace.id);
    let mut row = serde_json::Map::new();
    row.insert("index".to_string(), serde_json::json!(index));
    row.insert(
        "id".to_string(),
        serde_json::Value::String(surface.surface_id.clone()),
    );
    row.insert(
        "ref".to_string(),
        serde_json::Value::String(surface_ref(&surface.surface_id)),
    );
    row.insert(
        "surface_id".to_string(),
        serde_json::Value::String(surface.surface_id.clone()),
    );
    row.insert(
        "surface_ref".to_string(),
        serde_json::Value::String(surface_ref(&surface.surface_id)),
    );
    row.insert(
        "pane_id".to_string(),
        serde_json::Value::String(surface.pane_id.to_string()),
    );
    row.insert(
        "pane_ref".to_string(),
        serde_json::Value::String(pane_ref(surface.pane_id)),
    );
    row.insert(
        "type".to_string(),
        serde_json::Value::String(surface.kind.clone()),
    );
    let focused = focused_surface_id.as_deref() == Some(surface.surface_id.as_str());
    row.insert("focused".to_string(), serde_json::Value::Bool(focused));
    row.insert(
        "selected".to_string(),
        serde_json::Value::Bool(surface.selected),
    );
    row.insert("in_window".to_string(), serde_json::Value::Bool(true));
    row.insert("hidden".to_string(), serde_json::Value::Bool(false));

    if surface.kind == "terminal" {
        if let Some((_surface_id, handle)) =
            pane::terminal_handle_for_root(&workspace.root, Some(&surface.surface_id))
        {
            let health = handle.health();
            row.insert(
                "healthy".to_string(),
                serde_json::Value::Bool(health.realized && !health.process_exited),
            );
            row.insert(
                "realized".to_string(),
                serde_json::Value::Bool(health.realized),
            );
            row.insert(
                "process_exited".to_string(),
                serde_json::Value::Bool(health.process_exited),
            );
            row.insert("columns".to_string(), serde_json::json!(health.columns));
            row.insert("rows".to_string(), serde_json::json!(health.rows));
            row.insert("width_px".to_string(), serde_json::json!(health.width_px));
            row.insert("height_px".to_string(), serde_json::json!(health.height_px));
        } else {
            row.insert("healthy".to_string(), serde_json::Value::Bool(false));
            row.insert("realized".to_string(), serde_json::Value::Bool(false));
            row.insert("process_exited".to_string(), serde_json::Value::Bool(false));
        }
    } else {
        row.insert("healthy".to_string(), serde_json::Value::Bool(true));
        row.insert("realized".to_string(), serde_json::Value::Bool(true));
        row.insert("process_exited".to_string(), serde_json::Value::Bool(false));
    }

    serde_json::Value::Object(row)
}

fn surface_health_payload(
    state: &State,
    workspace: &Workspace,
    surface_hint: Option<&str>,
) -> Result<serde_json::Value, BridgeError> {
    let requested =
        surface_hint.map(|raw| raw.trim().strip_prefix("surface:").unwrap_or(raw.trim()));
    let surfaces = pane::surface_summaries_for_root(&workspace.root)
        .into_iter()
        .filter(|surface| {
            requested.is_none_or(|requested| {
                surface.surface_id == requested
                    || surface
                        .surface_id
                        .strip_prefix(requested)
                        .is_some_and(|suffix| suffix.starts_with(':'))
            })
        })
        .enumerate()
        .map(|(index, surface)| surface_health_row(state, workspace, index, surface))
        .collect::<Vec<_>>();

    if surface_hint.is_some() && surfaces.is_empty() {
        return Err(BridgeError::not_found("surface not found"));
    }

    Ok(serde_json::json!({ "surfaces": surfaces }))
}

#[derive(Clone)]
struct WorkspaceSeedSource {
    workspace_cwd: Option<String>,
    workspace_folder_path: Option<String>,
}

#[derive(Clone)]
struct TabDragWorkspaceSeed {
    name: String,
    cwd: Option<String>,
    folder_path: Option<String>,
}

pub(crate) type State = Rc<RefCell<AppState>>;
thread_local! {
    static CONTROL_STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}
const SPLIT_RATIO_STATE_KEY: &str = "ghostdeck-split-ratio-state";
const PORTAL_DESKTOP_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SETTINGS_INTERFACE: &str = "org.freedesktop.portal.Settings";
const PORTAL_APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
const PORTAL_COLOR_SCHEME_KEY: &str = "color-scheme";
const FREEDESKTOP_NOTIFICATIONS_SERVICE: &str = "org.freedesktop.Notifications";
const FREEDESKTOP_NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const FREEDESKTOP_NOTIFICATIONS_INTERFACE: &str = "org.freedesktop.Notifications";
const GNOME_INTERFACE_SCHEMA: &str = "org.gnome.desktop.interface";
const GNOME_COLOR_SCHEME_KEY: &str = "color-scheme";
const DESKTOP_NOTIFICATION_DBUS_TIMEOUT_MS: i32 = 1_000;
const DESKTOP_NOTIFICATION_EXPIRE_TIMEOUT_MS: i32 = 10_000;
/// Title Claude Code gives its built-in notifications, which carry fixed text.
const CLAUDE_BUILTIN_NOTIFICATION_TITLE: &str = "Claude Code";
const PORTAL_THEME_READ_TIMEOUT_MS: i32 = 500;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PortalColorSchemePreference {
    #[default]
    Unknown,
    Default,
    Dark,
    Light,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DesktopNotificationTarget {
    workspace_id: String,
    pane_id: Option<u32>,
    tab_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DesktopNotificationRoute {
    target: DesktopNotificationTarget,
    activation_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DesktopNotificationRequest {
    summary: String,
    body: String,
    sound: app_config::NotificationSound,
    target: DesktopNotificationTarget,
}

impl PortalColorSchemePreference {
    fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Default),
            1 => Some(Self::Dark),
            2 => Some(Self::Light),
            _ => None,
        }
    }

    fn resolved(self, gnome_prefers_dark: Option<bool>) -> Option<bool> {
        match self {
            Self::Dark => Some(true),
            Self::Light => Some(false),
            Self::Default | Self::Unknown => gnome_prefers_dark,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SessionSaveRequest {
    Ignore,
    RetryOnIdle,
    FlushOnIdle,
}

trait SessionSaveAccess {
    fn persistence_suspended(&self) -> bool;
    fn save_queued(&self) -> bool;
    fn set_save_queued(&mut self, queued: bool);
}

impl SessionSaveAccess for AppState {
    fn persistence_suspended(&self) -> bool {
        self.persistence_suspended
    }

    fn save_queued(&self) -> bool {
        self.save_queued
    }

    fn set_save_queued(&mut self, queued: bool) {
        self.save_queued = queued;
    }
}

fn queue_session_save_request<T: SessionSaveAccess>(state: &Rc<RefCell<T>>) -> SessionSaveRequest {
    let Ok(mut s) = state.try_borrow_mut() else {
        return SessionSaveRequest::RetryOnIdle;
    };

    if s.persistence_suspended() || s.save_queued() {
        SessionSaveRequest::Ignore
    } else {
        s.set_save_queued(true);
        SessionSaveRequest::FlushOnIdle
    }
}

fn request_session_save(state: &State) {
    match queue_session_save_request(state) {
        SessionSaveRequest::Ignore => {}
        SessionSaveRequest::RetryOnIdle => {
            let state = state.clone();
            glib::idle_add_local_once(move || {
                request_session_save(&state);
            });
        }
        SessionSaveRequest::FlushOnIdle => {
            let state = state.clone();
            glib::idle_add_local_once(move || {
                let should_save = {
                    let mut s = state.borrow_mut();
                    let should_save = s.save_queued && !s.persistence_suspended;
                    s.save_queued = false;
                    should_save
                };
                if should_save {
                    save_session_now(&state);
                }
            });
        }
    }
}

fn save_session_now(state: &State) {
    let session = snapshot_session_state(state, None);
    save_session_state(&session);
}

fn save_session_state(session: &AppSessionState) {
    if let Err(err) = layout_state::save_session_atomic(session) {
        eprintln!("ghostdeck: failed to save session state: {err}");
    }
}

fn suspend_persistence(state: &State, suspended: bool) {
    state.borrow_mut().persistence_suspended = suspended;
}

fn apply_loaded_session(state: &State, mut loaded: LoadedSession) {
    suspend_persistence(state, true);

    apply_top_bar_state_immediately(state, loaded.state.top_bar_visible);

    let restored_any = !loaded.state.workspaces.is_empty();
    if restored_any {
        let restorable_agents = layout_state::RestorableAgentIndex::load();
        for workspace in &mut loaded.state.workspaces {
            layout_state::attach_restorable_agents_to_layout(
                &mut workspace.layout,
                workspace.id.as_deref().unwrap_or(""),
                &restorable_agents,
            );
        }
        for workspace in &loaded.state.workspaces {
            add_workspace_from_state(state, workspace);
        }
        restore_active_workspace(state, loaded.state.active_workspace_index);
        apply_sidebar_state_immediately(state, &loaded.state.sidebar);
    }

    suspend_persistence(state, false);

    if restored_any || matches!(loaded.source, layout_state::SessionLoadSource::Legacy) {
        let session = snapshot_session_state(state, Some(loaded.state.window.clone()));
        save_session_state(&session);
    }
}

fn restore_active_workspace(state: &State, index: usize) {
    let maybe_row = {
        let s = state.borrow();
        if s.workspaces.is_empty() {
            None
        } else {
            let clamped = index.min(s.workspaces.len() - 1);
            Some((
                clamped,
                s.workspaces[clamped].sidebar_row.clone(),
                s.sidebar_list.clone(),
            ))
        }
    };

    if let Some((index, row, sidebar_list)) = maybe_row {
        switch_workspace(state, index);
        sidebar_list.select_row(Some(&row));
    }
}

fn apply_sidebar_state_immediately(state: &State, sidebar_state: &layout_state::SidebarState) {
    let (sidebar_shell, sidebar_handle, width) = {
        let mut s = state.borrow_mut();
        s.sidebar_expanded_width = sidebar_state.width.max(SIDEBAR_WIDTH);
        s.sidebar_compact = sidebar_state.compact;
        sync_sidebar_rows(&s);
        (
            s.sidebar_shell.clone(),
            s.sidebar_handle.clone(),
            sidebar_target_width(&s),
        )
    };

    // Apply restored sidebar visibility directly; using the animated toggle path during
    // startup would create flicker and extra persistence churn while restore is suspended.
    set_sidebar_state_widgets(
        &sidebar_shell,
        &sidebar_handle,
        if sidebar_state.visible { width } else { 0 },
        sidebar_state.visible,
        !sidebar_state.compact,
    );
}

fn apply_top_bar_state_immediately(state: &State, visible: bool) {
    state.borrow_mut().top_bar_visible = visible;
    sync_top_bar_visibility(state);
}

fn snapshot_session_state(
    state: &State,
    window_state: Option<layout_state::WindowState>,
) -> AppSessionState {
    let s = state.borrow();
    let restorable_agents = layout_state::RestorableAgentIndex::load();
    let sidebar_visible = sidebar_is_visible(&s);
    let sidebar_width = if sidebar_visible && !s.sidebar_compact {
        sidebar_width(&s.sidebar_shell)
    } else {
        s.sidebar_expanded_width
    }
    .max(SIDEBAR_WIDTH);

    let workspaces = s
        .workspaces
        .iter()
        .map(|workspace| {
            let cwd = workspace.cwd.borrow().clone();
            let folder_path = workspace.folder_path.clone();
            let working_directory = folder_path.clone().or(cwd.clone());
            let mut layout = LayoutNodeState::Pane(
                pane::snapshot_pane_state(&workspace.root)
                    .unwrap_or_else(|| PaneState::fallback(working_directory.as_deref())),
            );
            layout_state::attach_restorable_agents_to_layout(
                &mut layout,
                &workspace.id,
                &restorable_agents,
            );
            WorkspaceState {
                id: Some(workspace.id.clone()),
                name: workspace.name.clone(),
                favorite: workspace.favorite,
                cwd,
                folder_path,
                layout,
            }
        })
        .collect();
    let window = window_state.unwrap_or_else(|| {
        let (width, height) = s.window.default_size();
        layout_state::WindowState {
            width,
            height,
            maximized: s.window.is_maximized(),
            fullscreened: s.window.is_fullscreen(),
        }
    });

    layout_state::normalize_session(AppSessionState {
        version: layout_state::SESSION_VERSION,
        active_workspace_index: s.active_idx,
        top_bar_visible: s.top_bar_visible,
        sidebar: layout_state::SidebarState {
            visible: sidebar_visible,
            width: sidebar_width,
            compact: s.sidebar_compact,
        },
        window,
        workspaces,
    })
}

fn sidebar_is_visible(state: &AppState) -> bool {
    state.sidebar_shell.is_visible() && sidebar_width(&state.sidebar_shell) > 10
}

fn sidebar_target_width(state: &AppState) -> i32 {
    if state.sidebar_compact {
        SIDEBAR_COMPACT_WIDTH
    } else {
        state.sidebar_expanded_width.max(SIDEBAR_WIDTH)
    }
}

/// Sets the sidebar mode when given one, and returns the current mode.
fn sidebar_mode(state: &State, mode: Option<SidebarMode>) -> SidebarMode {
    let current = {
        let s = state.borrow();
        match (sidebar_is_visible(&s), s.sidebar_compact) {
            (false, _) => SidebarMode::Hidden,
            (true, true) => SidebarMode::Compact,
            (true, false) => SidebarMode::Full,
        }
    };
    let Some(mode) = mode.filter(|mode| *mode != current) else {
        return current;
    };
    if mode != SidebarMode::Hidden {
        let mut s = state.borrow_mut();
        if current == SidebarMode::Full {
            s.sidebar_expanded_width = sidebar_width(&s.sidebar_shell);
        }
        s.sidebar_compact = mode == SidebarMode::Compact;
        sync_sidebar_rows(&s);
    }
    if mode == SidebarMode::Hidden || current == SidebarMode::Hidden {
        toggle_sidebar(state);
    } else {
        let s = state.borrow();
        set_sidebar_state_widgets(
            &s.sidebar_shell,
            &s.sidebar_handle,
            sidebar_target_width(&s),
            true,
            !s.sidebar_compact,
        );
        drop(s);
        request_session_save(state);
    }
    mode
}

/// Updates every row for the compact sidebar: initials (numbered when several
/// workspaces share one) instead of the name, path and buttons.
fn sync_sidebar_rows(state: &AppState) {
    let initials: Vec<String> = state
        .workspaces
        .iter()
        .map(|workspace| {
            workspace
                .name
                .trim()
                .chars()
                .next()
                .map_or_else(|| "?".to_string(), |c| c.to_uppercase().collect())
        })
        .collect();
    let mut seen: HashMap<&str, usize> = HashMap::new();
    for (workspace, initial) in state.workspaces.iter().zip(&initials) {
        let label = if initials.iter().filter(|other| *other == initial).count() > 1 {
            let n = seen.entry(initial).or_default();
            *n += 1;
            format!("{initial}{n}")
        } else {
            initial.clone()
        };
        workspace.avatar.set_label(&label);
        workspace.avatar.set_tooltip_text(Some(&workspace.name));
        // The avatar sits in an overlay with its attention badge; toggle that slot.
        let slot = workspace.avatar.parent().expect("avatar overlay");
        slot.set_visible(state.sidebar_compact);
        let mut sibling = slot.next_sibling();
        while let Some(widget) = sibling {
            widget.set_visible(!state.sidebar_compact);
            sibling = widget.next_sibling();
        }
    }
    let compact = state.sidebar_compact;
    if let Some(title) = state.sidebar_title.first_child() {
        title.set_visible(!compact);
    }
    // Compact is too narrow for the buttons side by side.
    state.sidebar_title.set_orientation(if compact {
        gtk::Orientation::Vertical
    } else {
        gtk::Orientation::Horizontal
    });
    state.sidebar_title.set_halign(if compact {
        gtk::Align::Center
    } else {
        gtk::Align::Fill
    });
    let (icon, label) = if compact {
        ("ghostdeck-sidebar-expand-symbolic", "Expand sidebar")
    } else {
        ("ghostdeck-sidebar-collapse-symbolic", "Collapse sidebar")
    };
    state.sidebar_mode_btn.set_icon_name(icon);
    state.sidebar_mode_btn.set_tooltip_text(Some(label));
    state
        .sidebar_mode_btn
        .update_property(&[gtk::accessible::Property::Label(label)]);
    if state.sidebar_compact {
        state
            .sidebar_shell
            .add_css_class("ghostdeck-sidebar-compact");
    } else {
        state
            .sidebar_shell
            .remove_css_class("ghostdeck-sidebar-compact");
    }
}

fn split_ratio_state(paned: &gtk::Paned) -> Option<Rc<RefCell<f64>>> {
    unsafe {
        paned
            .data::<Rc<RefCell<f64>>>(SPLIT_RATIO_STATE_KEY)
            .map(|ptr| ptr.as_ref().clone())
    }
}

type SplitRatioRestoreScheduler = dyn Fn(&gtk::Paned, &Rc<RefCell<f64>>, &Rc<Cell<bool>>) + 'static;

pub(crate) fn update_split_ratio_state(paned: &gtk::Paned, ratio: f64) {
    let ratio = layout_state::clamp_split_ratio(ratio);
    if let Some(stored_ratio) = split_ratio_state(paned) {
        *stored_ratio.borrow_mut() = ratio;
    } else {
        unsafe {
            paned.set_data(SPLIT_RATIO_STATE_KEY, Rc::new(RefCell::new(ratio)));
        }
    }
}

fn apply_ratio_value(paned: &gtk::Paned, orientation: gtk::Orientation, ratio: f64) -> bool {
    let ratio = layout_state::clamp_split_ratio(ratio);
    let allocation = paned.allocation();
    let size = if orientation == gtk::Orientation::Horizontal {
        allocation.width()
    } else {
        allocation.height()
    };
    if size <= 0 {
        return false;
    }
    paned.set_position(layout_state::split_position_from_ratio(ratio, size));
    update_split_ratio_state(paned, ratio);
    true
}

pub(crate) fn apply_split_ratio_after_layout(
    paned: &gtk::Paned,
    orientation: gtk::Orientation,
    ratio_cell: Rc<RefCell<f64>>,
    applying: Rc<Cell<bool>>,
) {
    let restore_epoch = Rc::new(Cell::new(0u64));
    let schedule_restore: Rc<SplitRatioRestoreScheduler> =
        Rc::new(move |paned, ratio_cell, applying| {
            let epoch = restore_epoch.get().wrapping_add(1);
            restore_epoch.set(epoch);
            applying.set(true);

            let attempts = Rc::new(Cell::new(0usize));
            let last_size = Rc::new(Cell::new(-1));
            let settled_frames = Rc::new(Cell::new(0usize));
            let paned = paned.clone();
            let ratio_cell = ratio_cell.clone();
            let applying = applying.clone();
            let restore_epoch = restore_epoch.clone();
            let attempts_for_tick = attempts.clone();
            let last_size_for_tick = last_size.clone();
            let settled_frames_for_tick = settled_frames.clone();

            paned.add_tick_callback(move |paned, _| {
                if restore_epoch.get() != epoch {
                    return glib::ControlFlow::Break;
                }

                attempts_for_tick.set(attempts_for_tick.get() + 1);
                let ratio = layout_state::clamp_split_ratio(*ratio_cell.borrow());
                let allocation = paned.allocation();
                let size = if orientation == gtk::Orientation::Horizontal {
                    allocation.width()
                } else {
                    allocation.height()
                };
                if size <= 0 {
                    last_size_for_tick.set(-1);
                    settled_frames_for_tick.set(0);
                } else {
                    let target = layout_state::split_position_from_ratio(ratio, size);
                    if paned.position() != target {
                        apply_ratio_value(paned, orientation, ratio);
                        settled_frames_for_tick.set(0);
                    } else {
                        update_split_ratio_state(paned, ratio);
                        settled_frames_for_tick.set(if last_size_for_tick.get() == size {
                            settled_frames_for_tick.get() + 1
                        } else {
                            1
                        });
                    }
                    last_size_for_tick.set(size);
                    if settled_frames_for_tick.get() >= 2 {
                        applying.set(false);
                        return glib::ControlFlow::Break;
                    }
                }

                if attempts_for_tick.get() >= 120 {
                    applying.set(false);
                    glib::ControlFlow::Break
                } else {
                    glib::ControlFlow::Continue
                }
            });
        });

    schedule_restore(paned, &ratio_cell, &applying);

    let paned_for_map = paned.clone();
    let ratio_cell_for_map = ratio_cell.clone();
    let applying_for_map = applying.clone();
    let schedule_restore_for_map = schedule_restore.clone();
    // Re-apply the current data model ratio on every map event (workspace switches).
    // Reads from the cell so drag-adjusted ratios are restored correctly.
    paned.connect_map(move |_| {
        schedule_restore_for_map(&paned_for_map, &ratio_cell_for_map, &applying_for_map);
    });
}

// ---------------------------------------------------------------------------
// CSS
// ---------------------------------------------------------------------------

const HOST_ENTRY_CSS_CLASS: &str = "ghostdeck-host-entry";
const WORKSPACE_RENAME_ENTRY_CSS_CLASS: &str = "ghostdeck-ws-rename-entry";
const WORKSPACE_RENAME_ENTRY_CSS_CLASSES: [&str; 2] =
    [HOST_ENTRY_CSS_CLASS, WORKSPACE_RENAME_ENTRY_CSS_CLASS];
pub(crate) const SPLIT_PANE_CSS_CLASS: &str = "ghostdeck-split-pane";
const SIDEBAR_HANDLE_CSS_CLASS: &str = "ghostdeck-sidebar-handle";
const SIDEBAR_HANDLE_CURSOR_NAME: &str = "col-resize";
const SIDEBAR_RESIZE_HANDLE_WIDTH_PX: i32 = 2;

const BASE_CSS: &str = r#"
:root {
    --ghostdeck-host-entry-bg: rgba(255, 255, 255, 0.98);
    --ghostdeck-host-entry-fg: rgba(15, 23, 42, 0.96);
    --ghostdeck-host-entry-border: rgba(15, 23, 42, 0.16);
    --ghostdeck-host-entry-border-focus: rgba(0, 145, 255, 0.72);
    --ghostdeck-host-entry-placeholder: rgba(15, 23, 42, 0.5);
}
@media (prefers-color-scheme: dark) {
    :root {
        --ghostdeck-host-entry-bg: rgba(44, 44, 48, 0.98);
        --ghostdeck-host-entry-fg: rgba(255, 255, 255, 0.96);
        --ghostdeck-host-entry-border: rgba(255, 255, 255, 0.14);
        --ghostdeck-host-entry-border-focus: rgba(0, 145, 255, 0.78);
        --ghostdeck-host-entry-placeholder: rgba(255, 255, 255, 0.48);
    }
}
.ghostdeck-host-entry {
    background-color: var(--ghostdeck-host-entry-bg);
    color: var(--ghostdeck-host-entry-fg);
    border: 1px solid var(--ghostdeck-host-entry-border);
    border-radius: 6px;
    caret-color: currentColor;
}
.ghostdeck-host-entry:focus-within {
    border-color: var(--ghostdeck-host-entry-border-focus);
}
.ghostdeck-host-entry text {
    background-color: transparent;
    color: var(--ghostdeck-host-entry-fg);
}
.ghostdeck-host-entry text placeholder {
    color: var(--ghostdeck-host-entry-placeholder);
}
.ghostdeck-host-entry image {
    color: var(--ghostdeck-host-entry-placeholder);
}
.ghostdeck-sidebar {
    background-color: @window_bg_color;
    color: @window_fg_color;
    border-right: 1px solid alpha(@window_fg_color, 0.08);
}
.ghostdeck-sidebar .navigation-sidebar {
    padding: 0;
}
.ghostdeck-sidebar row,
.ghostdeck-sidebar row:selected {
    border-radius: 0;
    margin: 0;
}
.ghostdeck-sidebar-row-box {
    padding: 12px;
    border-radius: 0;
    margin: 0;
}
.ghostdeck-sidebar-compact .ghostdeck-sidebar-row-box {
    padding: 8px 0;
}
.ghostdeck-ws-avatar {
    min-width: 38px;
    min-height: 38px;
    border-radius: 999px;
    background-color: alpha(@window_fg_color, 0.1);
    color: alpha(@window_fg_color, 0.8);
    font-size: 14px;
    font-weight: 700;
}
row:selected .ghostdeck-ws-avatar {
    background-color: @accent_bg_color;
    color: @accent_fg_color;
}
.ghostdeck-sidebar-row-attention .ghostdeck-ws-avatar {
    box-shadow: inset 0 0 0 2px #ff8a30;
}
.ghostdeck-ws-name {
    color: alpha(@window_fg_color, 0.72);
    font-size: 15px;
}
row:selected .ghostdeck-ws-name {
    color: @window_fg_color;
}
.ghostdeck-ws-star-btn {
    color: alpha(@window_fg_color, 0.45);
    border: none;
    min-height: 0;
    min-width: 0;
    padding: 0;
}
.ghostdeck-ws-star-btn:hover {
    color: alpha(@window_fg_color, 0.9);
}
.ghostdeck-ws-star-btn.ghostdeck-ws-star-btn-active {
    color: mix(@window_fg_color, #ee9851, 0.85);
}
.ghostdeck-ws-rename-entry {
    min-height: 0;
    padding: 0 4px;
    margin: 0;
}
.ghostdeck-ws-bell {
    color: mix(@window_fg_color, #ee9851, 0.85);
    opacity: 0;
}
.ghostdeck-ws-bell-btn {
    min-width: 0;
    min-height: 0;
    padding: 0;
}
.ghostdeck-ws-bell-btn:hover,
.ghostdeck-ws-bell-btn:focus {
    background: alpha(#ff8a30, 0.18);
}
.ghostdeck-ws-badge {
    background: #ff8a30;
    color: #22150b;
    border-radius: 7px;
    min-width: 13px;
    min-height: 13px;
    padding: 0;
    font-size: 9px;
    font-weight: 700;
    margin-top: -3px;
    margin-right: -3px;
}
.ghostdeck-ws-avatar-badge {
    min-width: 16px;
    min-height: 16px;
    border-radius: 8px;
    padding: 0 3px;
    font-size: 10px;
    margin: -3px -3px 0 0;
}
.ghostdeck-sidebar-row-unread,
.ghostdeck-sidebar-row-close-warning {
    background-color: alpha(#ff8a30, 0.25);
}
.ghostdeck-sidebar-row-attention .ghostdeck-ws-bell {
    opacity: 1;
}
.ghostdeck-sidebar-row-unread .ghostdeck-ws-name {
    color: @window_fg_color;
    font-weight: 600;
}
.ghostdeck-drop-above .ghostdeck-sidebar-row-box {
    border-radius: 0;
    box-shadow: 0 -2px 0 0 @accent_bg_color;
}
.ghostdeck-drop-below .ghostdeck-sidebar-row-box {
    border-radius: 0;
    box-shadow: 0 2px 0 0 @accent_bg_color;
}
.ghostdeck-tab-drop-target {
    background-color: alpha(@accent_bg_color, 0.18);
    border-radius: 8px;
}
.ghostdeck-sidebar row:drop(active) {
    box-shadow: none;
}
.ghostdeck-sidebar-title {
    color: alpha(@window_fg_color, 0.55);
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 1px;
}
.ghostdeck-sidebar-btn {
    background: transparent;
    color: alpha(@window_fg_color, 0.7);
    border: 1px solid transparent;
    border-radius: 4px;
    padding: 4px;
    min-width: 28px;
    min-height: 28px;
    transition: all 200ms ease;
}
.ghostdeck-sidebar-btn:hover {
    background: alpha(@window_fg_color, 0.14);
    color: @window_fg_color;
}
.ghostdeck-sidebar-btn-trash {
    background: alpha(@error_color, 0.16);
    color: @error_color;
    border: 1px solid alpha(@error_color, 0.4);
}
.ghostdeck-sidebar-btn-trash-hover {
    background: alpha(@error_color, 0.26);
    color: @error_color;
    border: 1px solid alpha(@error_color, 0.7);
}
.ghostdeck-tab-drag-active {
    background-color: alpha(@accent_bg_color, 0.12);
    border-width: 1px;
    border-style: dashed;
    border-color: alpha(@accent_bg_color, 0.6);
    border-radius: 8px;
}
.ghostdeck-sidebar-btn.ghostdeck-tab-drop-target {
    background-color: alpha(@accent_bg_color, 0.28);
    border-color: alpha(@accent_bg_color, 0.9);
}
.ghostdeck-ws-path {
    color: alpha(@window_fg_color, 0.3);
    font-size: 12px;
}
row:selected .ghostdeck-ws-path {
    color: alpha(@window_fg_color, 0.5);
}
.ghostdeck-content {
    background-color: @window_bg_color;
}
.ghostdeck-terminal-split-dim {
    background-color: alpha(@window_bg_color, 0.30);
}
.ghostdeck-terminal-scrollbar-empty slider {
    opacity: 0;
}
.ghostdeck-split-pane > separator {
    background-color: alpha(@window_fg_color, 0.16);
    min-width: 2px;
    min-height: 2px;
}
.ghostdeck-split-pane > separator:hover {
    background-color: alpha(@window_fg_color, 0.24);
}
.ghostdeck-sidebar-handle {
    min-width: 2px;
    background-color: alpha(@window_fg_color, 0.08);
}
.ghostdeck-sidebar-handle:hover {
    background-color: alpha(@accent_bg_color, 0.45);
}
"#;

fn set_new_workspace_button_mode(button: &gtk::Button, removing: bool) {
    let (icon, label) = if removing {
        ("ghostdeck-trash-symbolic", "Drop to remove workspace")
    } else {
        ("ghostdeck-add-symbolic", "New workspace")
    };
    button.set_icon_name(icon);
    button.set_tooltip_text(Some(label));
    button.update_property(&[gtk::accessible::Property::Label(label)]);
    if removing {
        button.add_css_class("ghostdeck-sidebar-btn-trash");
    } else {
        button.remove_css_class("ghostdeck-sidebar-btn-trash");
        button.remove_css_class("ghostdeck-sidebar-btn-trash-hover");
    }
}

// ---------------------------------------------------------------------------
// Window construction
// ---------------------------------------------------------------------------

pub fn build_window(app: &adw::Application, app_started_at: i64) {
    let loaded_session = layout_state::load_session();
    let display = gtk::gdk::Display::default().expect("display");
    let gnome_interface_settings = gnome_interface_settings();
    let portal_color_scheme_preference = Rc::new(Cell::new(PortalColorSchemePreference::Unknown));
    let system_prefers_dark = Rc::new(Cell::new(resolve_system_prefers_dark(
        portal_color_scheme_preference.get(),
        gnome_interface_settings.as_ref(),
    )));
    let loaded_config = app_config::load();
    for warning in &loaded_config.warnings {
        eprintln!("ghostdeck: {warning}");
    }
    let config = Rc::new(RefCell::new(loaded_config.config));
    let (background_rgb, background_opacity) = crate::terminal::ghostty_background();

    let shortcuts = Rc::new(shortcut_config::load_shortcuts_for_display(&display));
    for warning in &shortcuts.warnings {
        eprintln!("ghostdeck: {warning}");
    }

    // Load CSS
    let provider = gtk::CssProvider::new();
    let all_css = format!(
        "{}\n{}\n{}\n{}",
        build_window_css(background_rgb, background_opacity),
        pane::PANE_CSS,
        keybind_editor::KEYBIND_EDITOR_CSS,
        crate::settings_editor::SETTINGS_CSS,
    );
    provider.load_from_data(&all_css);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let style_manager = adw::StyleManager::default();
    apply_appearance(
        &style_manager,
        system_prefers_dark.get(),
        &config.borrow().appearance,
    );

    // Register GhostDeck's action icons for source and local debug builds.
    let icon_theme = gtk::IconTheme::for_display(&display);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    // Try several possible icon locations
    for path in [
        exe_dir
            .as_ref()
            .map(|d| d.join("icons/hicolor/scalable/actions")),
        exe_dir
            .as_ref()
            .map(|d| d.join("../../rust/ghostdeck-host-linux/icons")),
        exe_dir
            .as_ref()
            .map(|d| d.join("../../rust/ghostdeck-host-linux/icons/hicolor/scalable/actions")),
        exe_dir.as_ref().map(|d| d.join("../icons")),
        Some(std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/icons"
        ))),
        Some(std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/icons/hicolor/scalable/actions"
        ))),
    ]
    .iter()
    .flatten()
    {
        if path.exists() {
            icon_theme.add_search_path(path);
        }
    }

    let title = "GhostDeck";
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(title)
        .default_width(loaded_session.state.window.width)
        .default_height(loaded_session.state.window.height)
        .maximized(
            loaded_session.state.window.maximized && !loaded_session.state.window.fullscreened,
        )
        .fullscreened(loaded_session.state.window.fullscreened)
        .build();
    apply_window_background_class(&window, background_opacity);

    // On Wayland compositors with xdg-decoration support, the compositor
    // already provides the window chrome, so keep GhostDeck from rendering a
    // duplicate header bar. X11 continues to use the in-app header.
    let provides_decorations = display
        .clone()
        .downcast::<gdk4_wayland::WaylandDisplay>()
        .ok()
        .map(|display| display.query_registry("zxdg_decoration_manager_v1"))
        .unwrap_or(false);

    let header = if provides_decorations {
        None
    } else {
        let bar = adw::HeaderBar::new();
        bar.set_title_widget(Some(&gtk::Label::builder().label(title).build()));
        Some(bar)
    };

    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::None);
    stack.set_hexpand(true);
    stack.set_vexpand(true);
    stack.add_css_class("ghostdeck-content");

    let sidebar_list = gtk::ListBox::new();
    sidebar_list.set_selection_mode(gtk::SelectionMode::Single);
    sidebar_list.add_css_class("navigation-sidebar");

    let sidebar_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&sidebar_list)
        .build();

    let sidebar_title_label = gtk::Label::builder()
        .label("WORKSPACES")
        .xalign(0.0)
        .hexpand(true)
        .margin_start(12)
        .build();
    sidebar_title_label.add_css_class("ghostdeck-sidebar-title");

    let sidebar_title = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .margin_top(8)
        .margin_bottom(4)
        .margin_end(6)
        .build();
    sidebar_title.append(&sidebar_title_label);

    let drag = gtk::GestureClick::new();
    drag.set_button(1);
    drag.connect_pressed(move |gesture, _, _, _| {
        let Some(event) = gesture.current_event() else {
            return;
        };
        let (Some(device), Some((surface_x, surface_y)), Some(surface)) =
            (event.device(), event.position(), event.surface())
        else {
            return;
        };
        let Ok(toplevel) = surface.dynamic_cast::<gtk::gdk::Toplevel>() else {
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        toplevel.begin_move(
            &device,
            gesture.current_button() as i32,
            surface_x,
            surface_y,
            event.time(),
        );
    });
    sidebar_title_label.add_controller(drag);

    let new_ws_btn = gtk::Button::builder().valign(gtk::Align::Center).build();
    new_ws_btn.add_css_class("ghostdeck-sidebar-btn");
    set_new_workspace_button_mode(&new_ws_btn, false);
    sidebar_title.append(&new_ws_btn);
    let sidebar_mode_btn = gtk::Button::builder().valign(gtk::Align::Center).build();
    sidebar_mode_btn.add_css_class("ghostdeck-sidebar-btn");
    sidebar_title.append(&sidebar_mode_btn);

    // Drop target on the button: workspace drags delete, tab drags create a new workspace.
    let btn_drop = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
    btn_drop.set_preload(true);
    {
        let btn = new_ws_btn.clone();
        btn_drop.connect_motion(move |_, _, _| {
            if pane::is_tab_dragging() {
                btn.add_css_class("ghostdeck-tab-drop-target");
            } else {
                btn.add_css_class("ghostdeck-sidebar-btn-trash-hover");
            }
            gtk::gdk::DragAction::MOVE
        });
    }
    {
        let btn = new_ws_btn.clone();
        btn_drop.connect_leave(move |_| {
            btn.remove_css_class("ghostdeck-sidebar-btn-trash-hover");
            btn.remove_css_class("ghostdeck-tab-drop-target");
        });
    }
    new_ws_btn.add_controller(btn_drop.clone());

    let sidebar = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .build();
    sidebar.add_css_class("ghostdeck-sidebar");
    sidebar.append(&sidebar_title);
    sidebar.append(&sidebar_scroll);

    let (main_split, sidebar_shell, sidebar_handle) = build_sidebar_split(&sidebar, &stack);

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    if let Some(ref header) = header {
        vbox.append(header);
    }
    vbox.append(&main_split);
    window.set_content(Some(&vbox));

    let state: State = Rc::new(RefCell::new(AppState {
        app: app.clone(),
        app_started_at,
        window: window.clone(),
        top_bar: header.clone(),
        top_bar_visible: true,
        config,
        system_prefers_dark: system_prefers_dark.clone(),
        workspaces: Vec::new(),
        active_idx: 0,
        focused_tab: None,
        tab_focus_history: Vec::new(),
        tab_focus_history_index: None,
        tab_switch_modifiers: None,
        focus_jump_target: None,
        unread_until_focus_leaves: None,
        shortcuts,
        stack: stack.clone(),
        sidebar_list: sidebar_list.clone(),
        sidebar_shell: sidebar_shell.clone(),
        sidebar_handle: sidebar_handle.clone(),
        new_ws_btn: new_ws_btn.clone(),
        sidebar_title: sidebar_title.clone(),
        sidebar_mode_btn: sidebar_mode_btn.clone(),
        sidebar_animation: None,
        sidebar_animation_epoch: 0,
        sidebar_expanded_width: SIDEBAR_WIDTH,
        sidebar_compact: false,
        persistence_suspended: false,
        save_queued: false,
        workspace_dragging: None,
        desktop_notification_routes: HashMap::new(),
        agent_hooked_tabs: HashSet::new(),
        window_close: WindowCloseState::default(),
        _theme_portal_signal: None,
        _theme_gnome_settings: None,
        _theme_gnome_signal: None,
        _desktop_notification_token_signal: None,
        _desktop_notification_action_signal: None,
        _desktop_notification_closed_signal: None,
    }));
    CONTROL_STATE.with(|slot| {
        *slot.borrow_mut() = Some(state.clone());
    });

    install_sidebar_resize(&state, &main_split, &sidebar, &sidebar_shell);

    {
        let state = state.clone();
        let system_prefers_dark = system_prefers_dark.clone();
        style_manager.connect_dark_notify(move |style_manager| {
            sync_ghostty_color_scheme_for_config(
                style_manager,
                system_prefers_dark.get(),
                &state.borrow().config.borrow().appearance,
            );
        });
    }

    let theme_gnome_signal = gnome_interface_settings.as_ref().map(|settings| {
        connect_gnome_appearance_watch(
            settings,
            state.clone(),
            style_manager.clone(),
            system_prefers_dark.clone(),
            portal_color_scheme_preference.clone(),
        )
    });
    {
        let mut s = state.borrow_mut();
        s._theme_gnome_settings = gnome_interface_settings.clone();
        s._theme_gnome_signal = theme_gnome_signal;
    }
    connect_portal_appearance_watch_async(
        gnome_interface_settings.clone(),
        state.clone(),
        style_manager.clone(),
        system_prefers_dark.clone(),
        portal_color_scheme_preference.clone(),
    );
    connect_desktop_notification_watch_async(state.clone());

    apply_shortcuts_to_application(app, &state.borrow().shortcuts);

    {
        let state = state.clone();
        window.connect_fullscreened_notify(move |_| {
            sync_top_bar_visibility(&state);
        });
    }
    {
        let state = state.clone();
        window.connect_notify_local(Some("focus-widget"), move |_, _| {
            let state = state.clone();
            glib::idle_add_local_once(move || clear_focused_notification(&state));
        });
    }
    {
        let state = state.clone();
        window.connect_notify_local(Some("is-active"), move |_, _| {
            let state = state.clone();
            glib::idle_add_local_once(move || clear_focused_notification(&state));
        });
    }

    register_app_actions(app, &state);
    register_window_actions(&window, &state);
    install_key_capture(&window, &state);

    // Any click anywhere in the window commits an active sidebar rename,
    // UNLESS the click is inside the rename Entry itself.
    {
        let sl = sidebar_list.clone();
        let win = window.clone();
        let click_anywhere = gtk::GestureClick::new();
        click_anywhere.set_propagation_phase(gtk::PropagationPhase::Capture);
        click_anywhere.connect_pressed(move |_, _, x, y| {
            if let Some(entry) = find_active_rename_entry(&sl) {
                // Translate click coords from window to the entry's coordinate space
                if let Some((ex, ey)) = win.translate_coordinates(&entry, x, y) {
                    let alloc = entry.allocation();
                    if ex >= 0.0
                        && ey >= 0.0
                        && ex <= alloc.width() as f64
                        && ey <= alloc.height() as f64
                    {
                        return; // click is inside the entry
                    }
                }
                commit_any_active_rename(&sl);
            }
        });
        window.add_controller(click_anywhere);
    }

    {
        let state = state.clone();
        sidebar_list.connect_row_selected(move |_, row| {
            if let Some(row) = row {
                let idx = row.index() as usize;
                switch_workspace(&state, idx);
            }
        });
    }

    {
        let state = state.clone();
        new_ws_btn.connect_clicked(move |_| {
            add_workspace(&state, None);
        });
    }
    {
        let state = state.clone();
        sidebar_mode_btn.connect_clicked(move |_| {
            let compact = state.borrow().sidebar_compact;
            sidebar_mode(
                &state,
                Some(if compact {
                    SidebarMode::Full
                } else {
                    SidebarMode::Compact
                }),
            );
        });
    }

    {
        let btn = new_ws_btn.clone();
        pane::on_tab_drag_change(move |dragging| {
            if dragging {
                btn.add_css_class("ghostdeck-tab-drag-active");
            } else {
                btn.remove_css_class("ghostdeck-tab-drag-active");
                btn.remove_css_class("ghostdeck-tab-drop-target");
            }
        });
    }

    {
        let state = state.clone();
        let btn = new_ws_btn.clone();
        btn_drop.connect_drop(move |_, value, _, _| {
            set_new_workspace_button_mode(&btn, false);
            btn.remove_css_class("ghostdeck-tab-drop-target");
            if let Ok(payload) = value.get::<String>() {
                if payload.contains(':') {
                    return create_workspace_for_tab(&state, &payload);
                }
                request_workspace_close_confirmation(&state, &payload);
                return true;
            }
            false
        });
    }

    // Save the full session on window close.
    {
        let state = state.clone();
        window.connect_close_request(move |_| {
            let action = { state.borrow_mut().window_close.request() };
            match action {
                WindowCloseAction::Proceed => {
                    pane::forget_exited_agents_with_running_commands();
                    save_session_now(&state);
                    CONTROL_STATE.with(|slot| {
                        slot.borrow_mut().take();
                    });
                    glib::Propagation::Proceed
                }
                WindowCloseAction::Confirm => {
                    save_session_now(&state);
                    request_window_close_confirmation(&state);
                    glib::Propagation::Stop
                }
                WindowCloseAction::Ignore => glib::Propagation::Stop,
            }
        });
    }

    apply_loaded_session(&state, loaded_session);

    crate::control_bridge::start(dispatch_control_command);

    window.present();
    offer_agent_setup(&state);
}

/// One-time offer to run the CLI's hook and skill installers. They edit agent
/// configs in the user's home, so they only run after an explicit yes.
fn offer_agent_setup(state: &State) {
    if state.borrow().config.borrow().agent_setup_prompted {
        return;
    }
    let window = state.borrow().window.clone();
    // Dev builds keep the CLI beside the host; packages put it in ../../bin.
    let Some(cli) = std::env::current_exe().ok().and_then(|exe| {
        let dir = exe.parent()?.to_path_buf();
        [dir.join("ghostdeck-cli"), dir.join("../../bin/ghostdeck")]
            .into_iter()
            .find(|path| path.is_file())
    }) else {
        return;
    };

    let dialog = gtk::AlertDialog::builder()
        .modal(true)
        .message("Set up agent integrations?")
        .detail(
            "Runs `ghostdeck hooks setup` and `ghostdeck skill setup`. This edits agent user \
             settings to add session restore for Claude Code, Codex, Gemini CLI and Antigravity CLI and better \
             Claude Code notifications, and installs the GhostDeck skill for Codex. Restart \
             running agents to apply it.",
        )
        .build();
    dialog.set_buttons(&["Not Now", "Set Up"]);
    dialog.set_default_button(1);
    dialog.set_cancel_button(0);

    let state = state.clone();
    dialog.choose(Some(&window), None::<&gio::Cancellable>, move |response| {
        let mut config = state.borrow().config.borrow().clone();
        config.agent_setup_prompted = true;
        let saved = app_config::save(&config);
        if saved.is_ok() {
            state.borrow().config.borrow_mut().agent_setup_prompted = true;
        }
        let mut errors: Vec<String> = saved.err().into_iter().collect();
        if response == Ok(1) {
            for args in [["hooks", "setup"], ["skill", "setup"]] {
                match std::process::Command::new(&cli).args(args).output() {
                    Ok(output) if output.status.success() => {}
                    Ok(output) => errors.push(String::from_utf8_lossy(&output.stderr).into_owned()),
                    Err(err) => errors.push(err.to_string()),
                }
            }
        }
        if !errors.is_empty() {
            show_runtime_error(&state, "Agent setup failed", errors.join("\n").trim());
        }
    });
}

fn build_window_css((r, g, b): (u8, u8, u8), background_opacity: f64) -> String {
    let background_opacity = sanitize_background_opacity(background_opacity);
    format!(
        "{BASE_CSS}\n\
         .ghostdeck-content, .ghostdeck-terminal-scrollbar {{ background-color: rgba({r}, {g}, {b}, {background_opacity:.3}); }}\n\
         .ghostdeck-terminal-scrollbar, .ghostdeck-terminal-scrollbar > range, .ghostdeck-terminal-scrollbar > range > trough {{ min-width: 7px; margin: 0; padding: 0; border: 0; }}\n\
         .ghostdeck-terminal-scrollbar > range, .ghostdeck-terminal-scrollbar > range > trough {{ background-color: transparent; }}\n\
         .ghostdeck-terminal-scrollbar slider {{ min-width: 5px; margin: 0 1px; border: 0; border-radius: 999px; background-color: alpha(@window_fg_color, 0.35); transition: background-color 120ms ease-out; }}\n\
         .ghostdeck-terminal-scrollbar:hover slider {{ background-color: alpha(@window_fg_color, 0.55); }}\n"
    )
}

fn build_sidebar_split(sidebar: &gtk::Box, stack: &gtk::Stack) -> (gtk::Box, gtk::Box, gtk::Box) {
    let sidebar_shell = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(false)
        .vexpand(true)
        .build();
    sidebar_shell.append(sidebar);
    set_sidebar_width(&sidebar_shell, SIDEBAR_WIDTH);

    let sidebar_handle = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .width_request(SIDEBAR_RESIZE_HANDLE_WIDTH_PX)
        .hexpand(false)
        .vexpand(true)
        .build();
    sidebar_handle.add_css_class(SIDEBAR_HANDLE_CSS_CLASS);
    sidebar_handle.set_cursor_from_name(Some(SIDEBAR_HANDLE_CURSOR_NAME));

    let main_split = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .hexpand(true)
        .vexpand(true)
        .build();
    main_split.append(&sidebar_shell);
    main_split.append(&sidebar_handle);
    main_split.append(stack);

    (main_split, sidebar_shell, sidebar_handle)
}

fn install_sidebar_resize(
    state: &State,
    main_split: &gtk::Box,
    sidebar: &gtk::Box,
    sidebar_shell: &gtk::Box,
) {
    let resizing_sidebar = Rc::new(Cell::new(false));
    let drag_origin = Rc::new(Cell::new(SIDEBAR_WIDTH));
    let drag = gtk::GestureDrag::new();

    {
        let drag_origin = drag_origin.clone();
        let sidebar = sidebar.clone();
        let sidebar_shell = sidebar_shell.clone();
        let resizing_sidebar = resizing_sidebar.clone();
        let state = state.clone();
        drag.connect_drag_begin(move |gesture, x, _| {
            let current_width = sidebar_width(&sidebar_shell);
            let handle_start = current_width as f64;
            let handle_end = handle_start + SIDEBAR_RESIZE_HANDLE_WIDTH_PX as f64;
            if x < handle_start || x > handle_end || state.borrow().sidebar_compact {
                gesture.set_state(gtk::EventSequenceState::Denied);
                return;
            }
            resizing_sidebar.set(true);
            drag_origin.set(current_width.max(sidebar_min_width(&sidebar)));
            gesture.set_state(gtk::EventSequenceState::Claimed);
        });
    }

    {
        let drag_origin = drag_origin.clone();
        let sidebar = sidebar.clone();
        let sidebar_shell = sidebar_shell.clone();
        let resizing_sidebar = resizing_sidebar.clone();
        let state = state.clone();
        drag.connect_drag_update(move |_, offset_x, _| {
            if !resizing_sidebar.get() {
                return;
            }
            let min_width = sidebar_min_width(&sidebar);
            let width = (drag_origin.get() as f64 + offset_x).round() as i32;
            let width = width.max(min_width);
            set_sidebar_width(&sidebar_shell, width);
            state.borrow_mut().sidebar_expanded_width = width;
        });
    }

    {
        let sidebar_shell = sidebar_shell.clone();
        let resizing_sidebar = resizing_sidebar.clone();
        let state = state.clone();
        drag.connect_drag_end(move |_, _, _| {
            resizing_sidebar.set(false);
            state.borrow_mut().sidebar_expanded_width = sidebar_width(&sidebar_shell);
            request_session_save(&state);
        });
    }

    main_split.add_controller(drag);
}

fn set_sidebar_width(sidebar_shell: &gtk::Box, width: i32) {
    sidebar_shell.set_width_request(width.max(0));
}

fn set_sidebar_state_widgets(
    sidebar_shell: &gtk::Box,
    sidebar_handle: &gtk::Box,
    width: i32,
    visible: bool,
    resizable: bool,
) {
    set_sidebar_width(sidebar_shell, width);
    sidebar_shell.set_visible(visible);
    sidebar_handle.set_visible(visible && resizable);
}

fn sidebar_width(sidebar_shell: &gtk::Box) -> i32 {
    sidebar_shell.width_request().max(0)
}

fn sidebar_min_width(sidebar: &gtk::Box) -> i32 {
    let (minimum, _, _, _) = sidebar.measure(gtk::Orientation::Horizontal, -1);
    minimum.max(1)
}

fn sanitize_background_opacity(background_opacity: f64) -> f64 {
    if background_opacity.is_finite() {
        background_opacity.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn use_opaque_window_background(background_opacity: f64) -> bool {
    sanitize_background_opacity(background_opacity) >= 1.0
}

fn apply_window_background_class(window: &adw::ApplicationWindow, background_opacity: f64) {
    if use_opaque_window_background(background_opacity) {
        window.add_css_class("background");
    } else {
        window.remove_css_class("background");
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

fn register_window_actions(window: &adw::ApplicationWindow, state: &State) {
    let action_defs: Vec<(&'static str, ShortcutCommand)> = {
        let s = state.borrow();
        s.shortcuts
            .shortcuts
            .iter()
            .filter(|shortcut| shortcut.definition.action_name.starts_with("win."))
            .map(|shortcut| {
                (
                    shortcut.definition.action_basename(),
                    shortcut.definition.command,
                )
            })
            .collect()
    };

    for (name, command) in action_defs {
        let action = gtk::gio::SimpleAction::new(name, None);
        let state = state.clone();
        action.connect_activate(move |_, _| {
            dispatch_shortcut_command(&state, command);
        });
        window.add_action(&action);
    }
}

fn register_app_actions(app: &adw::Application, state: &State) {
    let action_defs: Vec<(&'static str, ShortcutCommand)> = {
        let s = state.borrow();
        s.shortcuts
            .shortcuts
            .iter()
            .filter(|shortcut| shortcut.definition.action_name.starts_with("app."))
            .map(|shortcut| {
                (
                    shortcut.definition.action_basename(),
                    shortcut.definition.command,
                )
            })
            .collect()
    };

    for (name, command) in action_defs {
        if app.lookup_action(name).is_some() {
            continue;
        }
        let action = gtk::gio::SimpleAction::new(name, None);
        let state = state.clone();
        action.connect_activate(move |_, _| {
            dispatch_shortcut_command(&state, command);
        });
        app.add_action(&action);
    }
}

/// Intercept keyboard shortcuts in the CAPTURE phase for window-level bindings.
fn install_key_capture(window: &adw::ApplicationWindow, state: &State) {
    let key_controller = gtk::EventControllerKey::new();
    key_controller.set_propagation_phase(gtk::PropagationPhase::Capture);

    let release_state = state.clone();
    key_controller.connect_key_released(move |_, keyval, _, _| {
        use gtk::gdk::{Key, ModifierType};
        let released = match keyval {
            Key::Control_L | Key::Control_R => ModifierType::CONTROL_MASK,
            Key::Alt_L | Key::Alt_R => ModifierType::ALT_MASK,
            Key::Super_L | Key::Super_R | Key::Meta_L | Key::Meta_R => {
                ModifierType::SUPER_MASK | ModifierType::META_MASK
            }
            _ => ModifierType::empty(),
        };
        let finish = release_state
            .borrow()
            .tab_switch_modifiers
            .is_some_and(|held| held.is_empty() || held.intersects(released));
        if finish {
            finish_tab_switch(&release_state);
        }
    });
    let inactive_state = state.clone();
    window.connect_is_active_notify(move |window| {
        if !window.is_active() && inactive_state.borrow().tab_switch_modifiers.is_some() {
            finish_tab_switch(&inactive_state);
        }
    });

    let state = state.clone();
    key_controller.connect_key_pressed(move |controller, keyval, keycode, modifier| {
        let focused_listening_editor = controller
            .widget()
            .and_then(|widget| widget.downcast::<gtk::Window>().ok())
            .map(|window| focused_widget_is_listening_for_keybind_capture(&window))
            .unwrap_or(false);
        if focused_listening_editor {
            return glib::Propagation::Proceed;
        }

        let matched = {
            let s = state.borrow();
            let display = controller.widget().map(|widget| widget.display());
            shortcut_match_from_key_press(&s.shortcuts, display.as_ref(), keyval, keycode, modifier)
        }
        .filter(|matched| {
            let context = controller
                .widget()
                .and_then(|widget| widget.downcast::<gtk::Window>().ok())
                .map(|window| focused_editable_capture_context(&window))
                .unwrap_or_default();
            !shortcut_blocked_by_editable(matched.command, matched.editable_capture_policy, context)
        })
        .map(|matched| {
            if matches!(
                matched.command,
                ShortcutCommand::FocusPreviousTab | ShortcutCommand::FocusNextTab
            ) {
                use gtk::gdk::ModifierType;
                state.borrow_mut().tab_switch_modifiers.get_or_insert(
                    modifier
                        & (ModifierType::CONTROL_MASK
                            | ModifierType::ALT_MASK
                            | ModifierType::SUPER_MASK
                            | ModifierType::META_MASK),
                );
            } else if state.borrow().tab_switch_modifiers.is_some() {
                finish_tab_switch(&state);
            }
            dispatch_shortcut_command(&state, matched.command)
        })
        .unwrap_or(false);

        shortcut_dispatch_propagation(matched)
    });

    window.add_controller(key_controller);
}

fn focused_widget_is_listening_for_keybind_capture(window: &gtk::Window) -> bool {
    let mut widget = gtk::prelude::GtkWindowExt::focus(window);
    while let Some(current) = widget {
        if current.has_css_class(keybind_editor::KEYBIND_EDITOR_LISTENING_CSS) {
            return true;
        }
        widget = current.parent();
    }
    false
}

fn focused_widget_is_editable(window: &gtk::Window) -> bool {
    let mut widget = gtk::prelude::GtkWindowExt::focus(window);
    while let Some(current) = widget {
        if current.is::<gtk::Entry>()
            || current.is::<gtk::SearchEntry>()
            || current.is::<gtk::TextView>()
        {
            return true;
        }
        widget = current.parent();
    }
    false
}

fn focused_editable_capture_context(window: &gtk::Window) -> EditableCaptureContext {
    EditableCaptureContext {
        gtk_editable: focused_widget_is_editable(window),
    }
}

fn shortcut_blocked_by_editable(
    _command: ShortcutCommand,
    policy: EditableCapturePolicy,
    context: EditableCaptureContext,
) -> bool {
    if policy == EditableCapturePolicy::AlwaysCapture {
        return false;
    }

    context.gtk_editable
}

fn shortcut_dispatch_propagation(matched: bool) -> glib::Propagation {
    if matched {
        glib::Propagation::Stop
    } else {
        glib::Propagation::Proceed
    }
}

#[cfg(test)]
fn shortcut_command_from_key_event(
    shortcuts: &ResolvedShortcutConfig,
    keyval: gtk::gdk::Key,
    modifier: gtk::gdk::ModifierType,
) -> Option<ShortcutCommand> {
    shortcut_config::NormalizedShortcut::from_gdk_key(keyval, modifier)
        .map(|shortcut| shortcut.to_runtime_combo())
        .and_then(|combo| shortcuts.command_for_runtime_combo(&combo))
}

struct MatchedShortcut {
    command: ShortcutCommand,
    editable_capture_policy: EditableCapturePolicy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EditableCaptureContext {
    gtk_editable: bool,
}

fn shortcut_match_from_key_press(
    shortcuts: &ResolvedShortcutConfig,
    display: Option<&gtk::gdk::Display>,
    keyval: gtk::gdk::Key,
    keycode: u32,
    modifier: gtk::gdk::ModifierType,
) -> Option<MatchedShortcut> {
    shortcut_config::NormalizedShortcut::from_gdk_key_event(display, keyval, keycode, modifier)
        .map(|shortcut| shortcut.to_runtime_combo())
        .and_then(|combo| shortcuts.shortcut_for_runtime_combo(&combo))
        .map(|shortcut| MatchedShortcut {
            command: shortcut.definition.command,
            editable_capture_policy: shortcut.definition.editable_capture_policy,
        })
}

fn dispatch_shortcut_command(state: &State, command: ShortcutCommand) -> bool {
    match command {
        ShortcutCommand::NewWorkspace => {
            add_workspace(state, None);
            true
        }
        ShortcutCommand::CloseWorkspace => {
            close_workspace(state);
            true
        }
        ShortcutCommand::QuitApp => {
            let window = state.borrow().window.clone();
            window.close();
            true
        }
        ShortcutCommand::NewInstance => spawn_new_instance(state),
        ShortcutCommand::ToggleSidebar => {
            toggle_sidebar(state);
            true
        }
        ShortcutCommand::ToggleTopBar => {
            toggle_top_bar(state);
            true
        }
        ShortcutCommand::ToggleFullscreen => {
            toggle_fullscreen(state);
            true
        }
        ShortcutCommand::NextWorkspace => {
            cycle_workspace(state, 1);
            true
        }
        ShortcutCommand::PrevWorkspace => {
            cycle_workspace(state, -1);
            true
        }
        ShortcutCommand::CycleTabPrev => {
            cycle_focused_pane_tab(state, -1);
            true
        }
        ShortcutCommand::CycleTabNext => {
            cycle_focused_pane_tab(state, 1);
            true
        }
        ShortcutCommand::FocusPreviousTab => {
            navigate_tab_focus_history(state, -1);
            true
        }
        ShortcutCommand::FocusNextTab => {
            navigate_tab_focus_history(state, 1);
            true
        }
        ShortcutCommand::SplitDown => {
            split_focused_terminal(state, gtk::Orientation::Vertical);
            true
        }
        ShortcutCommand::NewTerminal => {
            add_tab_to_focused_pane(state);
            true
        }
        ShortcutCommand::SplitRight => {
            split_focused_terminal(state, gtk::Orientation::Horizontal);
            true
        }
        ShortcutCommand::SwapSurfaces => {
            if let Some((_, pane_widget)) = find_focused_pane(state) {
                pane::start_swap_in_active_terminal_tab(&pane_widget);
            }
            true
        }
        ShortcutCommand::FocusLeft => {
            focus_inner_terminal_in_direction(state, pane::TerminalFocusDirection::Left);
            true
        }
        ShortcutCommand::FocusRight => {
            focus_inner_terminal_in_direction(state, pane::TerminalFocusDirection::Right);
            true
        }
        ShortcutCommand::ActivateWorkspace1 => {
            activate_workspace_shortcut(state, 0);
            true
        }
        ShortcutCommand::ActivateWorkspace2 => {
            activate_workspace_shortcut(state, 1);
            true
        }
        ShortcutCommand::ActivateWorkspace3 => {
            activate_workspace_shortcut(state, 2);
            true
        }
        ShortcutCommand::ActivateWorkspace4 => {
            activate_workspace_shortcut(state, 3);
            true
        }
        ShortcutCommand::ActivateWorkspace5 => {
            activate_workspace_shortcut(state, 4);
            true
        }
        ShortcutCommand::ActivateWorkspace6 => {
            activate_workspace_shortcut(state, 5);
            true
        }
        ShortcutCommand::ActivateWorkspace7 => {
            activate_workspace_shortcut(state, 6);
            true
        }
        ShortcutCommand::ActivateWorkspace8 => {
            activate_workspace_shortcut(state, 7);
            true
        }
        ShortcutCommand::ActivateLastWorkspace => {
            activate_last_workspace_shortcut(state);
            true
        }
        ShortcutCommand::SurfaceFind
        | ShortcutCommand::SurfaceFindNext
        | ShortcutCommand::SurfaceFindPrevious
        | ShortcutCommand::SurfaceFindHide
        | ShortcutCommand::SurfaceUseSelectionForFind => dispatch_terminal_command(state, command),
        ShortcutCommand::TerminalClearScrollback
        | ShortcutCommand::TerminalCopy
        | ShortcutCommand::TerminalPaste
        | ShortcutCommand::TerminalIncreaseFontSize
        | ShortcutCommand::TerminalDecreaseFontSize
        | ShortcutCommand::TerminalResetFontSize => dispatch_terminal_command(state, command),
    }
}

fn apply_shortcuts_to_application(app: &adw::Application, shortcuts: &ResolvedShortcutConfig) {
    for (action_name, accels) in shortcuts.gtk_accel_entries() {
        let accel_refs: Vec<&str> = accels.iter().map(String::as_str).collect();
        app.set_accels_for_action(action_name, &accel_refs);
    }
}

fn apply_shortcut_config(state: &State, shortcuts: ResolvedShortcutConfig) {
    let (app, workspace_roots, shortcuts_rc) = {
        let mut s = state.borrow_mut();
        s.shortcuts = Rc::new(shortcuts);
        (
            s.app.clone(),
            s.workspaces
                .iter()
                .map(|ws| ws.root.clone())
                .collect::<Vec<_>>(),
            s.shortcuts.clone(),
        )
    };

    apply_shortcuts_to_application(&app, &shortcuts_rc);
    for root in workspace_roots {
        refresh_shortcut_tooltips_in_layout(&root, &shortcuts_rc);
    }
}

fn refresh_shortcut_tooltips_in_layout(widget: &gtk::Widget, shortcuts: &ResolvedShortcutConfig) {
    if let Some(paned) = widget.downcast_ref::<gtk::Paned>() {
        if let Some(start) = paned.start_child() {
            refresh_shortcut_tooltips_in_layout(&start, shortcuts);
        }
        if let Some(end) = paned.end_child() {
            refresh_shortcut_tooltips_in_layout(&end, shortcuts);
        }
        return;
    }

    pane::refresh_shortcut_tooltips(widget, shortcuts);
}

fn persist_shortcut_binding(
    state: &State,
    id: ShortcutId,
    binding: Option<shortcut_config::NormalizedShortcut>,
) -> Result<ResolvedShortcutConfig, String> {
    let updated = {
        let s = state.borrow();
        s.shortcuts
            .with_binding(id, binding)
            .map_err(|err| err.to_string())?
    };

    let Some(path) = shortcut_config::shortcuts_path() else {
        return Err("config directory unavailable".to_string());
    };

    shortcut_config::write_shortcuts(&path, &updated).map_err(|err| err.to_string())?;
    let display = {
        let s = state.borrow();
        s.stack.display()
    };
    let reloaded = shortcut_config::load_shortcuts_or_default_with_display(&path, Some(&display));
    if !reloaded.warnings.is_empty() {
        return Err(reloaded.warnings.join("; "));
    }

    apply_shortcut_config(state, reloaded.clone());
    Ok(reloaded)
}

fn adw_color_scheme_for(scheme: app_config::ColorScheme) -> adw::ColorScheme {
    match scheme {
        app_config::ColorScheme::System => adw::ColorScheme::Default,
        app_config::ColorScheme::Dark => adw::ColorScheme::ForceDark,
        app_config::ColorScheme::Light => adw::ColorScheme::ForceLight,
    }
}

fn gnome_interface_settings() -> Option<gio::Settings> {
    let schema = gio::SettingsSchemaSource::default()?.lookup(GNOME_INTERFACE_SCHEMA, true)?;
    if !schema.has_key(GNOME_COLOR_SCHEME_KEY) {
        return None;
    }

    Some(gio::Settings::new_full(
        &schema,
        None::<&gio::SettingsBackend>,
        None::<&str>,
    ))
}

fn gnome_prefers_dark_from_raw(raw: &str) -> Option<bool> {
    match raw {
        "prefer-dark" => Some(true),
        "default" | "prefer-light" => Some(false),
        _ => None,
    }
}

fn gnome_prefers_dark(settings: &gio::Settings) -> Option<bool> {
    gnome_prefers_dark_from_raw(settings.string(GNOME_COLOR_SCHEME_KEY).as_str())
}

#[cfg(test)]
fn gtk_system_prefers_dark_from_raw(raw: Option<i32>) -> Option<bool> {
    match raw {
        Some(value) if value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_DARK => Some(true),
        Some(value)
            if value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_LIGHT
                || value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_DEFAULT =>
        {
            Some(false)
        }
        Some(value) if value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_UNSUPPORTED => None,
        Some(_) => Some(false),
        None => None,
    }
}

fn resolve_system_prefers_dark(
    portal_color_scheme_preference: PortalColorSchemePreference,
    gnome_interface_settings: Option<&gio::Settings>,
) -> Option<bool> {
    resolved_system_prefers_dark(
        portal_color_scheme_preference,
        gnome_interface_settings.and_then(gnome_prefers_dark),
    )
}

fn resolved_system_prefers_dark(
    portal_color_scheme_preference: PortalColorSchemePreference,
    gnome_prefers_dark: Option<bool>,
) -> Option<bool> {
    portal_color_scheme_preference.resolved(gnome_prefers_dark)
}

fn portal_color_scheme_preference_from_response(
    response: &glib::Variant,
) -> Option<PortalColorSchemePreference> {
    let value = response.try_child_get::<glib::Variant>(0).ok().flatten()?;
    PortalColorSchemePreference::from_raw(value.try_get::<u32>().ok()?)
}

fn portal_setting_changed_preference(
    parameters: &glib::Variant,
) -> Option<PortalColorSchemePreference> {
    let (namespace, key, value) = parameters
        .try_get::<(String, String, glib::Variant)>()
        .ok()?;
    if namespace != PORTAL_APPEARANCE_NAMESPACE || key != PORTAL_COLOR_SCHEME_KEY {
        return None;
    }

    PortalColorSchemePreference::from_raw(value.try_get::<u32>().ok()?)
}

fn sync_system_prefers_dark_change(
    state: &State,
    style_manager: &adw::StyleManager,
    system_prefers_dark: &Cell<Option<bool>>,
    updated_preference: Option<bool>,
) {
    if updated_preference == system_prefers_dark.get() {
        return;
    }

    system_prefers_dark.set(updated_preference);
    sync_ghostty_color_scheme_for_config(
        style_manager,
        updated_preference,
        &state.borrow().config.borrow().appearance,
    );
}

fn sync_portal_color_scheme_preference_change(
    state: &State,
    style_manager: &adw::StyleManager,
    system_prefers_dark: &Cell<Option<bool>>,
    portal_color_scheme_preference: &Cell<PortalColorSchemePreference>,
    gnome_interface_settings: Option<&gio::Settings>,
    updated_preference: PortalColorSchemePreference,
) {
    if updated_preference == portal_color_scheme_preference.get() {
        return;
    }

    portal_color_scheme_preference.set(updated_preference);
    let resolved_preference =
        resolve_system_prefers_dark(updated_preference, gnome_interface_settings);
    sync_system_prefers_dark_change(
        state,
        style_manager,
        system_prefers_dark,
        resolved_preference,
    );
}

fn connect_portal_appearance_watch_async(
    gnome_interface_settings: Option<gio::Settings>,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) {
    gio::DBusProxy::for_bus(
        gio::BusType::Session,
        gio::DBusProxyFlags::NONE,
        None::<&gio::DBusInterfaceInfo>,
        PORTAL_DESKTOP_SERVICE,
        PORTAL_DESKTOP_PATH,
        PORTAL_SETTINGS_INTERFACE,
        None::<&gio::Cancellable>,
        move |result| {
            let Ok(proxy) = result else {
                return;
            };

            read_portal_appearance_preference_async(
                &proxy,
                gnome_interface_settings.clone(),
                state.clone(),
                style_manager.clone(),
                system_prefers_dark.clone(),
                portal_color_scheme_preference.clone(),
            );

            let subscription = connect_portal_appearance_watch(
                &proxy,
                gnome_interface_settings.clone(),
                state.clone(),
                style_manager.clone(),
                system_prefers_dark.clone(),
                portal_color_scheme_preference.clone(),
            );
            state.borrow_mut()._theme_portal_signal = subscription;
        },
    );
}

fn read_portal_appearance_preference_async(
    proxy: &gio::DBusProxy,
    gnome_interface_settings: Option<gio::Settings>,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) {
    let params = (PORTAL_APPEARANCE_NAMESPACE, PORTAL_COLOR_SCHEME_KEY).to_variant();
    proxy.call(
        "Read",
        Some(&params),
        gio::DBusCallFlags::NONE,
        PORTAL_THEME_READ_TIMEOUT_MS,
        None::<&gio::Cancellable>,
        move |result| {
            let Ok(response) = result else {
                return;
            };
            let Some(updated_preference) = portal_color_scheme_preference_from_response(&response)
            else {
                return;
            };
            sync_portal_color_scheme_preference_change(
                &state,
                &style_manager,
                system_prefers_dark.as_ref(),
                portal_color_scheme_preference.as_ref(),
                gnome_interface_settings.as_ref(),
                updated_preference,
            );
        },
    );
}

fn connect_portal_appearance_watch(
    proxy: &gio::DBusProxy,
    gnome_interface_settings: Option<gio::Settings>,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) -> Option<gio::SignalSubscription> {
    let connection = proxy.connection();
    Some(connection.subscribe_to_signal(
        Some(PORTAL_DESKTOP_SERVICE),
        Some(PORTAL_SETTINGS_INTERFACE),
        Some("SettingChanged"),
        Some(PORTAL_DESKTOP_PATH),
        Some(PORTAL_APPEARANCE_NAMESPACE),
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some(updated_preference) = portal_setting_changed_preference(signal.parameters)
            else {
                return;
            };

            sync_portal_color_scheme_preference_change(
                &state,
                &style_manager,
                system_prefers_dark.as_ref(),
                portal_color_scheme_preference.as_ref(),
                gnome_interface_settings.as_ref(),
                updated_preference,
            );
        },
    ))
}

fn connect_desktop_notification_watch_async(state: State) {
    gio::DBusProxy::for_bus(
        gio::BusType::Session,
        gio::DBusProxyFlags::NONE,
        None::<&gio::DBusInterfaceInfo>,
        FREEDESKTOP_NOTIFICATIONS_SERVICE,
        FREEDESKTOP_NOTIFICATIONS_PATH,
        FREEDESKTOP_NOTIFICATIONS_INTERFACE,
        None::<&gio::Cancellable>,
        move |result| {
            let Ok(proxy) = result else {
                return;
            };

            let token_subscription =
                connect_desktop_notification_token_watch(&proxy, state.clone());
            let action_subscription =
                connect_desktop_notification_action_watch(&proxy, state.clone());
            let closed_subscription =
                connect_desktop_notification_closed_watch(&proxy, state.clone());
            let mut s = state.borrow_mut();
            s._desktop_notification_token_signal = token_subscription;
            s._desktop_notification_action_signal = action_subscription;
            s._desktop_notification_closed_signal = closed_subscription;
        },
    );
}

fn desktop_notification_id_from_response(response: &glib::Variant) -> Option<u32> {
    response
        .try_child_get::<u32>(0)
        .ok()
        .flatten()
        .or_else(|| response.try_get::<u32>().ok())
}

fn desktop_notification_action_from_signal(parameters: &glib::Variant) -> Option<(u32, String)> {
    parameters.try_get::<(u32, String)>().ok()
}

fn desktop_notification_activation_token_from_signal(
    parameters: &glib::Variant,
) -> Option<(u32, String)> {
    parameters.try_get::<(u32, String)>().ok()
}

fn desktop_notification_closed_id_from_signal(parameters: &glib::Variant) -> Option<u32> {
    parameters.try_get::<(u32, u32)>().ok().map(|(id, _)| id)
}

fn connect_desktop_notification_token_watch(
    proxy: &gio::DBusProxy,
    state: State,
) -> Option<gio::SignalSubscription> {
    let connection = proxy.connection();
    Some(connection.subscribe_to_signal(
        Some(FREEDESKTOP_NOTIFICATIONS_SERVICE),
        Some(FREEDESKTOP_NOTIFICATIONS_INTERFACE),
        Some("ActivationToken"),
        Some(FREEDESKTOP_NOTIFICATIONS_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some((notification_id, activation_token)) =
                desktop_notification_activation_token_from_signal(signal.parameters)
            else {
                return;
            };

            let mut s = state.borrow_mut();
            if let Some(route) = s.desktop_notification_routes.get_mut(&notification_id) {
                route.activation_token = Some(activation_token);
            }
        },
    ))
}

fn connect_desktop_notification_action_watch(
    proxy: &gio::DBusProxy,
    state: State,
) -> Option<gio::SignalSubscription> {
    let connection = proxy.connection();
    Some(connection.subscribe_to_signal(
        Some(FREEDESKTOP_NOTIFICATIONS_SERVICE),
        Some(FREEDESKTOP_NOTIFICATIONS_INTERFACE),
        Some("ActionInvoked"),
        Some(FREEDESKTOP_NOTIFICATIONS_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some((notification_id, action_key)) =
                desktop_notification_action_from_signal(signal.parameters)
            else {
                return;
            };

            if action_key != "default" {
                return;
            }

            let route = {
                let mut s = state.borrow_mut();
                s.desktop_notification_routes.remove(&notification_id)
            };
            let Some(route) = route else {
                return;
            };

            activate_desktop_notification_target(
                &state,
                &route.target,
                route.activation_token.as_deref(),
            );
        },
    ))
}

fn connect_desktop_notification_closed_watch(
    proxy: &gio::DBusProxy,
    state: State,
) -> Option<gio::SignalSubscription> {
    let connection = proxy.connection();
    Some(connection.subscribe_to_signal(
        Some(FREEDESKTOP_NOTIFICATIONS_SERVICE),
        Some(FREEDESKTOP_NOTIFICATIONS_INTERFACE),
        Some("NotificationClosed"),
        Some(FREEDESKTOP_NOTIFICATIONS_PATH),
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some(notification_id) =
                desktop_notification_closed_id_from_signal(signal.parameters)
            else {
                return;
            };

            state
                .borrow_mut()
                .desktop_notification_routes
                .remove(&notification_id);
        },
    ))
}

fn activate_desktop_notification_target(
    state: &State,
    target: &DesktopNotificationTarget,
    activation_token: Option<&str>,
) {
    let (workspace_idx, row, sidebar_list, window, workspace_changed) = {
        let s = state.borrow();
        let Some((idx, workspace)) = s
            .workspaces
            .iter()
            .enumerate()
            .find(|(_, workspace)| workspace.id == target.workspace_id)
        else {
            return;
        };

        (
            idx,
            workspace.sidebar_row.clone(),
            s.sidebar_list.clone(),
            s.window.clone(),
            idx != s.active_idx,
        )
    };

    if let Some(token) = activation_token.filter(|token| !token.is_empty()) {
        window.set_startup_id(token);
    }
    window.present();
    switch_workspace(state, workspace_idx);
    sidebar_list.select_row(Some(&row));

    let state_for_focus = state.clone();
    let target_for_focus = target.clone();
    if workspace_changed {
        glib::idle_add_local_once(move || {
            glib::idle_add_local_once(move || {
                focus_desktop_notification_target(&state_for_focus, &target_for_focus);
            });
        });
    } else {
        glib::idle_add_local_once(move || {
            focus_desktop_notification_target(&state_for_focus, &target_for_focus);
        });
    }
}

fn focus_desktop_notification_target(state: &State, target: &DesktopNotificationTarget) -> bool {
    if let Some(pane_id) = target.pane_id {
        if let Some(pane_widget) = pane::find_pane_widget_by_id(pane_id) {
            if let Some(tab_id) = target.tab_id.as_deref() {
                if pane::activate_tab_in_pane(&pane_widget, tab_id) {
                    return true;
                }
            }

            if pane::focus_active_tab_in_pane(&pane_widget) {
                return true;
            }
        }
    }

    let root = {
        let s = state.borrow();
        s.workspaces
            .iter()
            .find(|workspace| workspace.id == target.workspace_id)
            .map(|workspace| workspace.root.clone())
    };

    if let Some(root) = root {
        focus_workspace_entrypoint(&root);
        return true;
    }

    false
}

fn connect_gnome_appearance_watch(
    settings: &gio::Settings,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) -> glib::SignalHandlerId {
    settings.connect_changed(Some(GNOME_COLOR_SCHEME_KEY), move |settings, _| {
        let updated_preference =
            resolve_system_prefers_dark(portal_color_scheme_preference.get(), Some(settings));
        sync_system_prefers_dark_change(
            &state,
            &style_manager,
            system_prefers_dark.as_ref(),
            updated_preference,
        );
    })
}

fn ghostty_prefers_dark(
    scheme: app_config::ColorScheme,
    system_prefers_dark: Option<bool>,
    fallback_dark: bool,
) -> bool {
    match scheme {
        app_config::ColorScheme::Dark => true,
        app_config::ColorScheme::Light => false,
        app_config::ColorScheme::System => system_prefers_dark.unwrap_or(fallback_dark),
    }
}

fn sync_ghostty_color_scheme_for_config(
    style_manager: &adw::StyleManager,
    system_prefers_dark: Option<bool>,
    appearance: &app_config::AppearanceConfig,
) {
    let dark = ghostty_prefers_dark(
        appearance.ghostty_color_scheme,
        system_prefers_dark,
        style_manager.is_dark(),
    );
    crate::terminal::sync_color_scheme(dark);
}

fn apply_appearance(
    style_manager: &adw::StyleManager,
    system_prefers_dark: Option<bool>,
    appearance: &app_config::AppearanceConfig,
) {
    style_manager.set_color_scheme(adw_color_scheme_for(appearance.color_scheme));
    sync_ghostty_color_scheme_for_config(style_manager, system_prefers_dark, appearance);
}

fn activate_workspace_shortcut(state: &State, idx: usize) {
    let row_and_list = {
        let s = state.borrow();
        s.workspaces
            .get(idx)
            .map(|ws| (idx, ws.sidebar_row.clone(), s.sidebar_list.clone()))
    };

    if let Some((idx, row, list)) = row_and_list {
        switch_workspace(state, idx);
        list.select_row(Some(&row));
    }
}

fn activate_last_workspace_shortcut(state: &State) {
    let last_idx = {
        let s = state.borrow();
        if s.workspaces.is_empty() {
            return;
        }
        s.workspaces.len() - 1
    };
    activate_workspace_shortcut(state, last_idx);
}

// ---------------------------------------------------------------------------
// Sidebar row
// ---------------------------------------------------------------------------

fn build_sidebar_row(
    name: &str,
    folder_path: Option<&str>,
) -> (
    gtk::ListBoxRow,
    gtk::Label,
    gtk::Label,
    gtk::Button,
    gtk::Button,
    gtk::Label,
    gtk::Label,
) {
    let name_label = gtk::Label::builder()
        .label(name)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    name_label.add_css_class("ghostdeck-ws-name");

    let favorite_button = gtk::Button::builder()
        .icon_name("ghostdeck-star-symbolic")
        .build();
    favorite_button
        .child()
        .and_downcast::<gtk::Image>()
        .expect("favorite button image")
        .set_pixel_size(18);
    favorite_button.add_css_class("flat");
    favorite_button.add_css_class("ghostdeck-ws-star-btn");
    favorite_button.set_focus_on_click(false);
    favorite_button.set_valign(gtk::Align::Center);
    favorite_button.set_halign(gtk::Align::End);
    favorite_button.set_tooltip_text(Some("Favorite workspace"));

    let path_label = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    path_label.add_css_class("ghostdeck-ws-path");
    if let Some(p) = folder_path {
        path_label.set_label(&abbreviate_path(p));
        path_label.set_tooltip_text(Some(p));
        path_label.set_visible(true);
    } else {
        path_label.set_visible(false);
    }

    let details = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .hexpand(true)
        .valign(gtk::Align::Center)
        .build();
    details.append(&name_label);
    details.append(&path_label);

    let bell = gtk::Image::builder()
        .icon_name("ghostdeck-bell-symbolic")
        .pixel_size(18)
        .accessible_role(gtk::AccessibleRole::Presentation)
        .build();
    bell.add_css_class("ghostdeck-ws-bell");
    let attention_badge = gtk::Label::new(None);
    attention_badge.add_css_class("ghostdeck-ws-badge");
    attention_badge.set_halign(gtk::Align::End);
    attention_badge.set_valign(gtk::Align::Start);
    attention_badge.set_visible(false);
    let bell_overlay = gtk::Overlay::new();
    bell_overlay.set_child(Some(&bell));
    bell_overlay.add_overlay(&attention_badge);
    let bell_button = gtk::Button::new();
    bell_button.add_css_class("flat");
    bell_button.add_css_class("ghostdeck-ws-bell-btn");
    bell_button.set_child(Some(&bell_overlay));
    bell_button.set_focus_on_click(false);
    bell_button.set_valign(gtk::Align::Center);
    bell_button.set_sensitive(false);
    bell_button.set_tooltip_text(Some("Dismiss all alerts in this workspace"));
    bell_button.update_property(&[gtk::accessible::Property::Label(
        "Dismiss all alerts in this workspace",
    )]);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    actions.set_valign(gtk::Align::Center);
    actions.append(&bell_button);
    actions.append(&favorite_button);

    let avatar = gtk::Label::new(None);
    avatar.add_css_class("ghostdeck-ws-avatar");
    // Compact mode hides the bell, so mirror its tab count onto the avatar.
    let avatar_badge = gtk::Label::builder()
        .halign(gtk::Align::End)
        .valign(gtk::Align::Start)
        .css_classes(["ghostdeck-ws-badge", "ghostdeck-ws-avatar-badge"])
        .build();
    for property in ["label", "visible"] {
        attention_badge
            .bind_property(property, &avatar_badge, property)
            .sync_create()
            .build();
    }
    let avatar_slot = gtk::Overlay::builder()
        .child(&avatar)
        .hexpand(true)
        .halign(gtk::Align::Center)
        .visible(false)
        .build();
    avatar_slot.add_overlay(&avatar_badge);

    let content = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    content.add_css_class("ghostdeck-sidebar-row-box");
    content.append(&avatar_slot);
    content.append(&details);
    content.append(&actions);

    let row = gtk::ListBoxRow::new();
    row.set_child(Some(&content));

    (
        row,
        name_label,
        avatar,
        favorite_button,
        bell_button,
        path_label,
        attention_badge,
    )
}

/// Abbreviate a path by replacing the home directory with ~.
fn abbreviate_path(path: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy();
        if path.starts_with(home_str.as_ref()) {
            return format!("~{}", &path[home_str.len()..]);
        }
    }
    path.to_string()
}

// ---------------------------------------------------------------------------
// Workspace management
// ---------------------------------------------------------------------------

fn favorites_prefix_len(flags: &[bool]) -> usize {
    flags.iter().take_while(|is_favorite| **is_favorite).count()
}

fn tab_drag_workspace_seed(
    source: WorkspaceSeedSource,
    title: &str,
    tab_cwd: Option<String>,
) -> TabDragWorkspaceSeed {
    let name = {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            "Workspace".to_string()
        } else {
            trimmed.to_string()
        }
    };
    let cwd = tab_cwd
        .clone()
        .or_else(|| source.workspace_folder_path.clone())
        .or(source.workspace_cwd.clone());
    let folder_path = tab_cwd
        .filter(|cwd| !cwd.trim().is_empty())
        .or(source.workspace_folder_path)
        .filter(|path| !path.trim().is_empty());

    TabDragWorkspaceSeed {
        name,
        cwd,
        folder_path,
    }
}

fn next_active_workspace_index(
    remaining_workspace_ids: &[&str],
    preferred_active_workspace_id: Option<&str>,
    removed_idx: usize,
) -> usize {
    if remaining_workspace_ids.is_empty() {
        return 0;
    }
    if let Some(preferred_id) = preferred_active_workspace_id {
        if let Some(idx) = remaining_workspace_ids
            .iter()
            .position(|workspace_id| *workspace_id == preferred_id)
        {
            return idx;
        }
    }
    removed_idx.min(remaining_workspace_ids.len() - 1)
}

fn show_workspace_context_menu(state: &State, workspace_id: &str, row: &gtk::ListBoxRow) {
    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    menu_box.set_margin_top(4);
    menu_box.set_margin_bottom(4);
    menu_box.set_margin_start(4);
    menu_box.set_margin_end(4);

    let rename_btn = gtk::Button::with_label("Rename");
    rename_btn.add_css_class("flat");
    let delete_btn = gtk::Button::with_label("Delete");
    delete_btn.add_css_class("flat");
    delete_btn.add_css_class("destructive-action");

    menu_box.append(&rename_btn);
    menu_box.append(&delete_btn);

    let popover = gtk::Popover::new();
    popover.set_child(Some(&menu_box));
    popover.set_parent(row);
    popover.set_position(gtk::PositionType::Right);

    {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.clone();
        rename_btn.connect_clicked(move |_| {
            pop.popdown();
            begin_workspace_inline_rename(&state, &ws_id);
        });
    }
    {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.clone();
        delete_btn.connect_clicked(move |_| {
            pop.popdown();
            request_workspace_close_confirmation(&state, &ws_id);
        });
    }
    {
        popover.connect_closed(move |p| {
            p.unparent();
        });
    }

    popover.popup();
}

fn clamp_workspace_insert_index_for_pinning(
    favorite_flags_after_removal: &[bool],
    moving_is_favorite: bool,
    proposed_index: usize,
) -> usize {
    let favorites_top = favorites_prefix_len(favorite_flags_after_removal);
    if moving_is_favorite {
        proposed_index.min(favorites_top)
    } else {
        proposed_index.max(favorites_top)
    }
}

fn sync_sidebar_row_order(state: &mut AppState) {
    while let Some(child) = state.sidebar_list.first_child() {
        state.sidebar_list.remove(&child);
    }
    for workspace in &state.workspaces {
        state.sidebar_list.append(&workspace.sidebar_row);
    }
    sync_sidebar_rows(state);
}

fn set_workspace_favorite_visual(workspace: &Workspace) {
    let icon = if workspace.favorite {
        "ghostdeck-star-filled-symbolic"
    } else {
        "ghostdeck-star-symbolic"
    };
    workspace.favorite_button.set_icon_name(icon);
    if workspace.favorite {
        workspace
            .favorite_button
            .add_css_class("ghostdeck-ws-star-btn-active");
    } else {
        workspace
            .favorite_button
            .remove_css_class("ghostdeck-ws-star-btn-active");
    }
}

/// Find an active rename Entry in the sidebar (if any).
fn find_active_rename_entry(sidebar_list: &gtk::ListBox) -> Option<gtk::Entry> {
    fn find_entry(widget: &gtk::Widget) -> Option<gtk::Entry> {
        if let Some(entry) = widget.downcast_ref::<gtk::Entry>() {
            return Some(entry.clone());
        }
        let mut child = widget.first_child();
        while let Some(c) = child {
            if let Some(entry) = find_entry(&c) {
                return Some(entry);
            }
            child = c.next_sibling();
        }
        None
    }
    let mut row = sidebar_list.first_child();
    while let Some(r) = row {
        if let Some(entry) = find_entry(&r) {
            return Some(entry);
        }
        row = r.next_sibling();
    }
    None
}

/// Find any active rename Entry in the sidebar and trigger its activate signal to commit.
fn commit_any_active_rename(sidebar_list: &gtk::ListBox) {
    let mut row = sidebar_list.first_child();
    while let Some(r) = row {
        // Walk into the row's children to find a gtk::Entry
        fn find_entry(widget: &gtk::Widget) -> Option<gtk::Entry> {
            if let Some(entry) = widget.downcast_ref::<gtk::Entry>() {
                return Some(entry.clone());
            }
            let mut child = widget.first_child();
            while let Some(c) = child {
                if let Some(entry) = find_entry(&c) {
                    return Some(entry);
                }
                child = c.next_sibling();
            }
            None
        }
        if let Some(entry) = find_entry(&r) {
            entry.emit_activate();
            return;
        }
        row = r.next_sibling();
    }
}

fn begin_workspace_inline_rename(state: &State, workspace_id: &str) {
    let (label, current_name) = {
        let s = state.borrow();
        let Some(workspace) = s
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
        else {
            return;
        };
        (workspace.name_label.clone(), workspace.name.clone())
    };

    let Some(parent) = label.parent().and_then(|p| p.downcast::<gtk::Box>().ok()) else {
        return;
    };

    // Avoid stacking multiple rename entries if the user right-clicks repeatedly.
    let mut child = parent.first_child();
    while let Some(widget) = child {
        if widget.is::<gtk::Entry>() {
            return;
        }
        child = widget.next_sibling();
    }

    let entry = gtk::Entry::builder()
        .text(&current_name)
        .hexpand(true)
        .build();
    for css_class in WORKSPACE_RENAME_ENTRY_CSS_CLASSES {
        entry.add_css_class(css_class);
    }

    // The compact sidebar hides the name, so edit it in a popover instead.
    let popover = state.borrow().sidebar_compact.then(|| {
        let popover = gtk::Popover::builder()
            .child(&entry)
            .position(gtk::PositionType::Right)
            .build();
        popover.set_parent(&parent.parent().unwrap_or_else(|| parent.clone().upcast()));
        popover
    });
    match &popover {
        Some(popover) => popover.popup(),
        None => {
            label.set_visible(false);
            parent.insert_child_after(&entry, Some(&label));
        }
    }
    entry.grab_focus();
    entry.select_region(0, -1);

    let commit_guard = Rc::new(std::cell::Cell::new(false));
    let state_for_commit = state.clone();
    let workspace_id = workspace_id.to_string();
    let label_for_commit = label.clone();
    let parent_for_commit = parent.clone();
    let commit = {
        let commit_guard = commit_guard.clone();
        move |entry: &gtk::Entry| {
            if commit_guard.get() {
                return;
            }
            commit_guard.set(true);

            let next_name = entry.text().trim().to_string();
            if !next_name.is_empty() {
                label_for_commit.set_label(&next_name);
                if let Some(workspace) = state_for_commit
                    .borrow_mut()
                    .workspaces
                    .iter_mut()
                    .find(|workspace| workspace.id == workspace_id)
                {
                    workspace.name = next_name;
                }
                // Shared borrow: syncing can close the popover, whose handler reads state.
                sync_sidebar_rows(&state_for_commit.borrow());
                request_session_save(&state_for_commit);
            }

            match entry.ancestor(gtk::Popover::static_type()) {
                Some(popover) => popover.downcast::<gtk::Popover>().unwrap().popdown(),
                None => {
                    label_for_commit.set_visible(true);
                    parent_for_commit.remove(entry);
                }
            }
        }
    };

    // Dropping the focused entry hands focus to the sidebar list, which selects
    // (switches to) the row that receives it, so hand it to the terminal first.
    let focus_terminal = {
        let state = state.clone();
        move || {
            let root = state.borrow().active_workspace().map(|ws| ws.root.clone());
            root.iter().for_each(focus_workspace_entrypoint);
        }
    };
    {
        let (commit, focus_terminal) = (commit.clone(), focus_terminal.clone());
        entry.connect_activate(move |entry| {
            focus_terminal();
            commit(entry);
        });
    }
    // On Wayland the popover grabs keyboard focus from the window, so a focus-leave
    // commit would fire as soon as it opens; commit when it closes instead.
    if let Some(popover) = popover {
        let entry = entry.clone();
        popover.connect_closed(move |popover| {
            focus_terminal();
            commit(&entry);
            let popover = popover.clone();
            glib::idle_add_local_once(move || popover.unparent());
        });
    } else {
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(move |controller| {
            if let Some(widget) = controller.widget() {
                if let Some(entry) = widget.downcast_ref::<gtk::Entry>() {
                    commit(entry);
                }
            }
        });
        entry.add_controller(focus);
    }
}

fn reorder_workspace_by_id(
    state: &State,
    source_id: &str,
    target_id: &str,
    drop_below: bool,
) -> bool {
    let (sidebar_list, row_to_select) = {
        let mut s = state.borrow_mut();
        let Some(source_idx) = s
            .workspaces
            .iter()
            .position(|workspace| workspace.id == source_id)
        else {
            return false;
        };
        let Some(target_idx) = s
            .workspaces
            .iter()
            .position(|workspace| workspace.id == target_id)
        else {
            return false;
        };
        if source_idx == target_idx {
            return false;
        }

        let active_workspace_id = s.active_workspace().map(|workspace| workspace.id.clone());
        let moving_workspace = s.workspaces.remove(source_idx);
        let Some(target_idx_after_removal) = s
            .workspaces
            .iter()
            .position(|workspace| workspace.id == target_id)
        else {
            s.workspaces.insert(source_idx, moving_workspace);
            return false;
        };

        // Insert after the target when dropping on the bottom half
        let raw_insert_idx = if drop_below {
            target_idx_after_removal + 1
        } else {
            target_idx_after_removal
        };

        let favorite_flags: Vec<bool> = s
            .workspaces
            .iter()
            .map(|workspace| workspace.favorite)
            .collect();
        let insert_idx = clamp_workspace_insert_index_for_pinning(
            &favorite_flags,
            moving_workspace.favorite,
            raw_insert_idx,
        );
        s.workspaces.insert(insert_idx, moving_workspace);

        if let Some(active_workspace_id) = active_workspace_id {
            if let Some(new_active_idx) = s
                .workspaces
                .iter()
                .position(|workspace| workspace.id == active_workspace_id)
            {
                s.active_idx = new_active_idx;
            }
        }

        sync_sidebar_row_order(&mut s);
        let row_to_select = s
            .workspaces
            .get(s.active_idx)
            .map(|workspace| workspace.sidebar_row.clone());
        (s.sidebar_list.clone(), row_to_select)
    };

    if let Some(row) = row_to_select {
        sidebar_list.select_row(Some(&row));
    }
    request_session_save(state);

    true
}

fn toggle_workspace_favorite(state: &State, workspace_id: &str) {
    let (sidebar_list, row_to_select) = {
        let mut s = state.borrow_mut();
        let Some(idx) = s
            .workspaces
            .iter()
            .position(|workspace| workspace.id == workspace_id)
        else {
            return;
        };

        let active_workspace_id = s.active_workspace().map(|workspace| workspace.id.clone());
        s.workspaces[idx].favorite = !s.workspaces[idx].favorite;
        set_workspace_favorite_visual(&s.workspaces[idx]);

        let workspace = s.workspaces.remove(idx);
        let favorite_flags: Vec<bool> = s
            .workspaces
            .iter()
            .map(|candidate| candidate.favorite)
            .collect();
        let insert_idx = favorites_prefix_len(&favorite_flags);
        s.workspaces.insert(insert_idx, workspace);

        if let Some(active_workspace_id) = active_workspace_id {
            if let Some(new_active_idx) = s
                .workspaces
                .iter()
                .position(|workspace| workspace.id == active_workspace_id)
            {
                s.active_idx = new_active_idx;
            }
        }

        sync_sidebar_row_order(&mut s);
        let row_to_select = s
            .workspaces
            .get(s.active_idx)
            .map(|workspace| workspace.sidebar_row.clone());
        (s.sidebar_list.clone(), row_to_select)
    };

    if let Some(row) = row_to_select {
        sidebar_list.select_row(Some(&row));
    }
    request_session_save(state);
}

fn handle_tab_drop_to_workspace(state: &State, target_workspace_id: &str, payload: &str) -> bool {
    let Some((pane_id, tab_id)) = payload.split_once(':') else {
        return false;
    };
    let Ok(source_pane_id) = pane_id.parse::<u32>() else {
        return false;
    };
    let Some(source_pane) = pane::find_pane_widget_by_id(source_pane_id) else {
        return false;
    };

    let target_pane = {
        let app_state = state.borrow();
        let Some(workspace) = app_state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == target_workspace_id)
        else {
            return false;
        };
        workspace.root.clone()
    };

    pane::move_tab_to_pane(&source_pane, tab_id, &target_pane)
}

fn create_workspace_for_tab(state: &State, payload: &str) -> bool {
    let Some((pane_id, tab_id)) = payload.split_once(':') else {
        return false;
    };
    let Ok(source_pane_id) = pane_id.parse::<u32>() else {
        return false;
    };
    let Some(source_pane) = pane::find_pane_widget_by_id(source_pane_id) else {
        return false;
    };

    let Some(title) = pane::tab_title(&source_pane, tab_id) else {
        return false;
    };
    let tab_cwd = pane::tab_working_directory(&source_pane, tab_id);
    let seed = {
        let app_state = state.borrow();
        let source = app_state
            .workspace_for_widget(&source_pane)
            .map(|workspace| WorkspaceSeedSource {
                workspace_cwd: workspace.cwd.borrow().clone(),
                workspace_folder_path: workspace.folder_path.clone(),
            })
            .unwrap_or(WorkspaceSeedSource {
                workspace_cwd: None,
                workspace_folder_path: None,
            });
        tab_drag_workspace_seed(source, &title, tab_cwd)
    };
    let previous_active_workspace_id = {
        let app_state = state.borrow();
        app_state
            .active_workspace()
            .map(|workspace| workspace.id.clone())
    };

    let shortcuts = {
        let app_state = state.borrow();
        app_state.shortcuts.clone()
    };
    let new_workspace_id = uuid::Uuid::new_v4().to_string();
    let stack_name = format!("ws-{new_workspace_id}");
    let pane = create_pane_for_workspace(
        state,
        &shortcuts,
        &new_workspace_id,
        seed.cwd.as_deref(),
        None,
        true,
    );
    let root = pane.clone().upcast::<gtk::Widget>();

    let (row, name_label, avatar, favorite_button, bell_button, path_label, attention_badge) =
        build_sidebar_row(&seed.name, seed.folder_path.as_deref());
    let row_clone = row.clone();
    {
        let mut app_state = state.borrow_mut();
        app_state.stack.add_named(&root, Some(&stack_name));
        app_state.sidebar_list.append(&row);
        install_workspace_row_interactions(
            state,
            &new_workspace_id,
            &row,
            &favorite_button,
            &bell_button,
        );

        app_state.workspaces.push(Workspace {
            id: new_workspace_id.clone(),
            name: seed.name.clone(),
            root: root.clone().upcast(),
            sidebar_row: row,
            name_label,
            avatar,
            favorite_button,
            bell_button,
            attention_badge,
            favorite: false,
            cwd: Rc::new(RefCell::new(seed.cwd.clone())),
            folder_path: seed.folder_path.clone(),
            path_label,
        });
        sync_sidebar_rows(&app_state);
        app_state.active_idx = app_state.workspaces.len() - 1;
        app_state.stack.set_visible_child_name(&stack_name);
    }

    {
        let sidebar_list = state.borrow().sidebar_list.clone();
        sidebar_list.select_row(Some(&row_clone));
    }

    if pane::move_tab_to_pane(&source_pane, tab_id, &pane.clone().upcast()) {
        request_session_save(state);
        return true;
    }
    close_workspace_by_id_internal(
        state,
        &new_workspace_id,
        false,
        previous_active_workspace_id.as_deref(),
    );
    false
}

fn install_workspace_row_interactions(
    state: &State,
    workspace_id: &str,
    row: &gtk::ListBoxRow,
    favorite_button: &gtk::Button,
    bell_button: &gtk::Button,
) {
    {
        let state = state.clone();
        let workspace_id = workspace_id.to_string();
        bell_button.connect_clicked(move |_| {
            let root = state
                .borrow()
                .workspaces
                .iter()
                .find(|ws| ws.id == workspace_id)
                .map(|ws| ws.root.clone());
            if let Some(root) = root {
                pane::dismiss_workspace_attention(&root);
                refresh_workspace_attention(&state, &workspace_id);
                request_session_save(&state);
            }
        });
    }
    let right_click = gtk::GestureClick::new();
    right_click.set_button(3);
    {
        let state = state.clone();
        let workspace_id = workspace_id.to_string();
        let r = row.clone();
        right_click.connect_pressed(move |_, _, _, _| {
            show_workspace_context_menu(&state, &workspace_id, &r);
        });
    }
    row.add_controller(right_click);

    let drag_source = gtk::DragSource::new();
    drag_source.set_actions(gtk::gdk::DragAction::MOVE);
    {
        let workspace_id = workspace_id.to_string();
        drag_source.connect_prepare(move |_, _, _| {
            let payload = glib::Value::from(&workspace_id);
            Some(gtk::gdk::ContentProvider::for_value(&payload))
        });
    }
    {
        let state = state.clone();
        let row = row.clone();
        let workspace_id = workspace_id.to_string();
        drag_source.connect_drag_begin(move |source, _| {
            let mut s = state.borrow_mut();
            s.workspace_dragging = Some(workspace_id.clone());
            set_new_workspace_button_mode(&s.new_ws_btn, true);
            drop(s);
            pane::set_workspace_dragging_all(true);
            let icon = gtk::WidgetPaintable::new(Some(&row));
            source.set_icon(Some(&icon), 0, 0);
        });
    }
    {
        let state = state.clone();
        drag_source.connect_drag_end(move |_, _, _| {
            let mut s = state.borrow_mut();
            s.workspace_dragging = None;
            set_new_workspace_button_mode(&s.new_ws_btn, false);
            pane::set_workspace_dragging_all(false);
        });
    }
    row.add_controller(drag_source);

    let drop_target = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
    drop_target.set_preload(true);
    let hover_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let drop_handled = Rc::new(Cell::new(false));
    {
        let r = row.clone();
        let state = state.clone();
        let hover_timer = hover_timer.clone();
        let target_workspace_id = workspace_id.to_string();
        let drop_handled = drop_handled.clone();
        drop_target.connect_motion(move |_, _x, y| {
            drop_handled.set(false);
            let h = r.height() as f64;
            r.remove_css_class("ghostdeck-drop-above");
            r.remove_css_class("ghostdeck-drop-below");
            r.remove_css_class("ghostdeck-tab-drop-target");

            let dragged_workspace = state.borrow().workspace_dragging.clone();
            match dragged_workspace {
                Some(ref dragged_workspace_id) if dragged_workspace_id != &target_workspace_id => {
                    if y < h / 2.0 {
                        r.add_css_class("ghostdeck-drop-above");
                    } else {
                        r.add_css_class("ghostdeck-drop-below");
                    }
                }
                None => {
                    r.add_css_class("ghostdeck-tab-drop-target");
                }
                _ => {}
            }

            if hover_timer.borrow().is_none() {
                let state = state.clone();
                let target_workspace_id = target_workspace_id.clone();
                let hover_timer = hover_timer.clone();
                let drop_handled = drop_handled.clone();
                let timer_for_callback = hover_timer.clone();
                let source = glib::timeout_add_local_once(
                    std::time::Duration::from_millis(500),
                    move || {
                        *timer_for_callback.borrow_mut() = None;
                        if drop_handled.get() {
                            return;
                        }
                        let (target_idx, sidebar_row, sidebar_list) = {
                            let app_state = state.borrow();
                            let idx = app_state
                                .workspaces
                                .iter()
                                .position(|workspace| workspace.id == target_workspace_id);
                            let sidebar_row = idx.and_then(|idx| {
                                app_state
                                    .workspaces
                                    .get(idx)
                                    .map(|workspace| workspace.sidebar_row.clone())
                            });
                            (idx, sidebar_row, app_state.sidebar_list.clone())
                        };
                        if let Some(target_idx) = target_idx {
                            switch_workspace(&state, target_idx);
                        }
                        if let Some(sidebar_row) = sidebar_row {
                            sidebar_list.select_row(Some(&sidebar_row));
                        }
                    },
                );
                *hover_timer.borrow_mut() = Some(source);
            }
            gtk::gdk::DragAction::MOVE
        });
    }
    {
        let r = row.clone();
        let hover_timer = hover_timer.clone();
        drop_target.connect_leave(move |_| {
            r.remove_css_class("ghostdeck-drop-above");
            r.remove_css_class("ghostdeck-drop-below");
            r.remove_css_class("ghostdeck-tab-drop-target");
            if let Some(source) = hover_timer.borrow_mut().take() {
                source.remove();
            }
        });
    }
    {
        let state = state.clone();
        let target_workspace_id = workspace_id.to_string();
        let r = row.clone();
        let hover_timer = hover_timer.clone();
        let drop_handled = drop_handled.clone();
        drop_target.connect_drop(move |_dt, value, _, y| {
            drop_handled.set(true);
            r.remove_css_class("ghostdeck-drop-above");
            r.remove_css_class("ghostdeck-drop-below");
            r.remove_css_class("ghostdeck-tab-drop-target");
            if let Some(source) = hover_timer.borrow_mut().take() {
                source.remove();
            }
            if let Ok(payload) = value.get::<String>() {
                if payload.contains(':') {
                    return handle_tab_drop_to_workspace(&state, &target_workspace_id, &payload);
                }
                let drop_below = y >= r.height() as f64 / 2.0;
                if payload != target_workspace_id {
                    return reorder_workspace_by_id(
                        &state,
                        &payload,
                        &target_workspace_id,
                        drop_below,
                    );
                }
            }
            false
        });
    }
    row.add_controller(drop_target);

    {
        let state = state.clone();
        let workspace_id = workspace_id.to_string();
        favorite_button.connect_clicked(move |_| {
            toggle_workspace_favorite(&state, &workspace_id);
        });
    }
}

fn add_workspace(state: &State, _working_directory: Option<&str>) {
    show_workspace_path_dialog(state);
}

fn active_window(state: &State) -> Option<gtk::Window> {
    let s = state.borrow();
    s.stack
        .root()
        .and_then(|root| root.downcast::<gtk::Window>().ok())
}

fn show_workspace_path_dialog(state: &State) {
    let dialog = gtk::Window::builder()
        .title("Open Folder as Workspace")
        .modal(true)
        .default_width(520)
        .build();
    if let Some(window) = active_window(state) {
        dialog.set_transient_for(Some(&window));
    }

    let default_folder = dirs::home_dir()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));
    let entry = gtk::Entry::builder()
        .text(default_folder.to_string_lossy())
        .hexpand(true)
        .activates_default(true)
        .build();
    let browse_button = gtk::Button::with_label("Browse...");
    let error_label = gtk::Label::builder()
        .halign(gtk::Align::Start)
        .visible(false)
        .wrap(true)
        .build();
    error_label.add_css_class("error");

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();

    let path_row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    path_row.append(&entry);
    path_row.append(&browse_button);
    content.append(&path_row);
    content.append(&error_label);

    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .halign(gtk::Align::End)
        .spacing(8)
        .build();
    let cancel_button = gtk::Button::with_label("Cancel");
    let open_button = gtk::Button::with_label("Open");
    open_button.add_css_class("suggested-action");
    buttons.append(&cancel_button);
    buttons.append(&open_button);
    content.append(&buttons);
    dialog.set_child(Some(&content));

    entry.grab_focus();
    entry.select_region(0, -1);
    let state_for_open = state.clone();
    let entry_for_open = entry.clone();
    let error_label_for_open = error_label.clone();
    let dialog_for_open = dialog.clone();
    open_button.connect_clicked(move |_| {
        match validate_workspace_folder_input(entry_for_open.text().as_str()) {
            Ok(selection) => {
                create_workspace_with_folder(
                    &state_for_open,
                    &selection.name,
                    selection.path_text.as_str(),
                );
                dialog_for_open.close();
            }
            Err(message) => {
                error_label_for_open.set_label(&message);
                error_label_for_open.set_visible(true);
                entry_for_open.grab_focus();
            }
        }
    });

    let open_button_for_entry = open_button.clone();
    entry.connect_activate(move |_| {
        open_button_for_entry.emit_clicked();
    });

    let entry_for_browse = entry.clone();
    let error_label_for_browse = error_label.clone();
    let browse_button_for_browse = browse_button.clone();
    let transient_for_browse = active_window(state);
    browse_button.connect_clicked(move |_| {
        error_label_for_browse.set_visible(false);
        browse_button_for_browse.set_sensitive(false);

        let picker = gtk::FileDialog::builder()
            .title("Choose Workspace Folder")
            .accept_label("Choose")
            .modal(true)
            .build();

        if let Ok(selection) = validate_workspace_folder_input(entry_for_browse.text().as_str()) {
            picker.set_initial_folder(Some(&gio::File::for_path(selection.path_text)));
        }

        let entry_for_result = entry_for_browse.clone();
        let error_label_for_result = error_label_for_browse.clone();
        let browse_button_for_result = browse_button_for_browse.clone();
        picker.select_folder(
            transient_for_browse.as_ref(),
            None::<&gio::Cancellable>,
            move |result| {
                browse_button_for_result.set_sensitive(true);
                match result {
                    Ok(file) => {
                        if let Some(path) = file.path() {
                            entry_for_result.set_text(&path.to_string_lossy());
                            entry_for_result.grab_focus();
                            entry_for_result.set_position(-1);
                        }
                    }
                    Err(err) if is_workspace_picker_cancel(&err) => {}
                    Err(err) => {
                        error_label_for_result.set_label(&format!("Folder picker failed: {err}"));
                        error_label_for_result.set_visible(true);
                    }
                }
            },
        );
    });

    let dialog_for_cancel = dialog.clone();
    cancel_button.connect_clicked(move |_| {
        dialog_for_cancel.close();
    });

    dialog.present();
}

fn is_workspace_picker_cancel(err: &glib::Error) -> bool {
    matches!(
        err.kind::<gtk::DialogError>(),
        Some(gtk::DialogError::Cancelled | gtk::DialogError::Dismissed)
    )
}

#[derive(Debug)]
struct WorkspaceFolderSelection {
    name: String,
    path_text: String,
}

fn validate_workspace_folder_input(input: &str) -> Result<WorkspaceFolderSelection, String> {
    let home_dir = dirs::home_dir();
    let current_dir = std::env::current_dir().ok();
    validate_workspace_folder_input_with_dirs(input, home_dir.as_deref(), current_dir.as_deref())
}

fn validate_workspace_folder_input_with_dirs(
    input: &str,
    home_dir: Option<&Path>,
    current_dir: Option<&Path>,
) -> Result<WorkspaceFolderSelection, String> {
    let path = workspace_folder_path_from_input(input, home_dir, current_dir)?;
    let metadata =
        std::fs::metadata(&path).map_err(|err| format!("Cannot open {}: {err}", path.display()))?;
    if !metadata.is_dir() {
        return Err(format!("{} is not a folder", path.display()));
    }

    let path_text = path.to_string_lossy().to_string();
    let name = path
        .file_name()
        .map(|segment| segment.to_string_lossy().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path_text.clone());
    Ok(WorkspaceFolderSelection { name, path_text })
}

fn workspace_folder_path_from_input(
    input: &str,
    home_dir: Option<&Path>,
    current_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Enter a folder path".to_string());
    }

    let expanded = if trimmed == "~" {
        home_dir
            .ok_or_else(|| "Home directory is unavailable".to_string())?
            .to_path_buf()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        home_dir
            .ok_or_else(|| "Home directory is unavailable".to_string())?
            .join(rest)
    } else {
        PathBuf::from(trimmed)
    };

    if expanded.is_absolute() {
        Ok(expanded)
    } else if let Some(current_dir) = current_dir {
        Ok(current_dir.join(expanded))
    } else {
        Err("Current directory is unavailable".to_string())
    }
}

fn create_workspace_with_folder(state: &State, name: &str, folder_path: &str) {
    let mut pane = PaneState::fallback(Some(folder_path));
    // This is a new terminal, not a legacy tab restored at app startup.
    pane.tabs[0].started_at = Some(glib::real_time() / 1_000_000);
    let workspace = WorkspaceState {
        id: None,
        name: name.to_string(),
        favorite: false,
        cwd: Some(folder_path.to_string()),
        folder_path: Some(folder_path.to_string()),
        layout: LayoutNodeState::Pane(pane),
    };
    add_workspace_from_state(state, &workspace);
    request_session_save(state);
}

fn dispatch_control_command(command: ControlCommand) {
    CONTROL_STATE.with(|slot| {
        let state = slot.borrow().clone();
        if let Some(state) = state {
            handle_control_command(&state, command);
        } else {
            command.respond(Err(crate::control_bridge::BridgeError::internal(
                "control bridge not initialized",
            )));
        }
    });
}

fn handle_control_command(state: &State, command: ControlCommand) {
    match command {
        ControlCommand::Identify { caller, reply } => {
            let result = {
                let focused = focused_surface_payload(state).unwrap_or(serde_json::Value::Null);
                serde_json::json!({
                    "name": "ghostdeck-control",
                    "protocol": "v1+v2",
                    "version": env!("CARGO_PKG_VERSION"),
                    "focused": focused,
                    "caller": caller.unwrap_or_else(|| focused.clone()),
                })
            };
            let _ = reply.send(Ok(result));
        }
        ControlCommand::CurrentWorkspace { reply } => {
            let result = {
                let app_state = state.borrow();
                workspace_payload(&app_state, app_state.active_idx)
            };
            let _ = reply.send(result.ok_or_else(|| {
                crate::control_bridge::BridgeError::not_found("no active workspace")
            }));
        }
        ControlCommand::ListWorkspaces { reply } => {
            let workspaces = {
                let app_state = state.borrow();
                app_state
                    .workspaces
                    .iter()
                    .enumerate()
                    .map(|(index, workspace)| workspace_row(index, app_state.active_idx, workspace))
                    .collect::<Vec<_>>()
            };
            let _ = reply.send(Ok(serde_json::json!({ "workspaces": workspaces })));
        }
        ControlCommand::ListPanes { target, reply } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let result = {
                let app_state = state.borrow();
                pane_list_payload(state, &app_state.workspaces[index])
            };
            let _ = reply.send(Ok(result));
        }
        ControlCommand::ListPaneSurfaces {
            target,
            pane_id,
            reply,
        } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let pane_filter = pane_id
                .as_deref()
                .and_then(parse_pane_handle)
                .or_else(|| pane_id.as_deref().and_then(|raw| raw.parse::<u32>().ok()));
            if pane_id.is_some() && pane_filter.is_none() {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::invalid_params(
                    "pane.surfaces requires a valid pane_id",
                )));
                return;
            }

            let result = {
                let app_state = state.borrow();
                surface_list_payload(state, &app_state.workspaces[index], pane_filter)
            };

            if pane_id.is_some()
                && result["surfaces"]
                    .as_array()
                    .is_some_and(|surfaces| surfaces.is_empty())
            {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "pane not found",
                )));
                return;
            }

            let _ = reply.send(Ok(result));
        }
        ControlCommand::AddSurface { request, reply } => {
            let (workspace_id, workspace_name, pane_widget) =
                match terminal_tab_target(state, &request.target, &request.tab_id) {
                    Ok(target) => target,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        return;
                    }
                };
            if let Some(cwd) = request.cwd.as_deref() {
                if !Path::new(cwd).is_absolute() || !Path::new(cwd).is_dir() {
                    let _ = reply.send(Err(BridgeError::invalid_params(
                        "surface.add cwd must be an existing absolute directory",
                    )));
                    return;
                }
            }
            let surface = match pane::add_surface_to_terminal_tab(
                &pane_widget,
                &request.tab_id,
                &request.source_surface_id,
                request.cwd.as_deref(),
            ) {
                Ok(surface) => surface,
                Err(error) => {
                    let _ = reply.send(Err(terminal_tab_surface_error(error)));
                    return;
                }
            };
            let surface_id = surface.surface_id.clone();
            let mut response =
                surface_add_response_payload(&workspace_id, &workspace_name, surface);
            if let Some(response) = response.as_object_mut() {
                response.insert(
                    "tab_id".to_string(),
                    serde_json::Value::String(request.tab_id.clone()),
                );
                response.insert(
                    "source_surface_id".to_string(),
                    serde_json::Value::String(request.source_surface_id.clone()),
                );
            }
            match (
                request.command,
                pane::exact_terminal_handle_for_surface(&pane_widget, &surface_id),
            ) {
                (Some(command), Some((_, handle))) => {
                    write_when_ready(handle, command, true, response, reply)
                }
                (Some(_), None) => {
                    let _ = reply.send(Err(BridgeError::not_found("added surface not found")));
                }
                (None, _) => {
                    let _ = reply.send(Ok(response));
                }
            }
        }
        ControlCommand::RunSurfaceCommand { request, reply } => {
            let (workspace_id, workspace_name, pane_widget) =
                match terminal_tab_target(state, &request.target, &request.tab_id) {
                    Ok(target) => target,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        return;
                    }
                };
            let handle = match pane::owned_terminal_surface_handle(
                &pane_widget,
                &request.tab_id,
                &request.source_surface_id,
                &request.surface_id,
            ) {
                Ok(handle) => handle,
                Err(error) => {
                    let _ = reply.send(Err(terminal_tab_surface_error(error)));
                    return;
                }
            };
            let response = serde_json::json!({
                "workspace_id": workspace_id.as_str(),
                "workspace_ref": workspace_ref(&workspace_id),
                "workspace": {"name": workspace_name.as_str(), "title": workspace_name.as_str()},
                "tab_id": request.tab_id.as_str(),
                "source_surface_id": request.source_surface_id.as_str(),
                "surface_id": request.surface_id.as_str(),
                "surface_ref": surface_ref(&request.surface_id),
                "ok": true,
            });
            write_when_ready(handle, request.command, true, response, reply);
        }
        ControlCommand::CloseSurface { request, reply } => {
            let (workspace_id, workspace_name, pane_widget) =
                match terminal_tab_target(state, &request.target, &request.tab_id) {
                    Ok(target) => target,
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        return;
                    }
                };
            if let Err(error) = pane::close_surface_in_terminal_tab(
                &pane_widget,
                &request.tab_id,
                &request.source_surface_id,
                &request.surface_id,
            ) {
                let _ = reply.send(Err(terminal_tab_surface_error(error)));
                return;
            }
            let _ = reply.send(Ok(serde_json::json!({
                "workspace_id": workspace_id.as_str(),
                "workspace_ref": workspace_ref(&workspace_id),
                "workspace": {"name": workspace_name.as_str(), "title": workspace_name.as_str()},
                "tab_id": request.tab_id.as_str(),
                "source_surface_id": request.source_surface_id.as_str(),
                "surface_id": request.surface_id.as_str(),
                "surface_ref": surface_ref(&request.surface_id),
                "closed": true,
                "ok": true,
            })));
        }
        ControlCommand::ListSurfaces { target, reply } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let result = {
                let app_state = state.borrow();
                surface_list_payload(state, &app_state.workspaces[index], None)
            };
            let _ = reply.send(Ok(result));
        }
        ControlCommand::SurfaceHealth {
            target,
            surface_hint,
            reply,
        } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let result = {
                let app_state = state.borrow();
                surface_health_payload(state, &app_state.workspaces[index], surface_hint.as_deref())
            };
            let _ = reply.send(result);
        }
        ControlCommand::CreateWorkspace {
            name,
            cwd,
            command,
            reply,
        } => {
            let home = dirs::home_dir()
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_default();
            let folder_path = cwd.as_deref().unwrap_or(&home);
            let title = name.unwrap_or_else(|| {
                std::path::Path::new(folder_path)
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "workspace".to_string())
            });

            create_workspace_with_folder(state, &title, folder_path);

            let result = {
                let app_state = state.borrow();
                workspace_payload(&app_state, app_state.active_idx)
            };

            if let (Some(command), Some(workspace_id)) = (
                command,
                result
                    .as_ref()
                    .and_then(|payload| payload["workspace_id"].as_str())
                    .map(ToOwned::to_owned),
            ) {
                let state = state.clone();
                glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || {
                    let target = {
                        let app_state = state.borrow();
                        app_state
                            .workspaces
                            .iter()
                            .find(|workspace| workspace.id == workspace_id)
                            .and_then(|workspace| {
                                pane::terminal_handle_for_surface(&workspace.root, None)
                            })
                    };
                    if let Some((_surface_id, handle)) = target {
                        handle.send_text(&command);
                        handle.send_text("\n");
                    }
                });
            }

            let _ = reply.send(result.ok_or_else(|| {
                crate::control_bridge::BridgeError::internal(
                    "workspace.create did not produce a workspace",
                )
            }));
        }
        ControlCommand::SelectWorkspace { target, reply } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let row = {
                let app_state = state.borrow();
                app_state.workspaces[index].sidebar_row.clone()
            };
            let sidebar_list = state.borrow().sidebar_list.clone();
            switch_workspace(state, index);
            sidebar_list.select_row(Some(&row));

            let result = {
                let app_state = state.borrow();
                workspace_payload(&app_state, index)
            };
            let _ = reply.send(result.ok_or_else(|| {
                crate::control_bridge::BridgeError::not_found("workspace not found")
            }));
        }
        ControlCommand::RenameWorkspace {
            target,
            title,
            reply,
        } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            {
                let mut app_state = state.borrow_mut();
                let workspace = &mut app_state.workspaces[index];
                workspace.name = title.clone();
                workspace.name_label.set_label(&title);
                sync_sidebar_rows(&app_state);
            }
            request_session_save(state);

            let result = {
                let app_state = state.borrow();
                workspace_payload(&app_state, index)
            };
            let _ = reply.send(result.ok_or_else(|| {
                crate::control_bridge::BridgeError::not_found("workspace not found")
            }));
        }
        ControlCommand::CloseWorkspace { target, reply } => {
            let resolved = {
                let app_state = state.borrow();
                if app_state.workspaces.len() <= 1 {
                    None
                } else {
                    workspace_index_for_target(&app_state, &target)
                }
            };

            let Some(index) = resolved else {
                let can_close = state.borrow().workspaces.len() > 1;
                let error = if can_close {
                    crate::control_bridge::BridgeError::not_found("workspace not found")
                } else {
                    crate::control_bridge::BridgeError::conflict("cannot close workspace")
                };
                let _ = reply.send(Err(error));
                return;
            };

            let closed_workspace = {
                let app_state = state.borrow();
                workspace_payload(&app_state, index)
            };
            let workspace_id = state.borrow().workspaces[index].id.clone();
            close_workspace_by_id(state, &workspace_id);

            let _ = reply.send(closed_workspace.ok_or_else(|| {
                crate::control_bridge::BridgeError::not_found("workspace not found")
            }));
        }
        ControlCommand::SendText {
            target,
            surface_hint,
            text,
            reply,
        } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let target = {
                let app_state = state.borrow();
                let workspace = &app_state.workspaces[index];
                let (_focused_pane_id, focused_surface_id) =
                    focused_ids_for_workspace(state, &workspace.id);
                let resolved_surface_hint =
                    surface_hint.as_deref().or(focused_surface_id.as_deref());
                pane::terminal_handle_for_root(&workspace.root, resolved_surface_hint).map(
                    |(surface_id, handle)| {
                        (
                            serde_json::json!({
                                "workspace_id": workspace.id.as_str(),
                                "workspace_ref": workspace_ref(&workspace.id),
                                "surface_id": surface_id.as_str(),
                                "surface_ref": surface_ref(&surface_id),
                            }),
                            handle,
                        )
                    },
                )
            };

            let Some((mut payload, handle)) = target else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "terminal surface not found",
                )));
                return;
            };

            if let Some(map) = payload.as_object_mut() {
                map.insert("ok".to_string(), serde_json::Value::Bool(true));
            }
            write_when_ready(handle, text, false, payload, reply);
        }
        ControlCommand::ReadSurfaceText {
            target,
            surface_hint,
            reply,
        } => {
            let result = resolve_surface(state, &target, surface_hint.as_deref()).and_then(
                |(mut payload, handle)| {
                    let text = handle.read_viewport_text().ok_or_else(|| {
                        crate::control_bridge::BridgeError::internal("surface.read_text failed")
                    })?;
                    payload["text"] = serde_json::Value::String(text);
                    Ok(payload)
                },
            );
            let _ = reply.send(result);
        }
        ControlCommand::SetSurfaceTitle {
            target,
            surface_hint,
            title,
            reply,
        } => {
            let result = resolve_surface(state, &target, surface_hint.as_deref()).map(
                |(mut payload, handle)| {
                    handle.set_program_title(&title);
                    payload["ok"] = serde_json::Value::Bool(true);
                    payload
                },
            );
            let _ = reply.send(result);
        }
        ControlCommand::SendKey {
            target,
            surface_hint,
            key,
            reply,
        } => {
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let target = {
                let app_state = state.borrow();
                let workspace = &app_state.workspaces[index];
                pane::terminal_handle_for_root(&workspace.root, surface_hint.as_deref()).map(
                    |(surface_id, handle)| {
                        (
                            serde_json::json!({
                                "workspace_id": workspace.id.as_str(),
                                "workspace_ref": workspace_ref(&workspace.id),
                                "surface_id": surface_id.as_str(),
                                "surface_ref": surface_ref(&surface_id),
                            }),
                            handle,
                        )
                    },
                )
            };

            let Some((mut payload, handle)) = target else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "terminal surface not found",
                )));
                return;
            };

            if !handle.send_key(&key) {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::invalid_params(
                    "unsupported key",
                )));
                return;
            }
            if let Some(map) = payload.as_object_mut() {
                map.insert("ok".to_string(), serde_json::Value::Bool(true));
            }
            let _ = reply.send(Ok(payload));
        }
        ControlCommand::CreateNotification {
            target,
            pane_id,
            tab_id,
            title,
            subtitle,
            body,
            reply,
        } => {
            // Resolve the workspace target. `WorkspaceTarget::Active` maps to
            // the currently-focused workspace via workspace_index_for_target.
            let resolved = {
                let app_state = state.borrow();
                workspace_index_for_target(&app_state, &target)
            };

            let Some(index) = resolved else {
                let _ = reply.send(Err(crate::control_bridge::BridgeError::not_found(
                    "workspace not found",
                )));
                return;
            };

            let ws_id = state.borrow().workspaces[index].id.clone();

            // Build the sidebar message: title becomes the bold prefix,
            // subtitle + body are joined with " — " for the body text.
            let combined_body = match (subtitle.is_empty(), body.is_empty()) {
                (true, true) => String::new(),
                (true, false) => body.clone(),
                (false, true) => subtitle.clone(),
                (false, false) => format!("{subtitle} — {body}"),
            };
            let message = workspace_notification_message(&title, &combined_body);
            let has_origin = pane_id.is_some() && tab_id.is_some();
            let tab_target = {
                let s = state.borrow();
                pane_id.zip(tab_id).and_then(|(pane_id, tab_id)| {
                    let pane_widget =
                        pane::pane_widget_for_root(&s.workspaces[index].root, pane_id)?;
                    pane::tab_title(&pane_widget, &tab_id).map(|_| (pane_id, tab_id))
                })
            }
            .or_else(|| {
                find_leaf_focused_pane(state)
                    .filter(|(focused_ws_id, _)| focused_ws_id == &ws_id)
                    .and_then(|(_, pane_widget)| pane::active_tab_target(&pane_widget))
            })
            .or_else(|| {
                let s = state.borrow();
                pane::active_tab_target(&s.workspaces[index].root)
            });
            let source_focused = has_origin
                && find_leaf_focused_pane(state)
                    .and_then(|(_, focused_pane)| pane::focused_tab_target(&focused_pane))
                    .is_some_and(|focused| tab_target.as_ref() == Some(&focused));
            let target = DesktopNotificationTarget {
                workspace_id: ws_id.clone(),
                pane_id: tab_target.as_ref().map(|(pane_id, _)| *pane_id),
                tab_id: tab_target.map(|(_, tab_id)| tab_id),
            };
            if let Some(request) =
                mark_workspace_unread_with_message(state, &ws_id, &message, source_focused, target)
            {
                show_desktop_notification(state, request);
            }

            let payload = serde_json::json!({
                "ok": true,
                "workspace_id": ws_id,
                "workspace_ref": workspace_ref(&ws_id),
                "title": title,
                "subtitle": subtitle,
                "body": body,
            });
            let _ = reply.send(Ok(payload));
        }
        ControlCommand::MarkAgentHooksActive { tab_id, reply } => {
            state.borrow_mut().agent_hooked_tabs.insert(tab_id);
            let _ = reply.send(Ok(serde_json::json!({ "ok": true })));
        }
    }
}

fn add_workspace_from_state(state: &State, workspace: &WorkspaceState) {
    let shortcuts = {
        let s = state.borrow();
        s.shortcuts.clone()
    };
    let (stack, sidebar_list) = {
        let s = state.borrow();
        (s.stack.clone(), s.sidebar_list.clone())
    };
    let id = workspace
        .id
        .as_deref()
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let stack_name = format!("ws-{id}");
    let working_dir = workspace
        .folder_path
        .as_deref()
        .or(workspace.cwd.as_deref());
    let LayoutNodeState::Pane(pane_state) = &workspace.layout else {
        unreachable!("session must be normalized")
    };
    let root =
        create_pane_for_workspace(state, &shortcuts, &id, working_dir, Some(pane_state), false)
            .upcast::<gtk::Widget>();
    stack.add_named(&root, Some(&stack_name));

    let (row, name_label, avatar, favorite_button, bell_button, path_label, attention_badge) =
        build_sidebar_row(&workspace.name, workspace.folder_path.as_deref());
    sidebar_list.append(&row);
    install_workspace_row_interactions(state, &id, &row, &favorite_button, &bell_button);

    let cwd: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(workspace.cwd.clone()));
    let ws = Workspace {
        id: id.clone(),
        name: workspace.name.clone(),
        root,
        sidebar_row: row.clone(),
        name_label,
        avatar,
        favorite_button,
        bell_button,
        attention_badge,
        favorite: workspace.favorite,
        cwd,
        folder_path: workspace.folder_path.clone(),
        path_label,
    };

    if workspace.favorite {
        set_workspace_favorite_visual(&ws);
    }

    {
        let mut s = state.borrow_mut();
        s.workspaces.push(ws);
        sync_sidebar_rows(&s);
        s.active_idx = s.workspaces.len() - 1;
    }

    refresh_workspace_attention(state, &id);
    stack.set_visible_child_name(&stack_name);
    sidebar_list.select_row(Some(&row));
}

/// Create a PaneWidget wired up with callbacks for a specific workspace.
pub(crate) fn create_pane_for_workspace(
    state: &State,
    shortcuts: &Rc<ResolvedShortcutConfig>,
    ws_id: &str,
    working_directory: Option<&str>,
    initial_state: Option<&PaneState>,
    skip_default_tab: bool,
) -> gtk::Box {
    let state_for_bell = state.clone();
    let state_for_desktop_notification = state.clone();
    let state_for_pwd = state.clone();
    let state_for_empty = state.clone();
    let ws_id_bell = ws_id.to_string();
    let ws_id_desktop_notification = ws_id.to_string();
    let ws_id_pwd = ws_id.to_string();
    let ws_id_empty = ws_id.to_string();
    let state_for_config = state.clone();
    let state_for_config_changed = state.clone();
    let state_for_sidebar = state.clone();
    let ws_id_for_env = ws_id.to_string();

    let callbacks = Rc::new(PaneCallbacks {
        app_started_at: state.borrow().app_started_at,
        on_bell: Box::new(move |source_focused: bool, pane_id: u32, tab_id: &str| {
            // Defer to avoid RefCell borrow conflicts — bell can fire during state mutation
            let state = state_for_bell.clone();
            let ws_id = ws_id_bell.clone();
            let tab_id = tab_id.to_string();
            let target = DesktopNotificationTarget {
                workspace_id: ws_id.clone(),
                pane_id: Some(pane_id),
                tab_id: Some(tab_id),
            };
            glib::idle_add_local_once(move || {
                if let Some(request) = mark_workspace_unread(&state, &ws_id, source_focused, target)
                {
                    show_desktop_notification(&state, request);
                }
            });
        }),
        on_desktop_notification: Box::new(
            move |title: &str, body: &str, source_focused: bool, pane_id: u32, tab_id: &str| {
                let state = state_for_desktop_notification.clone();
                let ws_id = ws_id_desktop_notification.clone();
                let tab_id = tab_id.to_string();
                let is_claude_builtin = title == CLAUDE_BUILTIN_NOTIFICATION_TITLE;
                let mut message = workspace_notification_message(title, body);
                if is_claude_builtin {
                    message.push_str(" (Run `ghostdeck hooks setup` for better notifications)");
                }
                glib::idle_add_local_once(move || {
                    if is_claude_builtin && state.borrow().agent_hooked_tabs.contains(&tab_id) {
                        return;
                    }
                    let target = DesktopNotificationTarget {
                        workspace_id: ws_id.clone(),
                        pane_id: Some(pane_id),
                        tab_id: Some(tab_id),
                    };
                    if let Some(request) = mark_workspace_unread_with_message(
                        &state,
                        &ws_id,
                        &message,
                        source_focused,
                        target,
                    ) {
                        show_desktop_notification(&state, request);
                    }
                });
            },
        ),
        current_shortcuts: Box::new({
            let state = state.clone();
            move || {
                let s = state.borrow();
                s.shortcuts.clone()
            }
        }),
        on_capture_shortcut: {
            let state = state.clone();
            Rc::new(move |id, binding| persist_shortcut_binding(&state, id, binding))
        },
        on_pwd_changed: Box::new(move |pwd: &str| {
            let state = state_for_pwd.clone();
            let ws_id = ws_id_pwd.clone();
            let pwd = pwd.to_string();
            glib::idle_add_local_once(move || {
                let s = state.borrow();
                if let Some(ws) = s.workspaces.iter().find(|w| w.id == ws_id) {
                    *ws.cwd.borrow_mut() = Some(pwd);
                }
            });
        }),
        on_empty: Box::new(move || {
            close_workspace_by_id(&state_for_empty, &ws_id_empty);
        }),
        on_state_changed: Box::new({
            let state = state.clone();
            let ws_id = ws_id.to_string();
            move || {
                let refresh_state = state.clone();
                let refresh_ws_id = ws_id.clone();
                glib::idle_add_local_once(move || {
                    refresh_workspace_attention(&refresh_state, &refresh_ws_id)
                });
                request_session_save(&state);
            }
        }),
        on_tab_unread: Box::new({
            let state = state.clone();
            let ws_id = ws_id.to_string();
            move |pane_id, tab_id, unread| {
                let target = TabFocusTarget {
                    workspace_id: ws_id.clone(),
                    pane_id,
                    tab_id: tab_id.to_string(),
                };
                {
                    let mut s = state.borrow_mut();
                    if unread && s.focused_tab.as_ref() == Some(&target) {
                        s.unread_until_focus_leaves = Some(target);
                    } else if s.unread_until_focus_leaves.as_ref() == Some(&target) {
                        s.unread_until_focus_leaves = None;
                    }
                }
                if pane::set_tab_unread(pane_id, tab_id, unread) {
                    refresh_workspace_attention(&state, &ws_id);
                    request_session_save(&state);
                }
            }
        }),
        current_config: Box::new(move || {
            let s = state_for_config.borrow();
            s.config.clone()
        }),
        on_config_changed: Rc::new(
            move |previous: &app_config::AppConfig, updated: &app_config::AppConfig| {
                let style_manager = adw::StyleManager::default();
                let system_prefers_dark =
                    state_for_config_changed.borrow().system_prefers_dark.get();
                apply_appearance(&style_manager, system_prefers_dark, &updated.appearance);
                if let Err(err) = app_config::save(updated) {
                    state_for_config_changed
                        .borrow()
                        .config
                        .borrow_mut()
                        .clone_from(previous);
                    apply_appearance(&style_manager, system_prefers_dark, &previous.appearance);

                    let detail = format!("Failed to save GhostDeck settings: {err}");
                    eprintln!("ghostdeck: {detail}");
                    show_runtime_error(
                        &state_for_config_changed,
                        "Failed to save settings",
                        &detail,
                    );
                }
            },
        ),
        sidebar_mode: Rc::new(move |mode| sidebar_mode(&state_for_sidebar, mode)),
        workspace_for_pane: Box::new(move |_pane_widget| Some(ws_id_for_env.clone())),
    });

    pane::create_pane(
        callbacks,
        shortcuts.clone(),
        working_directory,
        initial_state,
        skip_default_tab,
    )
}

fn close_workspace(state: &State) {
    let id = {
        let s = state.borrow();
        s.active_workspace().map(|w| w.id.clone())
    };
    if let Some(id) = id {
        request_workspace_close_confirmation(state, &id);
    }
}

fn close_workspace_by_id(state: &State, id: &str) {
    close_workspace_by_id_internal(state, id, true, None);
}

fn close_workspace_by_id_internal(
    state: &State,
    id: &str,
    persist: bool,
    preferred_active_workspace_id: Option<&str>,
) {
    let mut s = state.borrow_mut();
    let Some(idx) = s.workspaces.iter().position(|w| w.id == id) else {
        return;
    };
    let desired_active_workspace_id = preferred_active_workspace_id
        .map(ToOwned::to_owned)
        .or_else(|| s.active_workspace().map(|workspace| workspace.id.clone()));

    let ws = s.workspaces.remove(idx);
    pane::close_processes(&ws.root);
    s.stack.remove(&ws.root);
    s.sidebar_list.remove(&ws.sidebar_row);
    sync_sidebar_rows(&s);

    if s.workspaces.is_empty() {
        s.active_idx = 0;
        drop(s);
        if persist {
            request_session_save(state);
        }
        return;
    }

    let remaining_workspace_ids: Vec<&str> = s
        .workspaces
        .iter()
        .map(|workspace| workspace.id.as_str())
        .collect();
    let new_idx = next_active_workspace_index(
        &remaining_workspace_ids,
        desired_active_workspace_id.as_deref(),
        idx,
    );
    s.active_idx = new_idx;

    let stack_name = format!("ws-{}", s.workspaces[new_idx].id);
    s.stack.set_visible_child_name(&stack_name);

    let row = s.workspaces[new_idx].sidebar_row.clone();
    let sidebar_list = s.sidebar_list.clone();
    drop(s);

    sidebar_list.select_row(Some(&row));
    if persist {
        request_session_save(state);
    }
}

fn switch_workspace(state: &State, idx: usize) {
    let (stack, stack_name, focus_root, ws_id) = {
        let mut s = state.borrow_mut();
        if idx >= s.workspaces.len() || idx == s.active_idx {
            return;
        }
        s.active_idx = idx;
        s.workspaces[idx]
            .sidebar_row
            .remove_css_class("ghostdeck-sidebar-row-close-warning");
        let stack = s.stack.clone();
        let stack_name = format!("ws-{}", s.workspaces[idx].id);
        let focus_root = s.workspaces[idx].root.clone();

        (stack, stack_name, focus_root, s.workspaces[idx].id.clone())
    };

    refresh_workspace_attention(state, &ws_id);
    stack.set_visible_child_name(&stack_name);
    glib::idle_add_local_once(move || {
        focus_workspace_entrypoint(&focus_root);
    });

    request_session_save(state);
}

fn cycle_workspace(state: &State, direction: i32) {
    let (new_idx, row, sidebar_list) = {
        let s = state.borrow();
        let len = s.workspaces.len();
        if len <= 1 {
            return;
        }
        let new_idx = ((s.active_idx as i32 + direction).rem_euclid(len as i32)) as usize;
        (
            new_idx,
            s.workspaces[new_idx].sidebar_row.clone(),
            s.sidebar_list.clone(),
        )
    };
    switch_workspace(state, new_idx);
    sidebar_list.select_row(Some(&row));
}

fn focus_workspace_entrypoint(root: &gtk::Widget) {
    let pane = first_leaf_pane(root);
    if !pane::focus_active_tab_in_pane(&pane) {
        if let Some(gl) = find_gl_area(&pane) {
            gl.grab_focus();
        } else if pane.is_focusable() || pane.can_focus() {
            pane.grab_focus();
        } else {
            pane.child_focus(gtk::DirectionType::TabForward);
        }
    }
}

fn first_leaf_pane(widget: &gtk::Widget) -> gtk::Widget {
    if pane::is_pane_widget(widget) {
        return widget.clone();
    }

    if let Some(paned) = widget.downcast_ref::<gtk::Paned>() {
        if let Some(child) = paned.start_child().or_else(|| paned.end_child()) {
            return first_leaf_pane(&child);
        }
    }

    if let Some(stack) = widget.downcast_ref::<gtk::Stack>() {
        if let Some(visible) = stack.visible_child() {
            return first_leaf_pane(&visible);
        }
    }

    let mut child = widget.first_child();
    while let Some(current) = child {
        let candidate = first_leaf_pane(&current);
        if pane::is_pane_widget(&candidate) {
            return candidate;
        }
        child = current.next_sibling();
    }

    widget.clone()
}

/// Default sidebar width in pixels.
const SIDEBAR_WIDTH: i32 = 220;
const SIDEBAR_COMPACT_WIDTH: i32 = 64;

fn sync_top_bar_visibility(state: &State) {
    let (top_bar, preferred_visible, fullscreened) = {
        let s = state.borrow();
        (
            s.top_bar.clone(),
            s.top_bar_visible,
            gtk::prelude::GtkWindowExt::is_fullscreen(&s.window),
        )
    };

    if let Some(top_bar) = top_bar {
        top_bar.set_visible(preferred_visible && !fullscreened);
    }
}

fn toggle_top_bar(state: &State) {
    {
        let mut s = state.borrow_mut();
        s.top_bar_visible = !s.top_bar_visible;
    }
    sync_top_bar_visibility(state);
    request_session_save(state);
}

fn toggle_fullscreen(state: &State) {
    let window = state.borrow().window.clone();
    if gtk::prelude::GtkWindowExt::is_fullscreen(&window) {
        window.unfullscreen();
    } else {
        window.fullscreen();
    }
}

fn toggle_sidebar(state: &State) {
    let (sidebar_shell, sidebar_handle, current, is_visible, target_width, prior_animation, epoch) = {
        let mut s = state.borrow_mut();
        let current = sidebar_width(&s.sidebar_shell);
        let is_visible = current > 10; // treat < 10px as collapsed
        if is_visible && !s.sidebar_compact {
            s.sidebar_expanded_width = current;
        }
        let target_width = sidebar_target_width(&s);
        let prior_animation = s.sidebar_animation.take();
        s.sidebar_animation_epoch = s.sidebar_animation_epoch.wrapping_add(1);
        (
            s.sidebar_shell.clone(),
            s.sidebar_handle.clone(),
            current,
            is_visible,
            target_width,
            prior_animation,
            s.sidebar_animation_epoch,
        )
    };

    if let Some(animation) = prior_animation {
        animation.pause();
    }

    if is_visible {
        // Collapse: animate position to 0, then hide sidebar.
        let target = adw::CallbackAnimationTarget::new({
            let sidebar_shell = sidebar_shell.clone();
            move |value| {
                set_sidebar_width(&sidebar_shell, value as i32);
            }
        });
        let animation = adw::TimedAnimation::builder()
            .widget(&sidebar_shell)
            .value_from(current as f64)
            .value_to(0.0)
            .duration(200)
            .easing(adw::Easing::EaseInOutCubic)
            .target(&target)
            .build();
        let state_for_done = state.clone();
        animation.connect_done(move |_| {
            let is_current = {
                let mut s = state_for_done.borrow_mut();
                if s.sidebar_animation_epoch != epoch {
                    false
                } else {
                    s.sidebar_animation = None;
                    true
                }
            };
            if is_current {
                set_sidebar_state_widgets(&sidebar_shell, &sidebar_handle, 0, false, false);
                request_session_save(&state_for_done);
            }
        });
        state.borrow_mut().sidebar_animation = Some(animation.clone());
        animation.play();
    } else {
        // Expand: make sidebar visible, then animate position from 0 to remembered width.
        let resizable = !state.borrow().sidebar_compact;
        set_sidebar_state_widgets(&sidebar_shell, &sidebar_handle, 0, true, resizable);
        let target = adw::CallbackAnimationTarget::new({
            let sidebar_shell = sidebar_shell.clone();
            move |value| {
                set_sidebar_width(&sidebar_shell, value as i32);
            }
        });
        let animation = adw::TimedAnimation::builder()
            .widget(&sidebar_shell)
            .value_from(0.0)
            .value_to(target_width as f64)
            .duration(200)
            .easing(adw::Easing::EaseInOutCubic)
            .target(&target)
            .build();
        let state_for_done = state.clone();
        animation.connect_done(move |_| {
            let is_current = {
                let mut s = state_for_done.borrow_mut();
                if s.sidebar_animation_epoch != epoch {
                    false
                } else {
                    s.sidebar_animation = None;
                    true
                }
            };
            if is_current {
                request_session_save(&state_for_done);
            }
        });
        state.borrow_mut().sidebar_animation = Some(animation.clone());
        animation.play();
    }
}

// ---------------------------------------------------------------------------
// Split / close pane operations
// ---------------------------------------------------------------------------

/// Find the focused pane widget (a gtk::Box with class ghostdeck-pane-toolbar child)
/// by walking up from the currently focused widget.
fn find_leaf_focused_pane(state: &State) -> Option<(String, gtk::Widget)> {
    let (ws_id, root, stack) = {
        let s = state.borrow();
        let ws = s.active_workspace()?;
        (ws.id.clone(), ws.root.clone(), s.stack.clone())
    };

    // Get the window's focus widget and walk up to find a pane Box
    let window = stack.root()?.downcast::<gtk::Window>().ok()?;
    let focus = gtk::prelude::GtkWindowExt::focus(&window)?;
    if !root.is_mapped() || (focus != root && !focus.is_ancestor(&root)) {
        return None;
    }

    let mut widget: Option<gtk::Widget> = Some(focus);
    while let Some(w) = widget {
        if let Some(bx) = w.downcast_ref::<gtk::Box>() {
            let mut child = bx.first_child();
            while let Some(c) = child {
                if c.has_css_class("ghostdeck-pane-header") {
                    return Some((ws_id, w));
                }
                child = c.next_sibling();
            }
        }
        widget = w.parent();
    }

    None
}

fn find_focused_pane(state: &State) -> Option<(String, gtk::Widget)> {
    if let Some(found) = find_leaf_focused_pane(state) {
        return Some(found);
    }

    let (ws_id, root) = {
        let s = state.borrow();
        let ws = s.active_workspace()?;
        (ws.id.clone(), ws.root.clone())
    };

    Some((ws_id, root))
}

fn focused_shortcut_target(state: &State) -> pane::FocusedShortcutTarget {
    let Some((_ws_id, pane_widget)) = find_leaf_focused_pane(state) else {
        return pane::FocusedShortcutTarget::None;
    };
    pane::focused_shortcut_target(&pane_widget)
}

fn show_runtime_error(state: &State, title: &str, detail: &str) {
    let window = state.borrow().window.clone();
    let dialog = gtk::AlertDialog::builder()
        .modal(true)
        .message(title)
        .detail(detail)
        .build();
    dialog.show(Some(&window));
}

fn request_window_close_confirmation(state: &State) {
    let window = {
        let s = state.borrow();
        if s.window_close.confirmed || !s.window_close.dialog_open {
            return;
        }
        s.window.clone()
    };
    let running_tabs = pane::highlight_running_process_tabs();
    {
        let s = state.borrow();
        for workspace in &s.workspaces {
            if pane::tab_attention_counts(&workspace.root).1 > 0 {
                workspace
                    .sidebar_row
                    .add_css_class("ghostdeck-sidebar-row-close-warning");
            } else {
                workspace
                    .sidebar_row
                    .remove_css_class("ghostdeck-sidebar-row-close-warning");
            }
            refresh_workspace_attention(state, &workspace.id);
        }
    }
    let detail = if running_tabs == 0 {
        "Your current session will be saved before the window closes."
    } else {
        "Highlighted tabs have running processes. Closing will end their terminal sessions. Your workspace layout will be saved for the next launch."
    };
    let dialog = gtk::AlertDialog::builder()
        .modal(true)
        .message("Close GhostDeck?")
        .detail(detail)
        .build();
    dialog.set_buttons(&["Don't Close", "Close"]);
    dialog.set_default_button(WINDOW_CLOSE_BUTTON_CANCEL);
    dialog.set_cancel_button(WINDOW_CLOSE_BUTTON_CANCEL);

    let state = state.clone();
    dialog.choose(Some(&window), None::<&gio::Cancellable>, move |response| {
        let should_close = response.ok().is_some_and(|button| {
            let mut s = state.borrow_mut();
            s.window_close.resolve(button)
        });
        if should_close {
            let window = state.borrow().window.clone();
            window.close();
        } else {
            let active_id = state.borrow().active_workspace().map(|workspace| {
                workspace
                    .sidebar_row
                    .remove_css_class("ghostdeck-sidebar-row-close-warning");
                workspace.id.clone()
            });
            if let Some(active_id) = active_id {
                refresh_workspace_attention(&state, &active_id);
            }
        }
    });
}

fn request_workspace_close_confirmation(state: &State, workspace_id: &str) {
    let (window, name) = {
        let s = state.borrow();
        let Some(workspace) = s
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
        else {
            return;
        };
        (s.window.clone(), workspace.name.clone())
    };
    let dialog = gtk::AlertDialog::builder()
        .modal(true)
        .message(format!("Close workspace “{name}”?"))
        .detail("All terminals and running processes in this workspace will be closed.")
        .build();
    dialog.set_buttons(&["Cancel", "Close Workspace"]);
    dialog.set_default_button(0);
    dialog.set_cancel_button(0);

    let state = state.clone();
    let workspace_id = workspace_id.to_string();
    dialog.choose(Some(&window), None::<&gio::Cancellable>, move |response| {
        if response.ok() == Some(1) {
            close_workspace_by_id(&state, &workspace_id);
        }
    });
}

fn spawn_new_instance(state: &State) -> bool {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            let detail = format!("Failed to resolve the current GhostDeck executable: {err}");
            eprintln!("ghostdeck: {detail}");
            show_runtime_error(state, "Failed to open a new GhostDeck instance", &detail);
            return false;
        }
    };

    match std::process::Command::new(exe).spawn() {
        Ok(_) => true,
        Err(err) => {
            let detail = format!("Failed to launch a new GhostDeck instance: {err}");
            eprintln!("ghostdeck: {detail}");
            show_runtime_error(state, "Failed to open a new GhostDeck instance", &detail);
            false
        }
    }
}

fn dispatch_terminal_command(state: &State, command: ShortcutCommand) -> bool {
    let pane::FocusedShortcutTarget::Terminal(target) = focused_shortcut_target(state) else {
        return false;
    };

    match command {
        ShortcutCommand::SurfaceFind => target.show_find(),
        ShortcutCommand::SurfaceFindNext => target.find_next(),
        ShortcutCommand::SurfaceFindPrevious => target.find_previous(),
        ShortcutCommand::SurfaceFindHide => target.hide_find(),
        ShortcutCommand::SurfaceUseSelectionForFind => target.use_selection_for_find(),
        ShortcutCommand::TerminalClearScrollback => target.perform_binding_action("clear_screen"),
        ShortcutCommand::TerminalCopy => target.perform_binding_action("copy_to_clipboard"),
        ShortcutCommand::TerminalPaste => target.perform_binding_action("paste_from_clipboard"),
        ShortcutCommand::TerminalIncreaseFontSize => persist_font_size_delta(state, 1.0),
        ShortcutCommand::TerminalDecreaseFontSize => persist_font_size_delta(state, -1.0),
        ShortcutCommand::TerminalResetFontSize => persist_font_size_reset(state),
        _ => false,
    }
}

fn persist_font_size_delta(state: &State, delta: f32) -> bool {
    let current = {
        let s = state.borrow();
        let current = s.config.borrow().font_size;
        current
    };
    let new_size = font_size_after_delta(current, crate::terminal::default_font_size(), delta);

    if let Err(err) = persist_font_size(state, Some(new_size)) {
        show_font_size_save_error(state, err);
        return false;
    }

    broadcast_font_size(new_size);
    true
}

fn persist_font_size_reset(state: &State) -> bool {
    if let Err(err) = persist_font_size(state, None) {
        show_font_size_save_error(state, err);
        return false;
    }

    crate::terminal::broadcast_binding_action("reset_font_size");
    true
}

fn persist_font_size(state: &State, font_size: Option<f32>) -> Result<(), String> {
    let mut updated = {
        let s = state.borrow();
        let updated = s.config.borrow().clone();
        updated
    };
    updated.font_size = font_size;
    app_config::save(&updated)?;

    state.borrow().config.borrow_mut().font_size = font_size;
    Ok(())
}

fn font_size_after_delta(current: Option<f32>, default: f32, delta: f32) -> f32 {
    (current.unwrap_or(default) + delta).clamp(1.0, 255.0)
}

fn show_font_size_save_error(state: &State, err: String) {
    let detail = format!("Failed to save GhostDeck settings: {err}");
    eprintln!("ghostdeck: {detail}");
    show_runtime_error(state, "Failed to save settings", &detail);
}

fn broadcast_font_size(size: f32) {
    let action = format!("set_font_size:{size}");
    crate::terminal::broadcast_binding_action(&action);
}

fn split_focused_terminal(state: &State, orientation: gtk::Orientation) {
    if let Some((_, pane_widget)) = find_focused_pane(state) {
        pane::split_active_terminal_tab_in_pane(&pane_widget, orientation);
    }
}

fn cycle_focused_pane_tab(state: &State, delta: i32) {
    if let Some((_ws_id, pane_widget)) = find_focused_pane(state) {
        pane::cycle_tab_in_pane(&pane_widget, delta);
    }
}

fn navigate_tab_focus_history(state: &State, direction: isize) {
    loop {
        let (cursor, target_index, target) = {
            let s = state.borrow();
            let Some(cursor) = s.tab_focus_history_index else {
                return;
            };
            let target_index = cursor as isize + direction;
            if !(0..s.tab_focus_history.len() as isize).contains(&target_index) {
                return;
            }
            let target_index = target_index as usize;
            (
                cursor,
                target_index,
                s.tab_focus_history[target_index].clone(),
            )
        };
        let resolved = {
            let s = state.borrow();
            s.workspaces
                .iter()
                .position(|workspace| workspace.id == target.workspace_id)
                .and_then(|workspace_index| {
                    let workspace = &s.workspaces[workspace_index];
                    let pane_widget = pane::pane_widget_for_root(&workspace.root, target.pane_id)?;
                    pane::tab_title(&pane_widget, &target.tab_id)?;
                    Some((
                        workspace_index,
                        pane_widget,
                        workspace.sidebar_row.clone(),
                        s.sidebar_list.clone(),
                        s.stack.clone(),
                        workspace_index != s.active_idx,
                    ))
                })
        };
        let Some((workspace_index, pane_widget, row, list, stack, workspace_changed)) = resolved
        else {
            let mut s = state.borrow_mut();
            s.tab_focus_history.remove(target_index);
            s.tab_focus_history_index = if s.tab_focus_history.is_empty() {
                None
            } else {
                Some(cursor - usize::from(target_index < cursor))
            };
            continue;
        };

        {
            let mut s = state.borrow_mut();
            s.tab_focus_history_index = Some(target_index);
            s.focus_jump_target = Some(target.clone());
            if workspace_changed {
                s.active_idx = workspace_index;
            }
        }
        if workspace_changed {
            stack.set_visible_child_name(&format!("ws-{}", target.workspace_id));
            list.select_row(Some(&row));
            refresh_workspace_attention(state, &target.workspace_id);
            request_session_save(state);
        }
        pane::activate_tab_in_pane(&pane_widget, &target.tab_id);
        if state.borrow().tab_switch_modifiers.is_none() {
            finish_tab_switch(state);
        }
        let state = state.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(250), move || {
            let mut s = state.borrow_mut();
            if s.focus_jump_target.as_ref() == Some(&target) {
                s.focus_jump_target = None;
            }
        });
        return;
    }
}

fn add_tab_to_focused_pane(state: &State) {
    if let Some((_, pane_widget)) = find_focused_pane(state) {
        pane::add_terminal_tab_to_pane(&pane_widget);
    }
}

fn focus_inner_terminal_in_direction(state: &State, direction: pane::TerminalFocusDirection) {
    let Some((_ws_id, pane_widget)) = find_focused_pane(state) else {
        return;
    };
    let _ = pane::focus_active_terminal_in_pane(&pane_widget, direction);
}

/// Recursively find the first visible GLArea inside a widget tree.
/// For gtk::Stack containers, only descend into the visible child.
pub(crate) fn find_gl_area(widget: &gtk::Widget) -> Option<gtk::GLArea> {
    if let Some(gl) = widget.downcast_ref::<gtk::GLArea>() {
        return Some(gl.clone());
    }
    // For Stack widgets, only search the visible child
    if let Some(stack) = widget.downcast_ref::<gtk::Stack>() {
        if let Some(visible) = stack.visible_child() {
            return find_gl_area(&visible);
        }
        return None;
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        if let Some(gl) = find_gl_area(&c) {
            return Some(gl);
        }
        child = c.next_sibling();
    }
    None
}

fn should_emit_desktop_notification(
    desktop_notifications_enabled: bool,
    window_active: bool,
    workspace_is_active: bool,
    source_focused: bool,
) -> bool {
    desktop_notifications_enabled && (!window_active || !workspace_is_active || !source_focused)
}

fn mark_workspace_unread(
    state: &State,
    ws_id: &str,
    source_focused: bool,
    target: DesktopNotificationTarget,
) -> Option<DesktopNotificationRequest> {
    mark_workspace_unread_with_message(
        state,
        ws_id,
        "Process needs attention",
        source_focused,
        target,
    )
}

fn workspace_notification_message(title: &str, body: &str) -> String {
    let title = title.trim();
    let body = body.trim();
    match (title.is_empty(), body.is_empty()) {
        (false, false) => format!("{title}: {body}"),
        (false, true) => title.to_string(),
        (true, false) => body.to_string(),
        (true, true) => "Process needs attention".to_string(),
    }
}

fn mark_workspace_unread_with_message(
    state: &State,
    ws_id: &str,
    message: &str,
    source_focused: bool,
    target: DesktopNotificationTarget,
) -> Option<DesktopNotificationRequest> {
    let s = state.borrow();
    let active_idx = s.active_idx;
    let window_active = s.window.is_active();
    let notifications = s.config.borrow().notifications;
    let focused_target = find_leaf_focused_pane(state)
        .and_then(|(_, focused_pane)| pane::focused_tab_target(&focused_pane))
        .is_some_and(|(pane_id, tab_id)| {
            target.pane_id == Some(pane_id) && target.tab_id.as_deref() == Some(tab_id.as_str())
        });
    if let Some((idx, ws)) = s.workspaces.iter().enumerate().find(|(_, w)| w.id == ws_id) {
        let workspace_is_active = idx == active_idx;
        let desktop_request = should_emit_desktop_notification(
            notifications.enabled,
            window_active,
            workspace_is_active,
            source_focused,
        )
        .then(|| DesktopNotificationRequest {
            summary: ws.name.clone(),
            body: message.to_string(),
            sound: notifications.sound,
            target: target.clone(),
        });

        let mut changed = false;
        if !(window_active && workspace_is_active && (source_focused || focused_target)) {
            if let (Some(pane_id), Some(tab_id)) = (target.pane_id, target.tab_id.as_deref()) {
                if pane::set_tab_unread(pane_id, tab_id, true) {
                    refresh_workspace_attention(state, ws_id);
                    changed = true;
                }
            }
        }
        drop(s);
        if changed {
            request_session_save(state);
        }
        return desktop_request;
    }

    None
}

fn refresh_workspace_attention(state: &State, ws_id: &str) {
    let s = state.borrow();
    let Some(ws) = s.workspaces.iter().find(|ws| ws.id == ws_id) else {
        return;
    };
    let (unread, close_warnings, total) = pane::tab_attention_counts(&ws.root);
    ws.attention_badge.set_label(&total.to_string());
    ws.attention_badge.set_visible(total > 0);
    ws.bell_button.set_sensitive(total > 0);
    if total > 0 {
        ws.sidebar_row
            .add_css_class("ghostdeck-sidebar-row-attention");
    } else {
        ws.sidebar_row
            .remove_css_class("ghostdeck-sidebar-row-attention");
    }
    if unread > 0 {
        ws.sidebar_row.add_css_class("ghostdeck-sidebar-row-unread");
    } else {
        ws.sidebar_row
            .remove_css_class("ghostdeck-sidebar-row-unread");
    }
    if close_warnings == 0 {
        ws.sidebar_row
            .remove_css_class("ghostdeck-sidebar-row-close-warning");
    }
    let mut descriptions = Vec::new();
    if unread > 0 {
        descriptions.push(if unread == 1 {
            "1 tab needs attention".to_string()
        } else {
            format!("{unread} tabs need attention")
        });
    }
    if close_warnings > 0 {
        descriptions.push(if close_warnings == 1 {
            "1 tab has a running process".to_string()
        } else {
            format!("{close_warnings} tabs have running processes")
        });
    }
    let description = descriptions.join("; ");
    ws.sidebar_row
        .update_property(&[gtk::accessible::Property::Description(&description)]);
    ws.bell_button
        .update_property(&[gtk::accessible::Property::Description(&description)]);
}

fn clear_focused_notification(state: &State) {
    let s = state.borrow();
    if !s.window.is_active() || s.window_close.dialog_open {
        return;
    }
    drop(s);
    let Some((workspace_id, pane_widget)) = find_leaf_focused_pane(state) else {
        return;
    };
    let Some((pane_id, tab_id)) = pane::focused_tab_target(&pane_widget) else {
        return;
    };
    let focused = TabFocusTarget {
        workspace_id,
        pane_id,
        tab_id,
    };
    let keep_unread = {
        let mut s = state.borrow_mut();
        let history_jump = if let Some(target) = &s.focus_jump_target {
            if target != &focused {
                return;
            }
            s.focus_jump_target = None;
            true
        } else {
            false
        };
        if s.focused_tab.as_ref() != Some(&focused) {
            if s.focused_tab.is_none() {
                s.unread_until_focus_leaves = Some(focused.clone());
            }
            s.focused_tab = Some(focused.clone());
            if !history_jump {
                s.tab_switch_modifiers = None;
                s.tab_focus_history_index =
                    record_tab_focus(&mut s.tab_focus_history, focused.clone());
            }
        }
        let keep_unread = s.unread_until_focus_leaves.as_ref() == Some(&focused);
        if !keep_unread {
            s.unread_until_focus_leaves = None;
        }
        keep_unread
    };
    if !keep_unread && pane::set_tab_unread(pane_id, &focused.tab_id, false) {
        refresh_workspace_attention(state, &focused.workspace_id);
        request_session_save(state);
    }
}

fn desktop_notification_hints(
    sound: app_config::NotificationSound,
) -> HashMap<String, glib::Variant> {
    let mut hints = HashMap::from([("desktop-entry".to_string(), crate::APP_ID.to_variant())]);

    match sound {
        app_config::NotificationSound::Default => {}
        app_config::NotificationSound::None => {
            hints.insert("suppress-sound".to_string(), true.to_variant());
        }
        _ => {
            if let Some(sound_name) = sound.freedesktop_sound_name() {
                let sound_variant = sound_name.to_variant();
                hints.insert("sound-name".to_string(), sound_variant.clone());
                hints.insert("x-canonical-sound-name".to_string(), sound_variant);
            }
        }
    }

    hints
}

fn desktop_notification_actions() -> Vec<String> {
    vec!["default".to_string(), "Open".to_string()]
}

fn show_desktop_notification(state: &State, request: DesktopNotificationRequest) {
    let state = state.clone();
    gio::DBusProxy::for_bus(
        gio::BusType::Session,
        gio::DBusProxyFlags::NONE,
        None::<&gio::DBusInterfaceInfo>,
        FREEDESKTOP_NOTIFICATIONS_SERVICE,
        FREEDESKTOP_NOTIFICATIONS_PATH,
        FREEDESKTOP_NOTIFICATIONS_INTERFACE,
        None::<&gio::Cancellable>,
        move |result| {
            let Ok(proxy) = result else {
                return;
            };
            let route = DesktopNotificationRoute {
                target: request.target.clone(),
                activation_token: None,
            };

            let params = (
                "GhostDeck",
                0u32,
                crate::APP_ID,
                request.summary.as_str(),
                request.body.as_str(),
                desktop_notification_actions(),
                desktop_notification_hints(request.sound),
                DESKTOP_NOTIFICATION_EXPIRE_TIMEOUT_MS,
            )
                .to_variant();

            proxy.call(
                "Notify",
                Some(&params),
                gio::DBusCallFlags::NONE,
                DESKTOP_NOTIFICATION_DBUS_TIMEOUT_MS,
                None::<&gio::Cancellable>,
                move |result| {
                    let Ok(response) = result else {
                        return;
                    };
                    let Some(notification_id) = desktop_notification_id_from_response(&response)
                    else {
                        return;
                    };

                    state
                        .borrow_mut()
                        .desktop_notification_routes
                        .insert(notification_id, route.clone());
                },
            );
        },
    );
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::glib;
    use super::gtk::ffi;
    use super::gtk::gdk;
    use super::ToVariant;
    use super::{
        clamp_workspace_insert_index_for_pinning, desktop_notification_action_from_signal,
        desktop_notification_activation_token_from_signal,
        desktop_notification_closed_id_from_signal, desktop_notification_id_from_response,
        favorites_prefix_len, font_size_after_delta, ghostty_prefers_dark,
        gtk_system_prefers_dark_from_raw, next_active_workspace_index, queue_session_save_request,
        resolved_system_prefers_dark, sanitize_background_opacity, shortcut_blocked_by_editable,
        shortcut_command_from_key_event, shortcut_dispatch_propagation,
        should_emit_desktop_notification, tab_drag_workspace_seed, use_opaque_window_background,
        validate_workspace_folder_input_with_dirs, window_close_state_from_response,
        workspace_folder_path_from_input, workspace_notification_message, EditableCaptureContext,
        PortalColorSchemePreference, SessionSaveAccess, SessionSaveRequest, WindowCloseAction,
        WindowCloseState, WorkspaceSeedSource, WINDOW_CLOSE_BUTTON_CANCEL,
        WINDOW_CLOSE_BUTTON_CONFIRM,
    };
    use crate::shortcut_config::{
        default_shortcuts, resolve_shortcuts_from_str, EditableCapturePolicy, ShortcutCommand,
    };

    #[test]
    fn tab_focus_recency_preserves_other_tabs_and_toggles_recent_pair() {
        let [a, b, c] = ["a", "b", "c"].map(|id| super::TabFocusTarget {
            workspace_id: format!("workspace-{id}"),
            pane_id: 1,
            tab_id: id.to_string(),
        });
        // Oldest to newest: A is current, B is previous, C is oldest.
        let mut history = vec![c.clone(), b.clone(), a.clone()];
        assert_eq!(super::record_tab_focus(&mut history, b.clone()), Some(2));
        assert_eq!(history, [c.clone(), a.clone(), b.clone()]);
        super::record_tab_focus(&mut history, a.clone());
        assert_eq!(history, [c.clone(), b.clone(), a.clone()]);
        // Choosing the oldest entry retains every other entry in its original order.
        super::record_tab_focus(&mut history, c.clone());
        assert_eq!(history, [b.clone(), a.clone(), c.clone()]);
        super::record_tab_focus(&mut history, c.clone());
        assert_eq!(history, [b, a, c]);
    }

    #[derive(Default)]
    struct TestSessionSaveState {
        persistence_suspended: bool,
        save_queued: bool,
    }

    impl SessionSaveAccess for TestSessionSaveState {
        fn persistence_suspended(&self) -> bool {
            self.persistence_suspended
        }

        fn save_queued(&self) -> bool {
            self.save_queued
        }

        fn set_save_queued(&mut self, queued: bool) {
            self.save_queued = queued;
        }
    }

    #[test]
    fn favorites_prefix_len_counts_only_leading_favorites() {
        let flags = [true, true, false, true, false];
        assert_eq!(favorites_prefix_len(&flags), 2);
    }

    #[test]
    fn sanitize_background_opacity_clamps_invalid_values() {
        assert_eq!(sanitize_background_opacity(f64::NAN), 1.0);
        assert_eq!(sanitize_background_opacity(-0.2), 0.0);
        assert_eq!(sanitize_background_opacity(1.7), 1.0);
        assert_eq!(sanitize_background_opacity(0.42), 0.42);
    }

    #[test]
    fn transparent_window_background_only_applies_below_full_opacity() {
        assert!(!use_opaque_window_background(0.8));
        assert!(use_opaque_window_background(1.0));
        assert!(use_opaque_window_background(5.0));
        assert!(use_opaque_window_background(f64::NAN));
    }

    #[test]
    fn font_size_after_delta_uses_default_when_unset() {
        assert_eq!(font_size_after_delta(None, 12.0, 1.0), 13.0);
    }

    #[test]
    fn font_size_after_delta_clamps_to_supported_range() {
        assert_eq!(font_size_after_delta(Some(1.0), 12.0, -5.0), 1.0);
        assert_eq!(font_size_after_delta(Some(255.0), 12.0, 5.0), 255.0);
    }

    #[test]
    fn desktop_notification_response_and_signal_parsers_match_dbus_shapes() {
        assert_eq!(
            desktop_notification_id_from_response(&(42u32,).to_variant()),
            Some(42)
        );
        assert_eq!(
            desktop_notification_action_from_signal(&(42u32, "default".to_string()).to_variant()),
            Some((42, "default".to_string()))
        );
        assert_eq!(
            desktop_notification_activation_token_from_signal(
                &(42u32, "token-123".to_string()).to_variant()
            ),
            Some((42, "token-123".to_string()))
        );
        assert_eq!(
            desktop_notification_closed_id_from_signal(&(42u32, 2u32).to_variant()),
            Some(42)
        );
    }

    #[test]
    fn queue_session_save_request_sets_queued_once() {
        let state = Rc::new(RefCell::new(TestSessionSaveState::default()));

        assert_eq!(
            queue_session_save_request(&state),
            SessionSaveRequest::FlushOnIdle
        );
        assert!(state.borrow().save_queued);
        assert_eq!(
            queue_session_save_request(&state),
            SessionSaveRequest::Ignore
        );
    }

    #[test]
    fn queue_session_save_request_retries_when_state_is_already_borrowed() {
        let state = Rc::new(RefCell::new(TestSessionSaveState::default()));
        let borrow = state.borrow_mut();

        assert_eq!(
            queue_session_save_request(&state),
            SessionSaveRequest::RetryOnIdle
        );

        drop(borrow);
        assert!(!state.borrow().save_queued);
    }

    #[test]
    fn unpinned_workspace_cannot_move_above_favorites() {
        // Remaining order after removing dragged workspace:
        // [fav, fav, unfav, unfav]
        let after_removal = [true, true, false, false];
        let clamped = clamp_workspace_insert_index_for_pinning(&after_removal, false, 0);
        assert_eq!(clamped, 2);
    }

    #[test]
    fn favorite_workspace_cannot_move_below_unpinned() {
        // Remaining order after removing dragged favorite:
        // [fav, fav, unfav, unfav]
        let after_removal = [true, true, false, false];
        let clamped =
            clamp_workspace_insert_index_for_pinning(&after_removal, true, after_removal.len());
        assert_eq!(clamped, 2);
    }

    #[test]
    fn system_prefers_dark_from_raw_maps_known_values() {
        assert_eq!(
            gtk_system_prefers_dark_from_raw(Some(ffi::GTK_INTERFACE_COLOR_SCHEME_DARK)),
            Some(true)
        );
        assert_eq!(
            gtk_system_prefers_dark_from_raw(Some(ffi::GTK_INTERFACE_COLOR_SCHEME_LIGHT)),
            Some(false)
        );
        assert_eq!(
            gtk_system_prefers_dark_from_raw(Some(ffi::GTK_INTERFACE_COLOR_SCHEME_DEFAULT)),
            Some(false)
        );
        assert_eq!(
            gtk_system_prefers_dark_from_raw(Some(ffi::GTK_INTERFACE_COLOR_SCHEME_UNSUPPORTED)),
            None
        );
    }

    #[test]
    fn portal_color_scheme_preference_resolves_with_gnome_fallback() {
        assert_eq!(
            PortalColorSchemePreference::from_raw(1),
            Some(PortalColorSchemePreference::Dark)
        );
        assert_eq!(
            PortalColorSchemePreference::from_raw(2),
            Some(PortalColorSchemePreference::Light)
        );
        assert_eq!(
            PortalColorSchemePreference::from_raw(0),
            Some(PortalColorSchemePreference::Default)
        );
        assert_eq!(
            resolved_system_prefers_dark(PortalColorSchemePreference::Dark, Some(false)),
            Some(true)
        );
        assert_eq!(
            resolved_system_prefers_dark(PortalColorSchemePreference::Light, Some(true)),
            Some(false)
        );
        assert_eq!(
            resolved_system_prefers_dark(PortalColorSchemePreference::Default, Some(true)),
            Some(true)
        );
        assert_eq!(
            resolved_system_prefers_dark(PortalColorSchemePreference::Unknown, Some(false)),
            Some(false)
        );
    }

    #[test]
    fn ghostty_prefers_dark_uses_system_preference_when_requested() {
        assert!(ghostty_prefers_dark(
            crate::app_config::ColorScheme::System,
            Some(true),
            false
        ));
        assert!(!ghostty_prefers_dark(
            crate::app_config::ColorScheme::System,
            Some(false),
            true
        ));
        assert!(ghostty_prefers_dark(
            crate::app_config::ColorScheme::System,
            None,
            true
        ));
    }

    #[test]
    fn ghostty_prefers_dark_honors_explicit_overrides() {
        assert!(ghostty_prefers_dark(
            crate::app_config::ColorScheme::Dark,
            Some(false),
            false
        ));
        assert!(!ghostty_prefers_dark(
            crate::app_config::ColorScheme::Light,
            Some(true),
            true
        ));
    }

    #[test]
    fn workspace_notification_message_prefers_title_and_body() {
        assert_eq!(
            workspace_notification_message("Codex", "Turn complete"),
            "Codex: Turn complete"
        );
        assert_eq!(workspace_notification_message("Codex", ""), "Codex");
        assert_eq!(
            workspace_notification_message("", "Turn complete"),
            "Turn complete"
        );
        assert_eq!(
            workspace_notification_message("  ", "  "),
            "Process needs attention"
        );
    }

    #[test]
    fn desktop_notifications_only_fire_for_background_workspaces() {
        assert!(should_emit_desktop_notification(true, false, false, false));
        assert!(should_emit_desktop_notification(true, true, false, false));
        assert!(should_emit_desktop_notification(true, true, true, false));
        assert!(!should_emit_desktop_notification(
            false, false, false, false
        ));
        assert!(!should_emit_desktop_notification(true, true, true, true));
    }

    #[test]
    fn shortcut_command_from_key_event_uses_default_registry_bindings() {
        let shortcuts = default_shortcuts();

        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::T,
                gdk::ModifierType::CONTROL_MASK
            ),
            Some(ShortcutCommand::NewTerminal)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::Down,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ),
            Some(ShortcutCommand::NextWorkspace)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::F,
                gdk::ModifierType::CONTROL_MASK
            ),
            Some(ShortcutCommand::SurfaceFind)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::C,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::C,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ),
            Some(ShortcutCommand::TerminalCopy)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::Q,
                gdk::ModifierType::CONTROL_MASK
            ),
            Some(ShortcutCommand::QuitApp)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::N,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::NewInstance)
        );
        assert_eq!(
            shortcut_command_from_key_event(&shortcuts, gdk::Key::F11, gdk::ModifierType::empty()),
            Some(ShortcutCommand::ToggleFullscreen)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::comma,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ),
            Some(ShortcutCommand::FocusLeft)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::period,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ),
            Some(ShortcutCommand::FocusRight)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::D,
                gdk::ModifierType::CONTROL_MASK
            ),
            Some(ShortcutCommand::SplitRight)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::D,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::D,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ),
            Some(ShortcutCommand::SplitDown)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::D,
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SHIFT_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK
            ),
            Some(ShortcutCommand::ToggleSidebar)
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            ),
            Some(ShortcutCommand::ToggleTopBar)
        );
    }

    #[test]
    fn shortcut_command_from_key_event_honors_remaps_and_disables_old_binding() {
        let shortcuts = resolve_shortcuts_from_str(
            r#"{
                "shortcuts": {
                    "toggle_sidebar": "<Ctrl><Alt>b"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::B,
                gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK
            ),
            Some(ShortcutCommand::ToggleSidebar)
        );
    }

    #[test]
    fn shortcut_command_from_key_event_respects_explicit_unbinds() {
        let shortcuts = resolve_shortcuts_from_str(
            r#"{
                "shortcuts": {
                    "toggle_sidebar": null
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
    }

    #[test]
    fn shortcut_command_from_key_event_honors_super_remaps() {
        let shortcuts = resolve_shortcuts_from_str(
            r#"{
                "shortcuts": {
                    "toggle_sidebar": "<Super>b"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            shortcut_command_from_key_event(
                &shortcuts,
                gdk::Key::M,
                gdk::ModifierType::CONTROL_MASK
            ),
            None
        );
        assert_eq!(
            shortcut_command_from_key_event(&shortcuts, gdk::Key::B, gdk::ModifierType::SUPER_MASK),
            Some(ShortcutCommand::ToggleSidebar)
        );
    }

    #[test]
    fn shortcut_dispatch_propagation_stops_only_when_window_claims_shortcut() {
        assert_eq!(shortcut_dispatch_propagation(true), glib::Propagation::Stop);
        assert_eq!(
            shortcut_dispatch_propagation(false),
            glib::Propagation::Proceed
        );
    }

    #[test]
    fn shortcut_blocked_by_editable_only_bypasses_non_global_shortcuts() {
        assert!(shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFind,
            EditableCapturePolicy::BypassInEditable,
            EditableCaptureContext { gtk_editable: true }
        ));
        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFind,
            EditableCapturePolicy::AlwaysCapture,
            EditableCaptureContext { gtk_editable: true }
        ));
        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFind,
            EditableCapturePolicy::BypassInEditable,
            EditableCaptureContext::default()
        ));
    }

    #[test]
    fn next_active_workspace_index_preserves_current_active_workspace() {
        let remaining = ["source-b", "destination", "other"];
        assert_eq!(
            next_active_workspace_index(&remaining, Some("destination"), 0),
            1
        );
    }

    #[test]
    fn next_active_workspace_index_falls_back_to_removed_slot_when_active_is_gone() {
        let remaining = ["left", "right"];
        assert_eq!(next_active_workspace_index(&remaining, Some("gone"), 1), 1);
    }

    #[test]
    fn tab_drag_workspace_seed_uses_terminal_cwd_for_folder_path() {
        let seed = tab_drag_workspace_seed(
            WorkspaceSeedSource {
                workspace_cwd: Some("/workspace".to_string()),
                workspace_folder_path: Some("/workspace".to_string()),
            },
            "Project Shell",
            Some("/project".to_string()),
        );

        assert_eq!(seed.name, "Project Shell");
        assert_eq!(seed.cwd.as_deref(), Some("/project"));
        assert_eq!(seed.folder_path.as_deref(), Some("/project"));
    }

    #[test]
    fn tab_drag_workspace_seed_uses_workspace_directory_for_non_terminal_tab() {
        let seed = tab_drag_workspace_seed(
            WorkspaceSeedSource {
                workspace_cwd: Some("/workspace-cwd".to_string()),
                workspace_folder_path: Some("/workspace-folder".to_string()),
            },
            "Keybinds",
            None,
        );

        assert_eq!(seed.name, "Keybinds");
        assert_eq!(seed.cwd.as_deref(), Some("/workspace-folder"));
        assert_eq!(seed.folder_path.as_deref(), Some("/workspace-folder"));
    }

    #[test]
    fn workspace_folder_path_input_expands_home_and_relative_paths() {
        let home = std::path::Path::new("/home/tester");
        let current = std::path::Path::new("/tmp/current");

        assert_eq!(
            workspace_folder_path_from_input("~/project", Some(home), Some(current)).unwrap(),
            std::path::PathBuf::from("/home/tester/project")
        );
        assert_eq!(
            workspace_folder_path_from_input("relative", Some(home), Some(current)).unwrap(),
            std::path::PathBuf::from("/tmp/current/relative")
        );
    }

    #[test]
    fn workspace_folder_path_input_rejects_empty_value() {
        assert_eq!(
            workspace_folder_path_from_input("  ", None, None).unwrap_err(),
            "Enter a folder path"
        );
    }

    #[test]
    fn workspace_folder_validation_accepts_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let selection =
            validate_workspace_folder_input_with_dirs(dir.path().to_str().unwrap(), None, None)
                .unwrap();

        assert_eq!(selection.path_text, dir.path().to_string_lossy());
        assert_eq!(
            selection.name,
            dir.path().file_name().unwrap().to_string_lossy()
        );
    }

    #[test]
    fn workspace_folder_validation_rejects_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-folder");
        std::fs::write(&file, "content").unwrap();

        let error = validate_workspace_folder_input_with_dirs(file.to_str().unwrap(), None, None)
            .unwrap_err();

        assert!(error.ends_with(" is not a folder"));
    }

    #[test]
    fn window_close_state_confirms_once_and_defaults_to_cancel() {
        let mut close = WindowCloseState::default();

        assert_eq!(close.request(), WindowCloseAction::Confirm);
        assert_eq!(close.request(), WindowCloseAction::Ignore);
        assert!(!close.resolve(WINDOW_CLOSE_BUTTON_CANCEL));
        assert_eq!(close, WindowCloseState::default());

        assert_eq!(close.request(), WindowCloseAction::Confirm);
        assert!(close.resolve(WINDOW_CLOSE_BUTTON_CONFIRM));
        assert_eq!(
            close,
            window_close_state_from_response(WINDOW_CLOSE_BUTTON_CONFIRM)
        );
        assert_eq!(close.request(), WindowCloseAction::Proceed);
    }
}
