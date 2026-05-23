use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::gdk::prelude::ToplevelExt;
use gtk::gio;
use gtk::glib;
use gtk::glib::variant::ToVariant;
use gtk4 as gtk;
use libadwaita as adw;

use crate::app_config;
use crate::control_bridge::{ControlCommand, WorkspaceTarget};
use crate::keybind_editor;
use crate::layout_state::{
    self, AppSessionState, LayoutNodeState, LoadedSession, PaneState, WorkspaceState,
};
use crate::pane::{self, PaneCallbacks};
use crate::shortcut_config::{
    self, EditableCapturePolicy, ResolvedShortcutConfig, ShortcutCommand, ShortcutId,
};
use crate::split_tree::{self, SplitTreeContainer};

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

struct Workspace {
    id: String,
    name: String,
    /// The root widget in the content stack for this workspace.
    root: gtk::Widget,
    /// Manages the split tree data model and async widget rebuild.
    split_container: Rc<SplitTreeContainer>,
    /// The sidebar row widget.
    sidebar_row: gtk::ListBoxRow,
    /// Name label in sidebar row.
    name_label: gtk::Label,
    /// New-Claude-session icon. Hidden when any tab in this workspace has a
    /// `pin_command` (the row swaps to the power toggle in that case).
    claude_button: gtk::Button,
    /// New-Codex-session icon. Hidden alongside `claude_button` under the same
    /// rule.
    codex_button: gtk::Button,
    /// Open-in-IDEA icon. Spawns IntelliJ IDEA on the workspace's folder
    /// (preferring `folder_path`, falling back to the live cwd). Hidden
    /// alongside `claude_button` / `codex_button` under the same rule.
    idea_button: gtk::Button,
    /// Power toggle for pinned-command tabs. Visible only when at least one
    /// tab in this workspace has a `pin_command`. ON → run all of them; OFF →
    /// SIGINT all of them.
    power_button: gtk::ToggleButton,
    /// Notification dot in the sidebar row.
    notify_dot: gtk::Label,
    /// Notification message label in the sidebar row.
    notify_label: gtk::Label,
    /// Whether this workspace has unread notifications.
    unread: bool,
    /// Whether this workspace is favorited/pinned to top.
    favorite: bool,
    /// Optional accent color (hex like "#3584e4") shown as a 4px left border on
    /// the sidebar row. None = no accent.
    custom_color: Option<String>,
    /// Last known working directory from the terminal (via OSC 7).
    cwd: Rc<RefCell<Option<String>>>,
    /// The folder path this workspace was opened with.
    folder_path: Option<String>,
    /// Path label shown below workspace name in sidebar.
    #[allow(dead_code)]
    path_label: gtk::Label,
    /// Chevron toggle that opens/closes the per-workspace session list.
    /// Hidden when the workspace has no live agent tabs.
    expander_button: gtk::ToggleButton,
    /// Animated revealer wrapping the session list.
    sessions_revealer: gtk::Revealer,
    /// Container repopulated by `refresh_workspace_sessions` with one row per
    /// live agent tab in this workspace.
    sessions_box: gtk::Box,
    /// One-shot flag: workspaces restored from disk with `expanded: true` need
    /// to be re-expanded *after* `refresh_workspace_sessions` has populated
    /// their session rows (otherwise the refresh would force-collapse them
    /// when no rows have been added yet). The refresh consumes this flag.
    restore_expanded: Cell<bool>,
}

pub(crate) struct AppState {
    app: adw::Application,
    window: adw::ApplicationWindow,
    top_bar: Option<adw::HeaderBar>,
    top_bar_visible: bool,
    config: Rc<RefCell<app_config::AppConfig>>,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    workspaces: Vec<Workspace>,
    active_idx: usize,
    shortcuts: Rc<ResolvedShortcutConfig>,
    stack: gtk::Stack,
    sidebar_list: gtk::ListBox,
    /// ListBox for "command" workspaces (any tab has a `pin_command`). Lives
    /// in its own resizable section between the main workspaces list and the
    /// Recent Sessions panel.
    commands_list: gtk::ListBox,
    /// Outer container for the COMMANDS section. Hidden when there are no
    /// command workspaces.
    commands_section: gtk::Box,
    /// The middle vertical Paned: commands_section (start) / recent_sessions
    /// (end). Held so the layout helpers can reach it. The outer sidebar
    /// paned holds workspaces (start) and this middle paned (end).
    #[allow(dead_code)]
    middle_paned: gtk::Paned,
    paned: gtk::Paned,
    /// Persisted pixel height of the RECENT SESSIONS section. 0 means the
    /// user hasn't dragged the inner sidebar divider yet — natural sizing
    /// applies on next show.
    recent_sessions_height: Rc<Cell<i32>>,
    /// Set to true once `apply_recent_sessions_height` has had its first
    /// chance to apply the persisted position (i.e. allocation is ready).
    /// Until then, position-notify events from GTK's initial layout pass
    /// would clobber the loaded value with whatever default position GTK
    /// chose, so the save handler ignores notifications while this is false.
    recent_sessions_apply_done: Rc<Cell<bool>>,
    /// Persisted pixel height of the entire bottom stack (COMMANDS + RECENT
    /// SESSIONS together). Sampled as `outer_paned.alloc - outer_paned.pos`
    /// from the outer divider, so it only changes when the user drags the
    /// workspaces-vs-bottom divider.
    bottom_stack_height: Rc<Cell<i32>>,
    /// One-shot flag mirroring `recent_sessions_apply_done` for the outer
    /// paned divider (workspaces vs. commands+recent stack).
    bottom_stack_apply_done: Rc<Cell<bool>>,
    sidebar_animation: Option<adw::TimedAnimation>,
    sidebar_animation_epoch: u64,
    sidebar_expanded_width: i32,
    persistence_suspended: bool,
    save_queued: bool,
    workspace_dragging: Option<String>,
    /// Outer container for the sticky-bottom "Recent Sessions" section. Hidden
    /// entirely when there are no sessions to show.
    recent_sessions_section: gtk::Box,
    /// Inner box (inside a ScrolledWindow) that holds the row buttons. Cleared
    /// and repopulated by `refresh_recent_sessions_section` whenever the
    /// sidecar directory changes.
    recent_sessions_rows: gtk::Box,
    /// Last sidecar dir snapshot used to decide whether the section needs
    /// rebuilding. Avoids parsing transcripts on every wakeup.
    recent_sessions_snapshot: Vec<(String, std::time::SystemTime)>,
    /// Cached result of `recent_sessions(usize::MAX)`. Recomputed only when
    /// `recent_sessions_snapshot` changes. Both `refresh_recent_sessions_section`
    /// and `refresh_workspace_sessions` read from this — without the cache they
    /// each call `recent_sessions()` (which tail-reads every transcript on disk)
    /// independently per trigger, doubling the heaviest cost in the refresh.
    recent_sessions_pool: Vec<crate::limux_tab_sidecar::RecentSession>,
    /// `gio::FileMonitor` watching `~/.config/limux-tabs/`. Holding it keeps
    /// the inotify subscription alive; dropping unsubscribes.
    _sidecar_monitor: Option<gio::FileMonitor>,
    _theme_portal_signal: Option<gio::SignalSubscription>,
    _theme_gnome_settings: Option<gio::Settings>,
    _theme_gnome_signal: Option<glib::SignalHandlerId>,
}

impl AppState {
    fn active_workspace(&self) -> Option<&Workspace> {
        self.workspaces.get(self.active_idx)
    }

    fn workspace_for_widget(&self, widget: &gtk::Widget) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .find(|workspace| widget.is_ancestor(&workspace.root))
    }
}

fn workspace_ref(id: &str) -> String {
    format!("workspace:{id}")
}

fn surface_ref(id: &str) -> String {
    format!("surface:{id}")
}

fn normalize_workspace_handle(raw: &str) -> &str {
    raw.trim()
        .strip_prefix("workspace:")
        .unwrap_or_else(|| raw.trim())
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
const SPLIT_RATIO_STATE_KEY: &str = "limux-split-ratio-state";
const PORTAL_DESKTOP_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SETTINGS_INTERFACE: &str = "org.freedesktop.portal.Settings";
const PORTAL_APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
const PORTAL_COLOR_SCHEME_KEY: &str = "color-scheme";
const GNOME_INTERFACE_SCHEMA: &str = "org.gnome.desktop.interface";
const GNOME_COLOR_SCHEME_KEY: &str = "color-scheme";
const PORTAL_THEME_READ_TIMEOUT_MS: i32 = 500;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PortalColorSchemePreference {
    #[default]
    Unknown,
    Default,
    Dark,
    Light,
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
                    // Layout/tab changes may have added or closed agent tabs;
                    // the sidecar FS watcher doesn't fire on tab close, so we
                    // refresh per-workspace session expansions here. Cheap
                    // (O(workspaces*tabs) small json reads) and naturally
                    // batched onto idle alongside the save.
                    refresh_workspace_sessions(&state);
                }
            });
        }
    }
}

fn save_session_now(state: &State) {
    let session = snapshot_session_state(state);
    if let Err(err) = layout_state::save_session_atomic(&session) {
        eprintln!("limux: failed to save session state: {err}");
    }
}

fn suspend_persistence(state: &State, suspended: bool) {
    state.borrow_mut().persistence_suspended = suspended;
}

fn apply_loaded_session(state: &State, loaded: LoadedSession) {
    suspend_persistence(state, true);

    apply_top_bar_state_immediately(state, loaded.state.top_bar_visible);

    let restored_any = !loaded.state.workspaces.is_empty();
    if restored_any {
        for workspace in &loaded.state.workspaces {
            add_workspace_from_state(state, workspace);
        }
        restore_active_workspace(state, loaded.state.active_workspace_index);
        apply_sidebar_state_immediately(state, &loaded.state.sidebar);
    }

    suspend_persistence(state, false);

    if restored_any || matches!(loaded.source, layout_state::SessionLoadSource::Legacy) {
        save_session_now(state);
    }
}

fn restore_active_workspace(state: &State, index: usize) {
    let clamped = {
        let s = state.borrow();
        if s.workspaces.is_empty() {
            return;
        }
        index.min(s.workspaces.len() - 1)
    };
    switch_workspace(state, clamped);
    select_active_workspace_row(state);
}

fn apply_sidebar_state_immediately(state: &State, sidebar_state: &layout_state::SidebarState) {
    let (paned, sidebar, width) = {
        let mut s = state.borrow_mut();
        s.sidebar_expanded_width = sidebar_state.width.max(SIDEBAR_WIDTH);
        s.recent_sessions_height
            .set(sidebar_state.recent_sessions_height.max(0));
        s.bottom_stack_height
            .set(sidebar_state.bottom_stack_height.max(0));
        let sidebar = match s.paned.start_child() {
            Some(sidebar) => sidebar,
            None => return,
        };
        (s.paned.clone(), sidebar, s.sidebar_expanded_width)
    };

    if sidebar_state.visible {
        sidebar.set_visible(true);
        paned.set_position(width);
    } else {
        // Apply restored sidebar visibility directly; using the animated toggle path during
        // startup would create flicker and extra persistence churn while restore is suspended.
        sidebar.set_visible(false);
        paned.set_position(0);
    }
}

fn apply_top_bar_state_immediately(state: &State, visible: bool) {
    state.borrow_mut().top_bar_visible = visible;
    sync_top_bar_visibility(state);
}

/// Apply the persisted RECENT SESSIONS height to the inner sidebar paned.
///
/// The paned's allocation isn't always ready at map time, so this function
/// reschedules itself on a short timeout if `allocation().height() == 0`,
/// up to ~1 second total before giving up.
/// Restore both sidebar dividers from the persisted heights. With
/// `resize_end_child(false)` on both paneds, RECENT and the bottom stack
/// stay anchored to their stored sizes — dragging the outer divider only
/// resizes COMMANDS, dragging the middle divider only resizes RECENT.
///
/// Stored values use GTK's `paned.alloc - paned.position` convention:
///   - `bottom_stack_height` = outer's end-child slot (COMMANDS+RECENT area)
///   - `recent_sessions_height` = middle's end-child slot (just RECENT)
fn apply_sidebar_paned_layout(
    outer: &gtk::Paned,
    middle: &gtk::Paned,
    state: &State,
    attempt: u32,
) {
    let (commands_visible, recent_visible, stored_bottom, stored_recent, both_done) = {
        let s = state.borrow();
        (
            s.commands_section.is_visible(),
            s.recent_sessions_section.is_visible(),
            s.bottom_stack_height.get().max(0),
            s.recent_sessions_height.get().max(0),
            s.bottom_stack_apply_done.get() && s.recent_sessions_apply_done.get(),
        )
    };
    if both_done {
        return;
    }
    if !commands_visible && !recent_visible {
        return;
    }
    let outer_height = outer.allocation().height();
    if outer_height <= 0 {
        if attempt < 50 {
            let outer = outer.clone();
            let middle = middle.clone();
            let state = state.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(20), move || {
                apply_sidebar_paned_layout(&outer, &middle, &state, attempt + 1);
            });
        }
        return;
    }
    // Claim both apply slots before touching paned positions so the notify
    // handlers can save subsequent user drags.
    {
        let s = state.borrow();
        s.bottom_stack_apply_done.set(true);
        s.recent_sessions_apply_done.set(true);
    }
    // Outer divider — pin the bottom stack to its stored total.
    if stored_bottom > 0 {
        let new_outer = (outer_height - stored_bottom).max(60);
        if outer.position() != new_outer {
            outer.set_position(new_outer);
        }
    }
    // Middle divider — defer until GTK has reallocated middle from the new
    // outer position. If we set middle.position here, middle.allocation() is
    // still the pre-layout value (often 0 or tiny if middle was just made
    // visible), so set_position clamps and RECENT lands far from its stored
    // slot. apply_middle_position_when_ready retries on a short timeout
    // until middle has been allocated, then computes the target from the
    // fresh allocation (which matches the save-side formula exactly).
    if commands_visible && recent_visible && stored_recent > 0 {
        apply_middle_position_when_ready(middle.clone(), stored_recent, 0);
    }
}

/// Park `middle_paned`'s divider so RECENT ends up at exactly `stored_recent`
/// pixels tall, retrying until middle has been allocated. Companion to
/// `apply_sidebar_paned_layout` — runs in a deferred timeout so the outer
/// paned's set_position has time to propagate into middle's allocation.
fn apply_middle_position_when_ready(middle: gtk::Paned, stored_recent: i32, attempt: u32) {
    let alloc = middle.allocation().height();
    if alloc <= 0 || alloc < stored_recent {
        if attempt < 50 {
            glib::timeout_add_local_once(std::time::Duration::from_millis(20), move || {
                apply_middle_position_when_ready(middle, stored_recent, attempt + 1);
            });
        }
        return;
    }
    let target = (alloc - stored_recent).max(0);
    if middle.position() != target {
        middle.set_position(target);
    }
}

fn snapshot_session_state(state: &State) -> AppSessionState {
    let s = state.borrow();
    let sidebar_visible = sidebar_is_visible(&s);
    let sidebar_width = if sidebar_visible {
        s.paned.position()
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
            WorkspaceState {
                name: workspace.name.clone(),
                favorite: workspace.favorite,
                cwd,
                folder_path,
                custom_color: workspace.custom_color.clone(),
                expanded: workspace.expander_button.is_active(),
                layout: workspace
                    .split_container
                    .tree()
                    .snapshot(working_directory.as_deref()),
            }
        })
        .collect();

    layout_state::normalize_session(AppSessionState {
        version: layout_state::SESSION_VERSION,
        active_workspace_index: s.active_idx,
        top_bar_visible: s.top_bar_visible,
        sidebar: layout_state::SidebarState {
            visible: sidebar_visible,
            width: sidebar_width,
            recent_sessions_height: s.recent_sessions_height.get(),
            bottom_stack_height: s.bottom_stack_height.get(),
        },
        workspaces,
    })
}

fn sidebar_is_visible(state: &AppState) -> bool {
    state
        .paned
        .start_child()
        .map(|sidebar| sidebar.is_visible() && state.paned.position() > 10)
        .unwrap_or(false)
}

fn begin_window_move_from_widget(
    widget: &impl IsA<gtk::Widget>,
    window: &adw::ApplicationWindow,
    device: &gtk::gdk::Device,
    button: i32,
    x: f64,
    y: f64,
    timestamp: u32,
) {
    let Some((surface_x, surface_y)) = widget.translate_coordinates(window, x, y) else {
        return;
    };
    let Some(surface) = window.surface() else {
        return;
    };
    let Ok(toplevel) = surface.dynamic_cast::<gtk::gdk::Toplevel>() else {
        return;
    };
    toplevel.begin_move(device, button, surface_x, surface_y, timestamp);
}

fn split_ratio_state(paned: &gtk::Paned) -> Option<Rc<RefCell<f64>>> {
    unsafe {
        paned
            .data::<Rc<RefCell<f64>>>(SPLIT_RATIO_STATE_KEY)
            .map(|ptr| ptr.as_ref().clone())
    }
}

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

fn build_workspace_root(
    state: &State,
    shortcuts: &Rc<ResolvedShortcutConfig>,
    ws_id: &str,
    working_directory: Option<&str>,
    layout: &LayoutNodeState,
) -> (gtk::Widget, Rc<SplitTreeContainer>) {
    let tree_node = split_tree::build_split_node_from_layout(
        state,
        shortcuts,
        ws_id,
        working_directory,
        layout,
    );
    let container = SplitTreeContainer::new_from_tree(state, tree_node);
    let root = container.widget().clone().upcast::<gtk::Widget>();
    (root, container)
}

fn apply_ratio_value(
    paned: &gtk::Paned,
    orientation: gtk::Orientation,
    ratio: f64,
    applying: &Rc<Cell<bool>>,
) -> bool {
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
    applying.set(true);
    paned.set_position(layout_state::split_position_from_ratio(ratio, size));
    update_split_ratio_state(paned, ratio);
    applying.set(false);
    true
}

pub(crate) fn apply_split_ratio_after_layout(
    paned: &gtk::Paned,
    orientation: gtk::Orientation,
    ratio_cell: Rc<RefCell<f64>>,
    applying: Rc<Cell<bool>>,
) {
    // Capture the ratio by value for the initial idle callback so that early
    // position_notify events (which may corrupt the cell) don't affect it.
    let initial_ratio = *ratio_cell.borrow();

    let paned_for_idle = paned.clone();
    let applying_for_idle = applying.clone();
    glib::idle_add_local_once(move || {
        apply_ratio_value(
            &paned_for_idle,
            orientation,
            initial_ratio,
            &applying_for_idle,
        );
    });

    let paned_for_map = paned.clone();
    // Re-apply the current data model ratio on every map event (workspace switches).
    // Reads from the cell so drag-adjusted ratios are restored correctly.
    paned.connect_map(move |_| {
        let ratio = *ratio_cell.borrow();
        apply_ratio_value(&paned_for_map, orientation, ratio, &applying);
    });
}

pub(crate) fn attach_split_position_persistence(state: &State, paned: &gtk::Paned) {
    update_split_ratio_state(paned, layout_state::DEFAULT_SPLIT_RATIO);
    let state = state.clone();
    paned.connect_position_notify(move |paned| {
        let allocation = paned.allocation();
        let size = if paned.orientation() == gtk::Orientation::Horizontal {
            allocation.width()
        } else {
            allocation.height()
        };
        let ratio = layout_state::snapshot_split_ratio(
            paned.position(),
            size,
            split_ratio_state(paned).map(|ratio| *ratio.borrow()),
        );
        update_split_ratio_state(paned, ratio);
        request_session_save(&state);
    });
}

// ---------------------------------------------------------------------------
// CSS
// ---------------------------------------------------------------------------

const HOST_ENTRY_CSS_CLASS: &str = "limux-host-entry";
const WORKSPACE_RENAME_ENTRY_CSS_CLASS: &str = "limux-ws-rename-entry";
const WORKSPACE_RENAME_ENTRY_CSS_CLASSES: [&str; 2] =
    [HOST_ENTRY_CSS_CLASS, WORKSPACE_RENAME_ENTRY_CSS_CLASS];

const BASE_CSS: &str = r#"
:root {
    --limux-host-entry-bg: rgba(255, 255, 255, 0.98);
    --limux-host-entry-fg: rgba(15, 23, 42, 0.96);
    --limux-host-entry-border: rgba(15, 23, 42, 0.16);
    --limux-host-entry-border-focus: rgba(0, 145, 255, 0.72);
    --limux-host-entry-placeholder: rgba(15, 23, 42, 0.5);
}
@media (prefers-color-scheme: dark) {
    :root {
        --limux-host-entry-bg: rgba(44, 44, 48, 0.98);
        --limux-host-entry-fg: rgba(255, 255, 255, 0.96);
        --limux-host-entry-border: rgba(255, 255, 255, 0.14);
        --limux-host-entry-border-focus: rgba(0, 145, 255, 0.78);
        --limux-host-entry-placeholder: rgba(255, 255, 255, 0.48);
    }
}
.limux-host-entry {
    background-color: var(--limux-host-entry-bg);
    color: var(--limux-host-entry-fg);
    border: 1px solid var(--limux-host-entry-border);
    border-radius: 6px;
    caret-color: currentColor;
}
.limux-host-entry:focus-within {
    border-color: var(--limux-host-entry-border-focus);
}
.limux-host-entry text {
    background-color: transparent;
    color: var(--limux-host-entry-fg);
}
.limux-host-entry text placeholder {
    color: var(--limux-host-entry-placeholder);
}
.limux-host-entry image {
    color: var(--limux-host-entry-placeholder);
}
.limux-sidebar {
    background-color: @window_bg_color;
    color: @window_fg_color;
    border-right: 1px solid alpha(@window_fg_color, 0.08);
}
/* Hide the vertical scrollbar in sidebar scroll-containers but keep scrolling
 * itself working — the bar would otherwise eat horizontal space and clutter
 * a narrow column. Targets both the workspace list and the Recent Sessions
 * section (and the commands list, which shares the same chrome). */
.limux-sidebar scrollbar.vertical,
.limux-recent-section scrollbar.vertical {
    background: transparent;
    border: none;
    min-width: 0;
    opacity: 0;
}
.limux-sidebar scrollbar.vertical slider,
.limux-recent-section scrollbar.vertical slider {
    background: transparent;
    min-width: 0;
}
.limux-sidebar-row-box {
    /* padding-right is 0 (was 4) and margin-right is 0 (was 1) so the
     * per-workspace sessions_box can fill the row's interior all the way to
     * the row's right edge. The top strip (workspace name + icons), the
     * folder-path label, and the notify label each have their own
     * `margin-right` below to keep their visual position unchanged — only
     * the sessions block claims the reclaimed pixels. */
    padding: 8px 0px 8px 3px;
    border-radius: 6px;
    margin: 2px 0px 2px 1px;
}
/* Drop the default ListBoxRow theme padding on the right so workspace rows
 * (and therefore the sessions block within) can reach all the way to the
 * sidebar's vertical separator. */
.limux-sidebar listbox > row {
    padding-right: 0;
}
.limux-ws-top-row,
.limux-ws-path,
.limux-notify-msg,
.limux-notify-msg-unread {
    margin-right: 7px;
}
.limux-ws-name {
    color: alpha(@window_fg_color, 0.72);
    font-size: 15px;
}
row:selected .limux-ws-name {
    color: @window_fg_color;
}
.limux-ws-star-btn {
    color: alpha(@window_fg_color, 0.45);
    border: none;
    min-height: 0;
    min-width: 0;
    padding: 0 4px;
    font-size: 22px;
}
.limux-ws-star-btn:hover {
    color: alpha(@window_fg_color, 0.9);
}
row:selected .limux-ws-star-btn {
    color: alpha(@window_fg_color, 0.85);
}
.limux-ws-star-btn-active {
    color: @accent_bg_color;
}
.limux-ws-rename-entry {
    min-height: 0;
    padding: 0 4px;
    margin: 0;
}
/* Workspace accent color: 4px solid left border on the row. The actual color
 * is injected per-row via an inline CssProvider that overrides
 * border-left-color. Without an accent the row gets no class and renders flush.
 */
.limux-ws-row-colored {
    border-left: 4px solid transparent;
    padding-left: 0px;
}
.limux-ws-color-swatch {
    min-width: 0;
    min-height: 0;
    padding: 0;
    border-radius: 4px;
    border: 1px solid alpha(@window_fg_color, 0.15);
}
/* Power toggle for pinned-command workspaces. Off = neutral grey; on = green
 * fg so the user can see at a glance that commands are running. */
.limux-ws-power-btn {
    color: alpha(@window_fg_color, 0.45);
    border: none;
    min-height: 0;
    min-width: 0;
    padding: 0 4px;
    font-size: 18px;
}
.limux-ws-power-btn:hover {
    color: alpha(@window_fg_color, 0.9);
}
.limux-ws-power-btn:checked {
    color: #33d17a;
}
row:selected .limux-ws-power-btn {
    color: alpha(@window_fg_color, 0.85);
}
row:selected .limux-ws-power-btn:checked {
    color: #33d17a;
}
.limux-notify-dot {
    color: @accent_bg_color;
    font-size: 10px;
    margin-right: 6px;
}
.limux-notify-dot-hidden {
    color: transparent;
    font-size: 10px;
    margin-right: 6px;
}
.limux-notify-msg {
    color: alpha(@window_fg_color, 0.35);
    font-size: 11px;
}
.limux-notify-msg-unread {
    color: alpha(@accent_bg_color, 0.9);
    font-size: 11px;
}
.limux-sidebar-row-unread {
    background-color: alpha(@accent_bg_color, 0.16);
    border-left: 3px solid @accent_bg_color;
    border-radius: 6px;
    margin-left: 0;
    margin-right: 0;
}
.limux-sidebar-row-unread .limux-ws-name {
    color: @window_fg_color;
    font-weight: 700;
}
.limux-drop-above .limux-sidebar-row-box {
    border-radius: 0;
    box-shadow: 0 -2px 0 0 @accent_bg_color;
}
.limux-drop-below .limux-sidebar-row-box {
    border-radius: 0;
    box-shadow: 0 2px 0 0 @accent_bg_color;
}
/* Workspace merge-on-drop: dropping a workspace row onto the middle of
 * another row absorbs all of its tabs into the target. The visual fills the
 * row with a softer accent tint to distinguish it from the thin reorder
 * indicator above. */
.limux-drop-merge .limux-sidebar-row-box {
    background-color: alpha(@accent_bg_color, 0.22);
    box-shadow: inset 0 0 0 1px alpha(@accent_bg_color, 0.6);
}
.limux-tab-drop-target {
    background-color: alpha(@accent_bg_color, 0.18);
    border-radius: 8px;
}
.limux-sidebar row:drop(active) {
    box-shadow: none;
}
.limux-sidebar-title {
    color: alpha(@window_fg_color, 0.55);
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 1px;
}
.limux-sidebar-btn {
    background: alpha(@window_fg_color, 0.08);
    color: alpha(@window_fg_color, 0.7);
    border: 1px solid transparent;
    border-radius: 6px;
    padding: 6px 12px;
    min-height: 0;
    transition: all 200ms ease;
}
.limux-sidebar-btn:hover {
    background: alpha(@window_fg_color, 0.14);
    color: @window_fg_color;
}
.limux-sidebar-btn-trash {
    background: alpha(@error_color, 0.16);
    color: @error_color;
    border: 1px solid alpha(@error_color, 0.4);
}
.limux-sidebar-btn-trash-hover {
    background: alpha(@error_color, 0.26);
    color: @error_color;
    border: 1px solid alpha(@error_color, 0.7);
}
.limux-tab-drag-active {
    background-color: alpha(@accent_bg_color, 0.12);
    border-width: 1px;
    border-style: dashed;
    border-color: alpha(@accent_bg_color, 0.6);
    border-radius: 8px;
}
.limux-sidebar-btn.limux-tab-drop-target {
    background-color: alpha(@accent_bg_color, 0.28);
    border-color: alpha(@accent_bg_color, 0.9);
}
.limux-ws-path {
    color: alpha(@window_fg_color, 0.3);
    font-size: 12px;
}
row:selected .limux-ws-path {
    color: alpha(@window_fg_color, 0.5);
}
.limux-content {
    background-color: @window_bg_color;
}
/* Sticky-bottom "Recent Sessions" section: a 3-row list of agent sessions
 * (claude/codex) ordered by recency. Title mimics the WORKSPACES header.
 * No border-top here — the gtk::Paned handle above the section already draws
 * the separator line; adding our own makes it look "double". */
.limux-recent-section {
    padding-top: 2px;
}
.limux-recent-title {
    color: alpha(@window_fg_color, 0.55);
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 1px;
    margin: 4px 12px 4px 12px;
}
.limux-recent-row {
    background: transparent;
    border: none;
    border-radius: 6px;
    margin: 1px 2px 1px 4px;
    padding: 4px 4px 4px 6px;
    min-height: 0;
}
.limux-recent-row:hover {
    background-color: alpha(@window_fg_color, 0.10);
}
/* Session-row accent bars: 4px-wide vertical stripe widgets prepended into
 * the row, with per-stripe inline CssProvider injecting the workspace and
 * (when set) tab colors. Two-stripe rows space the bars apart so the colors
 * read as distinct, not as a single thick swatch. Corners stay square (the
 * stripes are inside the button's padding box, so the button's border-radius
 * doesn't clip them).
 *
 * This replaces the earlier Pango `<span background>` tints on the workspace
 * and tab title segments — those stacked too loudly against the
 * `.limux-ws-attention` / `.limux-ws-working` row backgrounds and read as a
 * "traffic light". */
.limux-recent-row-stripe {
    min-width: 2px;
    border-radius: 0;
}
/* Time-bucket delimiter rendered between Recent Sessions rows. Same dim,
 * letter-spaced look as the section title so it reads as a subgroup label
 * rather than competing with the row content. */
.limux-recent-delimiter {
    color: alpha(@window_fg_color, 0.45);
    font-size: 10px;
    font-weight: 600;
    letter-spacing: 1px;
    margin: 6px 12px 2px 12px;
}
/* Owning-workspace tag pinned to the right of each Recent Sessions row, with
 * a relative "X ago" sublabel underneath. Dim by default so it doesn't
 * compete with the tab title, brightens a touch on hover like the description
 * does. The age sublabel is one notch dimmer and a hair smaller. */
.limux-recent-row-ws {
    color: alpha(@window_fg_color, 0.4);
    font-size: 11px;
    margin-left: 6px;
}
.limux-recent-row-age {
    color: alpha(@window_fg_color, 0.3);
    font-size: 10px;
    margin-left: 6px;
}
/* Per-workspace expander rows have no ws tag on the right, so the age label
 * is the rightmost element. A small padding-right pulls it back a couple of
 * pixels from the section's hard edge — easier on the eye than letting it
 * butt against the workspace row's right boundary. */
.limux-recent-row.limux-recent-row-in-expander {
    padding-right: 3px;
}
.limux-recent-row:hover .limux-recent-row-ws {
    color: alpha(@window_fg_color, 0.7);
}
.limux-recent-row:hover .limux-recent-row-age {
    color: alpha(@window_fg_color, 0.5);
}
.limux-recent-row-title {
    color: alpha(@window_fg_color, 0.85);
    font-size: 12px;
    font-weight: 600;
}
.limux-recent-row-desc {
    color: alpha(@window_fg_color, 0.5);
    font-size: 11px;
}
/* Recent-row tool icon: dim by default. Brightens to full color when the
 * containing row has attention or working state — see the descendant
 * brightness rules below. */
.limux-recent-row-icon {
    color: alpha(@window_fg_color, 0.6);
}
/* Sidebar workspace top-row strip + Recent Sessions row: soft background
 * tint when any tab in this workspace / this session has unread
 * turn-complete (blue) or an in-flight prompt (orange). Working wins
 * via source order when both apply — "active right now" beats "missed
 * earlier". A class on `color:` doesn't recolor the brand icons
 * (they're PNG-style SVGs with hardcoded fills), so we paint a
 * background tint instead and boost icon brightness as a secondary
 * signal.
 *
 * Sidebar: the class lives on the `ListBoxRow`, but we tint only the
 * top horizontal strip (name + icons) — not the whole row, which would
 * also paint behind the path label, notify label, and expanded
 * per-workspace session list. Recent Sessions rows are single-line
 * buttons so the class tints them directly. */
row.limux-ws-attention .limux-ws-top-row,
.limux-recent-row.limux-ws-attention {
    background-color: rgba(53, 132, 228, 0.16);
    border-radius: 6px;
}
row.limux-ws-working .limux-ws-top-row,
.limux-recent-row.limux-ws-working {
    background-color: rgba(229, 165, 10, 0.18);
    border-radius: 6px;
}
/* When a workspace / recent row is in either state, undim its agent
 * icons (the default `saturate(0.55) opacity 0.8` style would otherwise
 * make the brand color look muddy against a tinted background). */
row.limux-ws-attention .limux-ws-claude-btn image,
row.limux-ws-attention .limux-ws-codex-btn image,
row.limux-ws-working .limux-ws-claude-btn image,
row.limux-ws-working .limux-ws-codex-btn image,
.limux-recent-row.limux-ws-attention .limux-recent-row-icon,
.limux-recent-row.limux-ws-working .limux-recent-row-icon {
    filter: none;
    opacity: 1;
}
/* Tone down the colored brand icons on the workspace rows so they don't
 * out-shout the workspace name. Full color returns on hover, when the row
 * is selected, or when the attention class is set. The recent-sessions
 * rows keep the icons at full color/opacity — they read as tool-tags next
 * to the title rather than as actionable buttons. */
.limux-ws-claude-btn,
.limux-ws-codex-btn,
.limux-ws-idea-btn {
    min-width: 0;
    min-height: 0;
    padding: 0 4px;
}
.limux-ws-idea-btn {
    margin-left: 6px;
}
.limux-ws-claude-btn image,
.limux-ws-codex-btn image,
.limux-ws-idea-btn image {
    filter: saturate(0.55);
    opacity: 0.8;
}
.limux-ws-claude-btn:hover image,
.limux-ws-codex-btn:hover image,
.limux-ws-idea-btn:hover image,
row:selected .limux-ws-claude-btn image,
row:selected .limux-ws-codex-btn image,
row:selected .limux-ws-idea-btn image,
.limux-ws-claude-btn.limux-ws-attention image,
.limux-ws-codex-btn.limux-ws-attention image {
    filter: none;
    opacity: 1;
}
/* Per-workspace expander chevron + nested session list */
.limux-ws-expander {
    min-width: 16px;
    min-height: 16px;
    padding: 0 2px;
    margin-right: 2px;
    color: alpha(@window_fg_color, 0.5);
}
.limux-ws-expander:hover {
    color: @window_fg_color;
}
.limux-ws-sessions {
    margin-left: 2px;
    margin-top: 2px;
}
"#;

const CONTENT_BACKGROUND_RGB: (u8, u8, u8) = (23, 23, 23);

// ---------------------------------------------------------------------------
// Window construction
// ---------------------------------------------------------------------------

pub fn build_window(app: &adw::Application) {
    let display = gtk::gdk::Display::default().expect("display");
    let gnome_interface_settings = gnome_interface_settings();
    let portal_color_scheme_preference = Rc::new(Cell::new(PortalColorSchemePreference::Unknown));
    let system_prefers_dark = Rc::new(Cell::new(resolve_system_prefers_dark(
        portal_color_scheme_preference.get(),
        gnome_interface_settings.as_ref(),
    )));
    let loaded_config = app_config::load();
    for warning in &loaded_config.warnings {
        eprintln!("limux: {warning}");
    }
    let config = Rc::new(RefCell::new(loaded_config.config));
    let background_opacity =
        sanitize_background_opacity(crate::terminal::ghostty_background_opacity());

    let shortcuts = Rc::new(shortcut_config::load_shortcuts_for_display(&display));
    for warning in &shortcuts.warnings {
        eprintln!("limux: {warning}");
    }

    // Load CSS
    let provider = gtk::CssProvider::new();
    let all_css = format!(
        "{}\n{}\n{}\n{}",
        build_window_css(background_opacity),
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

    // Register custom icons — look for icons dir relative to the executable
    let icon_theme = gtk::IconTheme::for_display(&display);
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    // Try several possible icon locations
    for path in [
        exe_dir
            .as_ref()
            .map(|d| d.join("../../rust/limux-host-linux/icons")),
        exe_dir.as_ref().map(|d| d.join("../icons")),
        Some(std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/icons"
        ))),
    ]
    .iter()
    .flatten()
    {
        if path.exists() {
            icon_theme.add_search_path(path);
        }
    }

    let title = format!("Limux v{}", crate::VERSION);
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(&title)
        .default_width(1400)
        .default_height(900)
        .build();
    apply_window_background_class(&window, background_opacity);

    // On Wayland compositors with xdg-decoration support, the compositor
    // already provides the window chrome, so keep Limux from rendering a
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
        bar.set_title_widget(Some(&gtk::Label::builder().label(&title).build()));
        Some(bar)
    };

    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::None);
    stack.set_hexpand(true);
    stack.set_vexpand(true);
    stack.add_css_class("limux-content");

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
    sidebar_title_label.add_css_class("limux-sidebar-title");

    let sidebar_title = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .margin_top(8)
        .margin_bottom(4)
        .margin_end(6)
        .build();
    sidebar_title.append(&sidebar_title_label);

    {
        let window = window.clone();
        let drag_title = sidebar_title.clone();
        let drag = gtk::GestureClick::new();
        drag.set_button(1);
        // Detect double-click manually using event timestamps. We can't rely
        // on GestureClick's `n_press` because the first press immediately
        // calls `toplevel.begin_move`, which grabs the pointer; that
        // interrupts the gesture sequence, so the second press arrives as a
        // fresh n_press=1. Tracking the previous press timestamp ourselves
        // works even across that interruption.
        let last_press_ms: Rc<Cell<Option<u32>>> = Rc::new(Cell::new(None));
        drag.connect_pressed(move |gesture, _n_press, x, y| {
            let now = gesture.current_event_time();
            let prev = last_press_ms.replace(Some(now));
            let is_double_click = prev
                .map(|t| now.wrapping_sub(t) < 400)
                .unwrap_or(false);
            if is_double_click {
                if window.is_maximized() {
                    window.unmaximize();
                } else {
                    window.maximize();
                }
                // Reset so a third click within the threshold doesn't pair
                // with this one as another "double-click".
                last_press_ms.set(None);
                gesture.set_state(gtk::EventSequenceState::Claimed);
                return;
            }
            let Some(device) = gesture.current_event_device() else {
                return;
            };
            let button = gesture.current_button() as i32;
            begin_window_move_from_widget(&drag_title, &window, &device, button, x, y, now);
            gesture.set_state(gtk::EventSequenceState::Claimed);
        });
        sidebar_title.add_controller(drag);
    }

    // Middle "COMMANDS" section. Mirrors the recent_sessions_section layout:
    // sticky title + scrollable ListBox holding the command workspaces.
    let commands_list = gtk::ListBox::new();
    commands_list.set_selection_mode(gtk::SelectionMode::Single);
    commands_list.add_css_class("navigation-sidebar");

    let commands_section = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .margin_top(4)
        .margin_bottom(2)
        .build();
    commands_section.add_css_class("limux-recent-section");
    commands_section.set_visible(false);

    let commands_title = gtk::Label::builder()
        .label("COMMANDS")
        .xalign(0.0)
        .build();
    commands_title.add_css_class("limux-recent-title");
    commands_section.append(&commands_title);

    let commands_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&commands_list)
        .build();
    commands_section.append(&commands_scroll);

    // Sticky-bottom "RECENT SESSIONS" section. Holds a fixed title at the top
    // and a ScrolledWindow below containing the row buttons. Populated by
    // refresh_recent_sessions_section() from the sidecar dir watcher.
    let recent_sessions_section = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .margin_top(4)
        .margin_bottom(6)
        .build();
    recent_sessions_section.add_css_class("limux-recent-section");
    recent_sessions_section.set_visible(false);

    let recent_sessions_title = gtk::Label::builder()
        .label("RECENT SESSIONS")
        .xalign(0.0)
        .build();
    recent_sessions_title.add_css_class("limux-recent-title");
    recent_sessions_section.append(&recent_sessions_title);

    let recent_sessions_rows = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .build();
    recent_sessions_rows.add_css_class("limux-recent-rows");

    let recent_sessions_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&recent_sessions_rows)
        .build();
    recent_sessions_section.append(&recent_sessions_scroll);

    // Middle paned: COMMANDS (start) vs RECENT SESSIONS (end). Held inside
    // the outer sidebar_paned's end child so the user can drag the divider
    // between the two bottom sections.
    let middle_paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Vertical)
        // `resize_end_child(false)` pins RECENT at its stored height when the
        // outer divider is dragged or the middle paned otherwise reallocates
        // — COMMANDS absorbs the difference instead. This is what the user
        // wants when widening the workspaces area: only COMMANDS shrinks,
        // RECENT stays put.
        .resize_start_child(true)
        .resize_end_child(false)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .vexpand(true)
        .start_child(&commands_section)
        .end_child(&recent_sessions_section)
        .build();
    // middle_paned stays mapped at all times — its two children manage their
    // own visibility, and a GtkPaned with hidden children collapses to 0px
    // gracefully (no phantom handle). This avoids a race where
    // recent_sessions_section becomes visible while middle_paned is still
    // hidden, which would effectively hide RECENT inside an invisible paned.

    // Outer paned: workspaces (start) vs the COMMANDS+RECENT stack (end).
    // When both bottom sections are hidden, the workspaces list gets the
    // full sidebar height. `resize_end_child(false)` pins the bottom stack
    // at its stored height when the window resizes — workspaces absorbs.
    let sidebar_paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Vertical)
        .resize_start_child(true)
        .resize_end_child(false)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .vexpand(true)
        .start_child(&sidebar_scroll)
        .end_child(&middle_paned)
        .build();

    let sidebar = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .width_request(220)
        .build();
    sidebar.add_css_class("limux-sidebar");
    sidebar.append(&sidebar_title);
    sidebar.append(&sidebar_paned);

    let main_paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .position(220)
        .resize_start_child(false)
        .resize_end_child(true)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .start_child(&sidebar)
        .end_child(&stack)
        .build();

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    if let Some(ref header) = header {
        vbox.append(header);
    }
    vbox.append(&main_paned);
    window.set_content(Some(&vbox));

    let state: State = Rc::new(RefCell::new(AppState {
        app: app.clone(),
        window: window.clone(),
        top_bar: header.clone(),
        top_bar_visible: true,
        config,
        system_prefers_dark: system_prefers_dark.clone(),
        workspaces: Vec::new(),
        active_idx: 0,
        shortcuts,
        stack: stack.clone(),
        sidebar_list: sidebar_list.clone(),
        commands_list: commands_list.clone(),
        commands_section: commands_section.clone(),
        middle_paned: middle_paned.clone(),
        paned: main_paned.clone(),
        recent_sessions_height: Rc::new(Cell::new(0)),
        recent_sessions_apply_done: Rc::new(Cell::new(false)),
        bottom_stack_height: Rc::new(Cell::new(0)),
        bottom_stack_apply_done: Rc::new(Cell::new(false)),
        sidebar_animation: None,
        sidebar_animation_epoch: 0,
        sidebar_expanded_width: SIDEBAR_WIDTH,
        persistence_suspended: false,
        save_queued: false,
        workspace_dragging: None,
        recent_sessions_section: recent_sessions_section.clone(),
        recent_sessions_rows: recent_sessions_rows.clone(),
        recent_sessions_snapshot: Vec::new(),
        recent_sessions_pool: Vec::new(),
        _sidecar_monitor: None,
        _theme_portal_signal: None,
        _theme_gnome_settings: None,
        _theme_gnome_signal: None,
    }));
    CONTROL_STATE.with(|slot| {
        *slot.borrow_mut() = Some(state.clone());
    });

    {
        let state_for_menu = state.clone();
        let title_anchor = sidebar_title.clone();
        let right_click = gtk::GestureClick::new();
        right_click.set_button(3);
        right_click.connect_pressed(move |gesture, _n_press, x, y| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            show_sidebar_title_context_menu(&state_for_menu, &title_anchor, x, y);
        });
        sidebar_title.add_controller(right_click);
    }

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

    apply_shortcuts_to_application(app, &state.borrow().shortcuts);

    {
        let state = state.clone();
        window.connect_fullscreened_notify(move |_| {
            sync_top_bar_visibility(&state);
        });
    }

    {
        let state = state.clone();
        main_paned.connect_position_notify(move |paned| {
            let position = paned.position();
            let should_save = if position > 10 {
                let mut s = state.borrow_mut();
                let changed = s.sidebar_expanded_width != position;
                s.sidebar_expanded_width = position;
                changed
            } else {
                false
            };
            if should_save {
                request_session_save(&state);
            }
        });
    }

    // Persist the inner sidebar paned divider (workspaces / recent-sessions).
    // Middle paned divider (between COMMANDS and RECENT SESSIONS). Stores the
    // height of the recent section so it survives sidebar-width changes.
    {
        let state_for_notify = state.clone();
        middle_paned.connect_position_notify(move |paned| {
            let alloc = paned.allocation();
            if alloc.height() <= 0 {
                return;
            }
            let height = (alloc.height() - paned.position()).max(0);
            let should_save = {
                let s = state_for_notify.borrow();
                if !s.recent_sessions_section.is_visible() {
                    return;
                }
                if !s.recent_sessions_apply_done.get() {
                    return;
                }
                let changed = s.recent_sessions_height.get() != height;
                if changed {
                    s.recent_sessions_height.set(height);
                }
                changed
            };
            if should_save {
                request_session_save(&state_for_notify);
            }
        });
    }

    // Outer paned divider (between workspaces and the COMMANDS+RECENT stack).
    // Stores the bottom-stack total height — stable across window resize
    // because the outer paned has resize_end_child(false), so this value only
    // changes when the user actually drags the outer divider.
    {
        let state_for_notify = state.clone();
        sidebar_paned.connect_position_notify(move |paned| {
            let alloc = paned.allocation();
            if alloc.height() <= 0 {
                return;
            }
            let bottom = (alloc.height() - paned.position()).max(0);
            let should_save = {
                let s = state_for_notify.borrow();
                if !s.commands_section.is_visible()
                    && !s.recent_sessions_section.is_visible()
                {
                    return;
                }
                if !s.bottom_stack_apply_done.get() {
                    return;
                }
                let changed = s.bottom_stack_height.get() != bottom;
                if changed {
                    s.bottom_stack_height.set(bottom);
                }
                changed
            };
            if should_save {
                request_session_save(&state_for_notify);
            }
        });
    }

    // Re-apply the persisted divider positions whenever either section becomes
    // mapped. Both map handlers funnel into the same function so they can't
    // race over middle_paned's position.
    {
        let outer = sidebar_paned.clone();
        let middle = middle_paned.clone();
        let state_for_map = state.clone();
        recent_sessions_section.connect_map(move |_| {
            apply_sidebar_paned_layout(&outer, &middle, &state_for_map, 0);
        });
    }
    {
        let outer = sidebar_paned.clone();
        let middle = middle_paned.clone();
        let state_for_map = state.clone();
        commands_section.connect_map(move |_| {
            apply_sidebar_paned_layout(&outer, &middle, &state_for_map, 0);
        });
    }

    register_app_actions(app, &state);
    register_window_actions(&window, &state);
    install_key_capture(&window, &state);

    // Any click anywhere in the window commits an active sidebar rename,
    // UNLESS the click is inside the rename Entry itself.
    {
        let sl = sidebar_list.clone();
        let cl = commands_list.clone();
        let win = window.clone();
        let click_anywhere = gtk::GestureClick::new();
        click_anywhere.set_propagation_phase(gtk::PropagationPhase::Capture);
        click_anywhere.connect_pressed(move |_, _, x, y| {
            let lists: &[&gtk::ListBox] = &[&sl, &cl];
            if let Some(entry) = find_active_rename_entry(lists) {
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
                commit_any_active_rename(lists);
            }
        });
        window.add_controller(click_anywhere);
    }

    {
        let state = state.clone();
        sidebar_list.connect_row_selected(move |_, row| {
            let Some(row) = row else {
                return;
            };
            let (idx, commands_list) = {
                let s = state.borrow();
                let Some(idx) = workspace_idx_for_row(&s, row) else {
                    return;
                };
                (idx, s.commands_list.clone())
            };
            commands_list.unselect_all();
            switch_workspace(&state, idx);
        });
    }
    {
        let state = state.clone();
        commands_list.connect_row_selected(move |_, row| {
            let Some(row) = row else {
                return;
            };
            let (idx, sidebar_list) = {
                let s = state.borrow();
                let Some(idx) = workspace_idx_for_row(&s, row) else {
                    return;
                };
                (idx, s.sidebar_list.clone())
            };
            sidebar_list.unselect_all();
            switch_workspace(&state, idx);
        });
    }

    // Save the full session on window close.
    {
        let state = state.clone();
        window.connect_close_request(move |_| {
            save_session_now(&state);
            CONTROL_STATE.with(|slot| {
                slot.borrow_mut().take();
            });
            glib::Propagation::Proceed
        });
    }

    crate::limux_tab_sidecar::gc_stale_sidecars();
    apply_loaded_session(&state, layout_state::load_session());

    crate::control_bridge::start(dispatch_control_command);

    start_attention_watcher(&state, &window);

    window.maximize();
    window.present();
}

/// Class added to a workspace's claude/codex sidebar button when its tab has a
/// pending agent turn-complete event. Cleared when the user switches to that
/// workspace.
const ATTENTION_CSS_CLASS: &str = "limux-ws-attention";
const WORKING_CSS_CLASS: &str = "limux-ws-working";

/// Wire the sidebar attention highlight + recent sessions list to native
/// event sources:
///   - `gio::FileMonitor` on `~/.config/limux-tabs/` → fires on every sidecar
///     write (Stop hook, SessionStart, attention clear). Inotify-backed on
///     Linux, so zero work when nothing changes.
///   - Window `is-active` notifies → re-reconcile when limux gains/loses
///     focus, since "active+focused workspace" silently clears attention.
///   - Workspace switches (`switch_workspace`) → re-reconcile, so jumping to
///     a highlighted workspace clears it instantly instead of waiting for a
///     filesystem event.
fn start_attention_watcher(state: &State, window: &adw::ApplicationWindow) {
    // Initial render so the recent-sessions section and highlights show on
    // startup without waiting for the first event. Populate the pool cache
    // up front so both refresh functions read it instead of each calling
    // recent_sessions() on their own.
    refresh_recent_sessions_pool(state);
    refresh_recent_sessions_section(state);
    refresh_workspace_sessions(state);
    {
        let attention = crate::limux_tab_sidecar::read_attention_entries();
        reconcile_attention_highlight(state, window, attention);
        let snapshot = crate::limux_tab_sidecar::sidecar_snapshot();
        state.borrow_mut().recent_sessions_snapshot = snapshot;
    }

    // Window focus changes → reconcile. (Active workspace highlights clear
    // the moment limux gains focus.)
    {
        let state_weak = Rc::downgrade(state);
        window.connect_is_active_notify(move |w| {
            let Some(state) = state_weak.upgrade() else {
                return;
            };
            let attention = crate::limux_tab_sidecar::read_attention_entries();
            reconcile_attention_highlight(&state, w, attention);
        });
    }

    // Sidecar dir watcher. The hook scripts mkdir on first write but limux
    // can start before any session ever exists, so make sure the dir is there
    // before installing the monitor.
    let Some(dir) = crate::limux_tab_sidecar::sidecar_dir_path() else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);

    let file = gio::File::for_path(&dir);
    let monitor = match file.monitor_directory(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
    {
        Ok(m) => m,
        Err(err) => {
            eprintln!("limux: sidecar watcher failed to install ({err}); recent sessions and attention badges will not update live");
            return;
        }
    };

    {
        let state_weak = Rc::downgrade(state);
        let window_weak = window.downgrade();
        monitor.connect_changed(move |_monitor, _file, _other, _event| {
            let Some(state) = state_weak.upgrade() else {
                return;
            };
            let Some(window) = window_weak.upgrade() else {
                return;
            };
            on_sidecar_dir_changed(&state, &window);
        });
    }

    state.borrow_mut()._sidecar_monitor = Some(monitor);
}

/// Single entry point for "something on disk under `limux-tabs/` changed":
/// reconcile attention highlights and rebuild the recent-sessions section if
/// the sidecar set differs from the last snapshot.
fn on_sidecar_dir_changed(state: &State, window: &adw::ApplicationWindow) {
    let attention = crate::limux_tab_sidecar::read_attention_entries();
    reconcile_attention_highlight(state, window, attention);

    let snapshot = crate::limux_tab_sidecar::sidecar_snapshot();
    let changed = state.borrow().recent_sessions_snapshot != snapshot;
    if changed {
        state.borrow_mut().recent_sessions_snapshot = snapshot;
        // Refresh the cached pool once; both refresh functions read from
        // it. Without this, each would call recent_sessions() independently
        // — and that's the function that tail-reads every transcript on
        // disk to extract ai-title, so we'd pay that cost twice per event.
        refresh_recent_sessions_pool(state);
        refresh_recent_sessions_section(state);
        refresh_workspace_sessions(state);
    }
}

/// Recompute `state.recent_sessions_pool` from the on-disk sidecar set. Call
/// this only when `recent_sessions_snapshot` has actually changed — otherwise
/// you pay the transcript-tail-read cost for nothing.
fn refresh_recent_sessions_pool(state: &State) {
    let pool = crate::limux_tab_sidecar::recent_sessions(usize::MAX);
    state.borrow_mut().recent_sessions_pool = pool;
}

/// Re-run attention reconciliation against the current sidecar state. Called
/// from `switch_workspace` so jumping to a highlighted workspace clears the
/// blue immediately, instead of waiting for the next filesystem event.
fn reconcile_attention_now(state: &State) {
    let window = state.borrow().window.clone();
    let attention = crate::limux_tab_sidecar::read_attention_entries();
    reconcile_attention_highlight(state, &window, attention);
}

/// Rebuild the "Recent Sessions" sidebar section from the latest sidecar +
/// transcript data. Called at startup and whenever the sidecar dir changes.
fn refresh_recent_sessions_section(state: &State) {
    /// Show 10 most recent sessions; ScrolledWindow max-height caps the
    /// visible portion at ~5 rows, so the rest are reachable by scrolling.
    const MAX_ROWS: usize = 10;

    // Start from the cached pool (the full deduped, transcript-filtered set
    // from recent_sessions). Then augment with any live tabs whose session
    // isn't yet in the pool — these are fresh agent sessions whose JSONL
    // transcript hasn't been touched on disk yet, so recent_sessions
    // filtered them out. Without this, fresh sessions wouldn't show up in
    // the bottom panel until the first response, same bug the workspace
    // expansion had. After merging we re-sort by last_activity and take
    // the top MAX_ROWS.
    let mut sessions: Vec<crate::limux_tab_sidecar::RecentSession> = {
        let s = state.borrow();
        s.recent_sessions_pool.clone()
    };
    let mut seen_session_ids: std::collections::HashSet<String> = sessions
        .iter()
        .map(|s| s.session_id.clone())
        .collect();
    let live_extras: Vec<crate::limux_tab_sidecar::RecentSession> = {
        let s = state.borrow();
        s.workspaces
            .iter()
            .flat_map(|ws| pane::workspace_tab_ids(&ws.root))
            .filter_map(|tid| {
                let session_id = crate::limux_tab_sidecar::session_id_for_tab(&tid)?;
                if !seen_session_ids.insert(session_id) {
                    return None;
                }
                crate::limux_tab_sidecar::session_for_tab(&tid)
            })
            .collect()
    };
    sessions.extend(live_extras);
    sessions.sort_by(|a, b| b.last_activity.cmp(&a.last_activity));
    sessions.truncate(MAX_ROWS);

    // Swap pool entries' tab_ids to live tab_ids sharing the same session_id
    // when possible. See refresh_workspace_sessions for the rationale: a
    // stale sidecar with a fresher mtime can win the recent_sessions dedupe
    // and leave the pool entry pointing at a dead tab_id, which then breaks
    // pane::tab_title resolution and routes clicks at the wrong workspace.
    {
        let s = state.borrow();
        let live_pairs: Vec<(String, String)> = s
            .workspaces
            .iter()
            .flat_map(|ws| pane::workspace_tab_ids(&ws.root))
            .filter_map(|tid| {
                crate::limux_tab_sidecar::session_id_for_tab(&tid)
                    .map(|sid| (tid, sid))
            })
            .collect();
        drop(s);
        let live_tab_set: std::collections::HashSet<&str> =
            live_pairs.iter().map(|(t, _)| t.as_str()).collect();
        let mut session_to_live_tab: std::collections::HashMap<&str, &str> =
            std::collections::HashMap::new();
        for (tid, sid) in &live_pairs {
            session_to_live_tab
                .entry(sid.as_str())
                .or_insert(tid.as_str());
        }
        for session in &mut sessions {
            if !live_tab_set.contains(session.tab_id.as_str()) {
                if let Some(live_tid) = session_to_live_tab.get(session.session_id.as_str()) {
                    session.tab_id = (*live_tid).to_string();
                }
            }
        }
    }

    // Pull the current agent-state set so we can tint each row's icon. One
    // read; partition into "unread" (turn complete, blue pill) and "working"
    // (prompt in flight, orange pill). We read AFTER reconcile has run (see
    // on_sidecar_dir_changed), so the active+focused workspace's tabs have
    // already been silently cleared and won't show as unread.
    let (unread, working): (
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
    ) = {
        let mut unread = std::collections::HashSet::new();
        let mut working = std::collections::HashSet::new();
        for entry in crate::limux_tab_sidecar::read_attention_entries() {
            if entry.attention {
                unread.insert(entry.tab_id.clone());
            }
            if entry.state.as_deref() == Some("working") {
                working.insert(entry.tab_id);
            }
        }
        (unread, working)
    };

    // Snapshot per-workspace info needed below (live-tab lookup, folder-path
    // matching, accent color). We hold the borrow only long enough to clone
    // these — actual widget mutations happen after the borrow is dropped
    // (build_recent_session_row borrows state itself).
    struct WsInfo {
        name: String,
        root: gtk::Widget,
        folder_path: Option<String>,
        custom_color: Option<String>,
    }
    let (section, rows, workspaces): (gtk::Box, gtk::Box, Vec<WsInfo>) = {
        let s = state.borrow();
        let workspaces = s
            .workspaces
            .iter()
            .map(|ws| WsInfo {
                name: ws.name.clone(),
                root: ws.root.clone(),
                folder_path: ws.folder_path.clone(),
                custom_color: ws.custom_color.clone(),
            })
            .collect();
        (
            s.recent_sessions_section.clone(),
            s.recent_sessions_rows.clone(),
            workspaces,
        )
    };

    // Clear existing row buttons. Title and ScrolledWindow scaffolding stay.
    while let Some(child) = rows.first_child() {
        rows.remove(&child);
    }

    if sessions.is_empty() {
        section.set_visible(false);
        return;
    }

    // tab_id -> workspace index, for O(1) live-tab ownership lookups below.
    let mut tab_owner: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (i, ws) in workspaces.iter().enumerate() {
        for tid in pane::workspace_tab_ids(&ws.root) {
            tab_owner.insert(tid, i);
        }
    }

    // Rewrite each session's title to the live tab name and, in parallel,
    // collect the workspace + tab colors so the row can render them as left-
    // edge accent bars (no longer painted onto the title text — that stacked
    // visually with the row's attention/working background tint and produced
    // a "traffic-light" look). Workspace ownership still resolves the same
    // way (live tab membership → folder_path matching session.cwd) because
    // the outer accent stripe takes its color from the owning workspace; the
    // workspace name itself is no longer shown in the title — the outer
    // stripe color carries that signal. Tab name is the live ghostty tab
    // title when available, otherwise the existing session.title (cwd
    // basename or session_id[..8]).
    let mut row_meta: Vec<(Option<String>, Option<String>, Option<String>)> =
        Vec::with_capacity(sessions.len());
    for session in &mut sessions {
        let owner_idx = tab_owner.get(&session.tab_id).copied().or_else(|| {
            let session_cwd = canonicalize_or_self(&session.cwd);
            workspaces.iter().position(|w| {
                w.folder_path
                    .as_deref()
                    .map(|p| canonicalize_or_self(p) == session_cwd)
                    .unwrap_or(false)
            })
        });
        let live_tab_name = owner_idx
            .and_then(|i| pane::tab_title(&workspaces[i].root, &session.tab_id))
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let tab_name = live_tab_name.unwrap_or_else(|| session.title.clone());
        let tab_color = owner_idx
            .and_then(|i| pane::tab_color(&workspaces[i].root, &session.tab_id));
        let ws_color = owner_idx.and_then(|i| workspaces[i].custom_color.clone());
        let ws_name = owner_idx.map(|i| workspaces[i].name.clone());

        session.title = tab_name.clone();

        row_meta.push((ws_color, tab_color, ws_name));
    }

    // Time-bucket delimiters between rows. Sessions arrive sorted desc by
    // last_activity, so the buckets appear in fixed order: Today → This week
    // → Older. We compute the bucket per row off `now - last_activity` (so
    // edge cases right around midnight blend into the next bucket rather
    // than vanishing); a header is inserted the first time each bucket
    // appears in the list.
    let now = std::time::SystemTime::now();
    let mut current_bucket: Option<&'static str> = None;
    for (session, (ws_color, tab_color, ws_name)) in
        sessions.into_iter().zip(row_meta.into_iter())
    {
        let bucket = session_age_bucket(now, session.last_activity);
        if current_bucket != Some(bucket) {
            rows.append(&build_recent_delimiter(bucket));
            current_bucket = Some(bucket);
        }
        let age = format_session_age(now, session.last_activity);
        let is_unread = unread.contains(&session.tab_id);
        let is_working = working.contains(&session.tab_id);
        rows.append(&build_recent_session_row(
            state,
            &session,
            is_unread,
            is_working,
            ws_color.as_deref(),
            tab_color.as_deref(),
            true,
            ws_name.as_deref(),
            Some(&age),
        ));
    }
    section.set_visible(true);
}

/// Classify a session by how long ago it last had activity. Buckets are
/// elapsed-time based (not calendar-aware) for simplicity; the boundaries are
/// the natural reading of the labels users see.
fn session_age_bucket(
    now: std::time::SystemTime,
    last_activity: std::time::SystemTime,
) -> &'static str {
    let secs = now
        .duration_since(last_activity)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    const DAY: u64 = 24 * 60 * 60;
    if secs < DAY {
        "Today"
    } else if secs < 3 * DAY {
        "3 days"
    } else {
        "Older"
    }
}

/// Human-friendly "X ago" relative age for the Recent Sessions row's
/// right-edge meta column. Coarse-grained (single largest unit) so it stays
/// short enough not to crowd the workspace label sitting above it.
fn format_session_age(
    now: std::time::SystemTime,
    last_activity: std::time::SystemTime,
) -> String {
    let secs = now
        .duration_since(last_activity)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if secs < 60 {
        "just now".to_string()
    } else if secs < 60 * 60 {
        format!("{}m ago", secs / 60)
    } else if secs < 24 * 60 * 60 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / (24 * 60 * 60))
    }
}

fn build_recent_delimiter(label: &str) -> gtk::Label {
    let lbl = gtk::Label::builder()
        .label(label)
        .xalign(0.0)
        .build();
    lbl.add_css_class("limux-recent-delimiter");
    lbl
}

/// Populate each workspace's per-row session expansion with rows for every
/// live agent tab in that workspace. Uses the global `recent_sessions` list
/// as its source so ordering (max attention_at → min started_at → min
/// transcript mtime → sidecar mtime, deduped by session_id) matches the
/// bottom RECENT SESSIONS panel exactly. Then filtered to the workspace's
/// live tab_ids and rendered with the live tab title as the row's first
/// line.
///
/// Called from `on_sidecar_dir_changed` (sidecar created/modified) and from
/// the idle-batched `request_session_save` flush (catches tab open/close
/// since the FS watcher doesn't fire on tab close).
///
/// Also honors each Workspace's one-shot `restore_expanded` flag: when a
/// restored workspace had the expander open at save time, this re-opens it
/// once sessions have been populated (so we don't briefly flash an empty
/// drawer at startup).
/// Among the workspaces that already claim a tab_id (via `workspace_tab_ids`),
/// pick the one whose folder_path (or live cwd) best matches `session_cwd`.
/// Used to disambiguate stale layout state where the same tab_id ended up in
/// more than one workspace's pane tree — without this, the session row would
/// appear under every claimant and clicks would land on whichever workspace
/// happened to come first in the list.
///
/// `claimants` carries `(workspace_idx, folder_path_canonical, cwd_canonical)`
/// per claiming workspace. Empty → None. Single claimant → that one outright.
/// Multiple → deepest ancestor match wins; tiebreak is "first claimant in the
/// input order" so callers can pass workspaces in priority order.
fn pick_best_live_owner(
    claimants: &[(usize, Option<String>, Option<String>)],
    session_cwd: &str,
) -> Option<usize> {
    match claimants.len() {
        0 => None,
        1 => Some(claimants[0].0),
        _ => {
            let mut best: Option<(usize, usize)> = None;
            for (idx, folder, cwd) in claimants {
                for candidate in [folder, cwd] {
                    if let Some(c) = candidate.as_deref() {
                        if path_is_ancestor_or_equal(c, session_cwd) {
                            let len = c.len();
                            if best.map_or(true, |(_, blen)| len > blen) {
                                best = Some((*idx, len));
                            }
                        }
                    }
                }
            }
            Some(best.map(|(i, _)| i).unwrap_or(claimants[0].0))
        }
    }
}

fn refresh_workspace_sessions(state: &State) {
    // Mirror of the partition in refresh_recent_sessions_section: one read,
    // split into "unread" (turn complete) and "working" (prompt in flight)
    // so both panels show the same per-tab agent status.
    let (unread, working): (
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
    ) = {
        let mut unread = std::collections::HashSet::new();
        let mut working = std::collections::HashSet::new();
        for entry in crate::limux_tab_sidecar::read_attention_entries() {
            if entry.attention {
                unread.insert(entry.tab_id.clone());
            }
            if entry.state.as_deref() == Some("working") {
                working.insert(entry.tab_id);
            }
        }
        (unread, working)
    };

    // Read the cached pool. Provides session-level metadata (description =
    // ai-title / last-prompt, and last_activity computed with sibling
    // propagation by session_id) — indexed by session_id and looked up per
    // live tab below. Note: we deliberately *don't* render the pool directly
    // here. Iterating per-workspace live tabs instead means each row
    // corresponds to exactly one live tab in exactly one workspace, so
    // pane::tab_title always resolves against the right tab and there's no
    // chance of stale tab_ids leaking in via the dedupe.
    let pool_by_session_id: std::collections::HashMap<
        String,
        crate::limux_tab_sidecar::RecentSession,
    > = {
        let s = state.borrow();
        s.recent_sessions_pool
            .iter()
            .map(|s| (s.session_id.clone(), s.clone()))
            .collect()
    };

    struct WsSnapshot {
        root: gtk::Widget,
        expander: gtk::ToggleButton,
        revealer: gtk::Revealer,
        container: gtk::Box,
        live_tab_ids: Vec<String>,
        restore_expanded: bool,
        is_command: bool,
    }
    let snapshots: Vec<WsSnapshot> = {
        let s = state.borrow();
        s.workspaces
            .iter()
            .map(|ws| WsSnapshot {
                root: ws.root.clone(),
                expander: ws.expander_button.clone(),
                revealer: ws.sessions_revealer.clone(),
                container: ws.sessions_box.clone(),
                live_tab_ids: pane::workspace_tab_ids(&ws.root),
                restore_expanded: ws.restore_expanded.replace(false),
                is_command: is_command_workspace(ws),
            })
            .collect()
    };

    for snap in &snapshots {
        while let Some(child) = snap.container.first_child() {
            snap.container.remove(&child);
        }

        // Command workspaces don't show the agent-session expander — they're
        // for pinned-command tabs, not Claude/Codex sessions.
        if snap.is_command {
            snap.expander.set_visible(false);
            if snap.expander.is_active() {
                snap.expander.set_active(false);
            }
            snap.revealer.set_reveal_child(false);
            continue;
        }

        // Build per-workspace rows directly from live tab_ids. For each tab
        // that has a sidecar, materialize a RecentSession seeded with the
        // pool entry for that session_id (so last_activity and description
        // match the global panel's ordering / ai-title), then rewrite
        // tab_id + title to reflect *this* live tab.
        //
        // Fallback: when the pool doesn't have the session (e.g. a freshly
        // started agent whose transcript JSONL doesn't exist on disk yet —
        // recent_sessions filters those out), build the row straight from
        // the sidecar via `session_for_tab`. Without this fallback the row
        // wouldn't appear until the agent's first Stop hook fired AND the
        // transcript file existed.
        let mut rows: Vec<crate::limux_tab_sidecar::RecentSession> = snap
            .live_tab_ids
            .iter()
            .filter_map(|tid| {
                let session_id =
                    crate::limux_tab_sidecar::session_id_for_tab(tid)?;
                let mut row = match pool_by_session_id.get(&session_id) {
                    Some(base) => base.clone(),
                    None => crate::limux_tab_sidecar::session_for_tab(tid)?,
                };
                row.tab_id = tid.clone();
                Some(row)
            })
            .collect();
        rows.sort_by(|a, b| b.last_activity.cmp(&a.last_activity));

        // Title: whatever the live ghostty tab label says — that captures
        // both the user's manual renames (custom_name takes precedence on
        // the label widget) and the agent / terminal auto-set titles. The
        // ai-title / last-prompt stays on the description line below.
        for row in &mut rows {
            if let Some(label) = pane::tab_title(&snap.root, &row.tab_id) {
                let trimmed = label.trim();
                if !trimmed.is_empty() {
                    row.title = trimmed.to_string();
                }
            }
        }

        let has_sessions = !rows.is_empty();
        snap.expander.set_visible(has_sessions);
        if !has_sessions {
            if snap.expander.is_active() {
                snap.expander.set_active(false);
            }
            snap.revealer.set_reveal_child(false);
            continue;
        }
        let now = std::time::SystemTime::now();
        for row in rows {
            let is_unread = unread.contains(&row.tab_id);
            // ws_color is implicit (these rows live under the workspace's
            // expander); only the per-tab accent — when set — surfaces on the
            // row's single left-edge bar. The inner-stripe slot is not
            // reserved here, so all rows in this section share the narrower
            // gutter and align with each other. ws_name stays None for the
            // same reason — but we still surface the relative age on the
            // right so the user can scan recency without expanding more rows.
            let tab_color = pane::tab_color(&snap.root, &row.tab_id);
            let is_working = working.contains(&row.tab_id);
            let age = format_session_age(now, row.last_activity);
            let btn = build_recent_session_row(
                state,
                &row,
                is_unread,
                is_working,
                tab_color.as_deref(),
                None,
                false,
                None,
                Some(&age),
            );
            // Mark the workspace-expander rows so their right edge can be
            // styled separately — they have no workspace tag on the right,
            // so we can give the age label more room by trimming the row's
            // right padding to nudge it closer to the section's edge.
            btn.add_css_class("limux-recent-row-in-expander");
            snap.container.append(&btn);
        }
        if snap.restore_expanded && !snap.expander.is_active() {
            snap.expander.set_active(true);
        }
    }
}

fn build_recent_session_row(
    state: &State,
    session: &crate::limux_tab_sidecar::RecentSession,
    unread: bool,
    working: bool,
    outer_color: Option<&str>,
    inner_color: Option<&str>,
    reserve_inner_slot: bool,
    workspace_name: Option<&str>,
    age_text: Option<&str>,
) -> gtk::Button {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();

    // Stripes always render so every row in a section gets the same left
    // gutter — icons and titles line up vertically whether or not the row
    // carries an accent. `None` color → no inline CSS, transparent fill;
    // visible only as reserved width. Recent Sessions reserves both slots
    // (ws outer + tab inner); the per-workspace expander reserves only the
    // outer slot (ws is implicit by nesting, so tab goes there).
    let stripes = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(5)
        .build();
    stripes.append(&build_recent_row_stripe(outer_color));
    if reserve_inner_slot {
        stripes.append(&build_recent_row_stripe(inner_color));
    }
    row.append(&stripes);

    let icon_name = match session.tool.as_str() {
        "codex" => "limux-codex-color",
        _ => "limux-claude-color",
    };
    let icon = gtk::Image::from_icon_name(icon_name);
    icon.set_pixel_size(16);
    icon.add_css_class("limux-recent-row-icon");
    row.append(&icon);

    let labels = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .hexpand(true)
        .build();

    let title_label = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .build();
    title_label.set_text(&session.title);
    title_label.add_css_class("limux-recent-row-title");
    labels.append(&title_label);

    let desc = if session.description.is_empty() {
        "(no prompts yet)".to_string()
    } else {
        session.description.clone()
    };
    let desc_label = gtk::Label::builder()
        .label(&desc)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .single_line_mode(true)
        .build();
    desc_label.add_css_class("limux-recent-row-desc");
    labels.append(&desc_label);

    row.append(&labels);

    // Right-edge meta column: owning workspace on top, "X ago" relative age
    // below (Recent Sessions panel only — per-workspace expander passes
    // None for both since the context is implicit). Small + dim so it
    // reads as a secondary signal next to the prominent tab title.
    if workspace_name.is_some() || age_text.is_some() {
        let meta = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(0)
            .build();
        meta.set_valign(gtk::Align::Center);
        if let Some(ws) = workspace_name {
            let ws_label = gtk::Label::builder()
                .label(ws)
                .xalign(1.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .single_line_mode(true)
                .build();
            ws_label.add_css_class("limux-recent-row-ws");
            meta.append(&ws_label);
        }
        if let Some(age) = age_text {
            let age_label = gtk::Label::builder()
                .label(age)
                .xalign(1.0)
                .single_line_mode(true)
                .build();
            age_label.add_css_class("limux-recent-row-age");
            meta.append(&age_label);
        }
        row.append(&meta);
    }

    let button = gtk::Button::builder()
        .child(&row)
        .has_frame(false)
        .hexpand(true)
        .build();
    button.add_css_class("limux-recent-row");
    if unread {
        button.add_css_class(ATTENTION_CSS_CLASS);
    }
    if working {
        button.add_css_class(WORKING_CSS_CLASS);
    }

    let state_weak = Rc::downgrade(state);
    let tab_id = session.tab_id.clone();
    button.connect_clicked(move |_| {
        let Some(state) = state_weak.upgrade() else {
            return;
        };
        navigate_to_tab(&state, &tab_id);
    });

    button
}

/// Open or focus the recent-sessions row for `tab_id`.
///
/// Three branches:
///   1. Tab is still live in some workspace → switch to that workspace and
///      focus the tab.
///   2. Tab is gone, but a workspace exists whose `folder_path` (or current
///      cwd) matches the session's recorded cwd → switch to it and spawn a
///      new resume tab there.
///   3. Tab is gone and no matching workspace exists → create a new workspace
///      anchored at the session's cwd, then spawn the resume tab.
///
/// In branches 2 and 3 the resume command is `claude --resume <id>` or
/// `codex resume <id>`, depending on the sidecar's `tool` field.
fn navigate_to_tab(state: &State, tab_id: &str) {
    // Treat the click as the user acknowledging the unread/attention signal
    // for this specific tab — reconcile no longer auto-clears, so this is
    // what drops the blue tint from same-workspace turn-complete events.
    crate::limux_tab_sidecar::clear_attention(tab_id);

    // Branch 1: live tab. If more than one workspace's pane tree claims this
    // tab_id (stale layout state), pick the one whose folder_path / cwd best
    // matches the session's recorded cwd — same disambiguation
    // `refresh_workspace_sessions` uses, so the chevron drawer and the click
    // resolve consistently.
    let live_idx = {
        let s = state.borrow();
        let claimants: Vec<(usize, Option<String>, Option<String>)> = s
            .workspaces
            .iter()
            .enumerate()
            .filter(|(_, ws)| {
                pane::workspace_tab_ids(&ws.root)
                    .iter()
                    .any(|id| id == tab_id)
            })
            .map(|(i, ws)| {
                (
                    i,
                    ws.folder_path.as_deref().map(canonicalize_or_self),
                    ws.cwd.borrow().as_deref().map(canonicalize_or_self),
                )
            })
            .collect();
        if claimants.is_empty() {
            None
        } else {
            let session_cwd = crate::limux_tab_sidecar::resume_plan_for(tab_id)
                .map(|p| canonicalize_or_self(&p.cwd))
                .unwrap_or_default();
            pick_best_live_owner(&claimants, &session_cwd)
        }
    };
    if let Some(idx) = live_idx {
        activate_workspace_shortcut(state, idx);
        let root = {
            let s = state.borrow();
            s.workspaces.get(idx).map(|ws| ws.root.clone())
        };
        if let Some(root) = root {
            pane::focus_tab_in_workspace(&root, tab_id);
        }
        return;
    }

    // Tab is gone — try to resume the session in (a possibly new) workspace.
    let Some(plan) = crate::limux_tab_sidecar::resume_plan_for(tab_id) else {
        // Sidecar gone, transcript deleted, or unknown tool — nothing to do.
        return;
    };

    let normalized_session_cwd = canonicalize_or_self(&plan.cwd);
    let matched_idx = {
        // Pick the *deepest* workspace whose folder_path (or current cwd) is
        // an ancestor of — or equal to — the session's cwd. So if both
        // /project and /project/e2e are open as workspaces and the session
        // lives at /project/e2e/foo, the e2e workspace wins.
        let s = state.borrow();
        let mut best: Option<(usize, usize)> = None;
        for (idx, ws) in s.workspaces.iter().enumerate() {
            let folder = ws.folder_path.as_deref().map(canonicalize_or_self);
            let cwd_ref = ws.cwd.borrow();
            let cwd = cwd_ref.as_deref().map(canonicalize_or_self);
            for candidate in [folder, cwd].into_iter().flatten() {
                if path_is_ancestor_or_equal(&candidate, &normalized_session_cwd) {
                    let len = candidate.len();
                    if best.map_or(true, |(_, blen)| len > blen) {
                        best = Some((idx, len));
                    }
                }
            }
        }
        best.map(|(i, _)| i)
    };

    let workspace_id = if let Some(idx) = matched_idx {
        // Branch 2: matching workspace exists.
        activate_workspace_shortcut(state, idx);
        state
            .borrow()
            .workspaces
            .get(idx)
            .map(|ws| ws.id.clone())
    } else {
        // Branch 3: create a new workspace at the session's cwd.
        let name = std::path::Path::new(&plan.cwd)
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "Workspace".to_string());
        create_workspace_with_folder(state, &name, &plan.cwd);
        state
            .borrow()
            .workspaces
            .last()
            .map(|ws| ws.id.clone())
    };

    if let Some(ws_id) = workspace_id {
        spawn_command_in_workspace(state, &ws_id, &plan.command);
    }
}

/// Best-effort canonicalization. Falls back to the input string if the path
/// can't be resolved (e.g. the directory was deleted) so we still get useful
/// equality with another non-canonical reference.
fn canonicalize_or_self(p: &str) -> String {
    std::fs::canonicalize(p)
        .ok()
        .and_then(|p| p.to_str().map(|s| s.to_string()))
        .unwrap_or_else(|| p.to_string())
}

/// True when `descendant` is `ancestor` itself or a path beneath it. Operates
/// on canonicalized strings — no trailing-slash normalization needed beyond
/// stripping a trailing `/` on the ancestor before comparison. Importantly,
/// "/project/e2e-other" does NOT match "/project/e2e" because the test inserts
/// a `/` between the two.
fn path_is_ancestor_or_equal(ancestor: &str, descendant: &str) -> bool {
    let a = ancestor.trim_end_matches('/');
    if a == descendant.trim_end_matches('/') {
        return true;
    }
    let prefix = format!("{a}/");
    descendant.starts_with(&prefix)
}

fn reconcile_attention_highlight(
    state: &State,
    window: &adw::ApplicationWindow,
    attention: Vec<crate::limux_tab_sidecar::AttentionEntry>,
) {
    use std::collections::HashMap;

    // tab_id -> (attention, working). One entry per sidecar that has either
    // attention=true or state=="working" — read_attention_entries already
    // filtered out idle sidecars. We no longer need the tool — the whole
    // workspace row gets the tint, agnostic of which agent flagged it.
    let mut by_tab: HashMap<String, (bool, bool)> = HashMap::with_capacity(attention.len());
    for entry in attention {
        let working = entry.state.as_deref() == Some("working");
        by_tab.insert(entry.tab_id, (entry.attention, working));
    }

    let window_focused = window.is_active();
    let s = state.borrow();
    let active_idx = s.active_idx;

    // Tabs the user is currently *looking at* — the active tab in each pane
    // of the currently-active workspace, when the window has focus. A Stop
    // event for one of these is auto-acknowledged: the user already saw the
    // output, no point showing an unread tint. Pending attention on tabs the
    // user isn't viewing (background tabs in the same workspace, other
    // workspaces, or any tab while the window is unfocused) survives until
    // explicit acknowledgement via `switch_workspace` or `navigate_to_tab`.
    let mut to_clear: Vec<String> = Vec::new();
    let viewed: std::collections::HashSet<String> = if window_focused
        && active_idx < s.workspaces.len()
    {
        pane::workspace_active_tab_ids(&s.workspaces[active_idx].root)
            .into_iter()
            .collect()
    } else {
        std::collections::HashSet::new()
    };

    for ws in s.workspaces.iter() {
        let tab_ids = pane::workspace_tab_ids(&ws.root);
        let mut row_attn = false;
        let mut row_working = false;
        for tab_id in &tab_ids {
            let Some((attention, working)) = by_tab.get(tab_id) else {
                continue;
            };
            if *attention && viewed.contains(tab_id) {
                // User is on this tab right now — drop the flag silently.
                to_clear.push(tab_id.clone());
                continue;
            }
            row_attn |= *attention;
            row_working |= *working;
        }
        apply_row_class(&ws.sidebar_row, ATTENTION_CSS_CLASS, row_attn);
        apply_row_class(&ws.sidebar_row, WORKING_CSS_CLASS, row_working);
    }
    drop(s);

    for tab_id in to_clear {
        crate::limux_tab_sidecar::clear_attention(&tab_id);
    }
}

fn apply_row_class<W: gtk::prelude::WidgetExt>(widget: &W, class: &str, on: bool) {
    let has = widget.has_css_class(class);
    if on && !has {
        widget.add_css_class(class);
    } else if !on && has {
        widget.remove_css_class(class);
    }
}

fn build_window_css(background_opacity: f64) -> String {
    let background_opacity = sanitize_background_opacity(background_opacity);
    let (r, g, b) = CONTENT_BACKGROUND_RGB;
    format!(
        "{BASE_CSS}\n.limux-content {{\n    background-color: rgba({r}, {g}, {b}, {background_opacity:.3});\n}}\n"
    )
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
                .map(|window| focused_editable_capture_context(&state, &window))
                .unwrap_or_default();
            !shortcut_blocked_by_editable(matched.command, matched.editable_capture_policy, context)
        })
        .map(|matched| dispatch_shortcut_command(&state, matched.command))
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

fn focused_editable_capture_context(state: &State, window: &gtk::Window) -> EditableCaptureContext {
    let gtk_editable = focused_widget_is_editable(window);
    match focused_shortcut_target(state) {
        pane::FocusedShortcutTarget::Browser(target) => EditableCaptureContext {
            gtk_editable,
            browser_dom_editable: target.is_page_editable(),
            browser_find_active: target.is_find_active(),
        },
        _ => EditableCaptureContext {
            gtk_editable,
            ..EditableCaptureContext::default()
        },
    }
}

fn shortcut_allowed_while_browser_find_active(command: ShortcutCommand) -> bool {
    matches!(
        command,
        ShortcutCommand::SurfaceFindNext
            | ShortcutCommand::SurfaceFindPrevious
            | ShortcutCommand::SurfaceFindHide
    )
}

fn shortcut_blocked_by_editable(
    command: ShortcutCommand,
    policy: EditableCapturePolicy,
    context: EditableCaptureContext,
) -> bool {
    if policy == EditableCapturePolicy::AlwaysCapture {
        return false;
    }

    if context.browser_find_active && shortcut_allowed_while_browser_find_active(command) {
        return false;
    }

    context.gtk_editable || context.browser_dom_editable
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
    browser_dom_editable: bool,
    browser_find_active: bool,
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
            quit_app(state);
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
        ShortcutCommand::SplitDown => {
            split_focused_pane(state, gtk::Orientation::Vertical);
            true
        }
        ShortcutCommand::NewTerminal => {
            add_tab_to_focused_pane(state, false);
            true
        }
        ShortcutCommand::SplitRight => {
            split_focused_pane(state, gtk::Orientation::Horizontal);
            true
        }
        ShortcutCommand::CloseFocusedPane => {
            close_focused_tab(state);
            true
        }
        ShortcutCommand::FocusLeft => {
            focus_pane_in_direction(state, Direction::Left);
            true
        }
        ShortcutCommand::FocusRight => {
            focus_pane_in_direction(state, Direction::Right);
            true
        }
        ShortcutCommand::FocusUp => {
            focus_pane_in_direction(state, Direction::Up);
            true
        }
        ShortcutCommand::FocusDown => {
            focus_pane_in_direction(state, Direction::Down);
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
        ShortcutCommand::OpenBrowserInSplit
        | ShortcutCommand::BrowserFocusLocation
        | ShortcutCommand::BrowserBack
        | ShortcutCommand::BrowserForward
        | ShortcutCommand::BrowserReload
        | ShortcutCommand::BrowserInspector
        | ShortcutCommand::BrowserConsole => dispatch_browser_command(state, command),
        ShortcutCommand::SurfaceFind
        | ShortcutCommand::SurfaceFindNext
        | ShortcutCommand::SurfaceFindPrevious
        | ShortcutCommand::SurfaceFindHide
        | ShortcutCommand::SurfaceUseSelectionForFind => {
            dispatch_terminal_command(state, command) || dispatch_browser_command(state, command)
        }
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

/// Build the `on_config_changed` closure used by the Settings dialog. Saves
/// the new config to disk and re-applies the appearance; rolls back to the
/// previous config and surfaces an error dialog on save failure. Mirrors the
/// inline closure that was previously wired through `PaneCallbacks`.
fn make_on_config_changed(
    state: &State,
) -> Rc<dyn Fn(&app_config::AppConfig, &app_config::AppConfig)> {
    let state = state.clone();
    Rc::new(
        move |previous: &app_config::AppConfig, updated: &app_config::AppConfig| {
            let style_manager = adw::StyleManager::default();
            let system_prefers_dark = state.borrow().system_prefers_dark.get();
            apply_appearance(&style_manager, system_prefers_dark, &updated.appearance);
            if let Err(err) = app_config::save(updated) {
                state.borrow().config.borrow_mut().clone_from(previous);
                apply_appearance(&style_manager, system_prefers_dark, &previous.appearance);

                let detail = format!("Failed to save Limux settings: {err}");
                eprintln!("limux: {detail}");
                show_runtime_error(&state, "Failed to save settings", &detail);
            }
        },
    )
}

fn show_sidebar_title_context_menu(state: &State, anchor: &gtk::Box, x: f64, y: f64) {
    let popover = gtk::Popover::new();
    popover.set_has_arrow(false);
    popover.set_position(gtk::PositionType::Bottom);
    popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
        x as i32, y as i32, 1, 1,
    )));

    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    menu_box.set_margin_top(4);
    menu_box.set_margin_bottom(4);
    menu_box.set_margin_start(4);
    menu_box.set_margin_end(4);

    let new_ws_btn = gtk::Button::with_label("New Workspace");
    new_ws_btn.add_css_class("flat");
    {
        let popover_ref = popover.clone();
        let state = state.clone();
        new_ws_btn.connect_clicked(move |_| {
            popover_ref.popdown();
            add_workspace(&state, None);
        });
    }
    menu_box.append(&new_ws_btn);

    let settings_btn = gtk::Button::with_label("Settings");
    settings_btn.add_css_class("flat");
    {
        let popover_ref = popover.clone();
        let state = state.clone();
        let anchor = anchor.clone();
        settings_btn.connect_clicked(move |_| {
            popover_ref.popdown();
            open_settings_dialog(&state, &anchor);
        });
    }
    menu_box.append(&settings_btn);

    popover.set_child(Some(&menu_box));
    popover.set_parent(anchor);
    popover.connect_closed(|p| p.unparent());
    popover.popup();
}

fn open_settings_dialog(state: &State, anchor: &impl IsA<gtk::Widget>) {
    let (config, shortcuts) = {
        let s = state.borrow();
        (s.config.clone(), s.shortcuts.clone())
    };
    let on_capture: Rc<
        dyn Fn(
            ShortcutId,
            Option<shortcut_config::NormalizedShortcut>,
        ) -> Result<ResolvedShortcutConfig, String>,
    > = {
        let state = state.clone();
        Rc::new(move |id, binding| persist_shortcut_binding(&state, id, binding))
    };
    crate::settings_editor::present_settings_dialog(
        anchor,
        crate::settings_editor::SettingsEditorInput {
            config,
            shortcuts,
            on_capture,
            on_config_changed: make_on_config_changed(state),
        },
    );
}

fn open_keybind_editor_tab(state: &State, pane_widget: &gtk::Widget) {
    let shortcuts = {
        let s = state.borrow();
        s.shortcuts.clone()
    };
    let on_capture: Rc<
        dyn Fn(
            ShortcutId,
            Option<shortcut_config::NormalizedShortcut>,
        ) -> Result<ResolvedShortcutConfig, String>,
    > = {
        let state = state.clone();
        Rc::new(move |id, binding| persist_shortcut_binding(&state, id, binding))
    };
    pane::add_keybind_editor_tab_to_pane(pane_widget, shortcuts, on_capture);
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

/// Widgets that the workspace row construction yields back to the caller.
/// Returned as a struct rather than a 12-tuple to keep call sites readable.
struct SidebarRowWidgets {
    row: gtk::ListBoxRow,
    name_label: gtk::Label,
    claude_button: gtk::Button,
    codex_button: gtk::Button,
    idea_button: gtk::Button,
    power_button: gtk::ToggleButton,
    notify_dot: gtk::Label,
    notify_label: gtk::Label,
    path_label: gtk::Label,
    /// Chevron toggle on the left of the row. Hidden by default; shown when
    /// `refresh_workspace_sessions` finds at least one live agent tab in this
    /// workspace.
    expander_button: gtk::ToggleButton,
    /// Animated collapse/expand container for the per-workspace session list.
    sessions_revealer: gtk::Revealer,
    /// Vertical box inside `sessions_revealer`. Cleared and repopulated by
    /// `refresh_workspace_sessions` with one row per live agent tab.
    sessions_box: gtk::Box,
}

fn build_sidebar_row(name: &str, folder_path: Option<&str>) -> SidebarRowWidgets {
    let expander_button = gtk::ToggleButton::builder()
        .icon_name("pan-end-symbolic")
        .has_frame(false)
        .build();
    expander_button.add_css_class("flat");
    expander_button.add_css_class("limux-ws-expander");
    expander_button.set_focus_on_click(false);
    expander_button.set_valign(gtk::Align::Center);
    expander_button.set_tooltip_text(Some("Show agent sessions in this workspace"));
    expander_button.set_visible(false);

    let notify_dot = gtk::Label::builder().label("\u{25CF}").build();
    notify_dot.add_css_class("limux-notify-dot-hidden");

    let name_label = gtk::Label::builder()
        .label(name)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    name_label.add_css_class("limux-ws-name");

    let claude_button = gtk::Button::builder()
        .icon_name("limux-claude-color")
        .has_frame(false)
        .build();
    claude_button.add_css_class("flat");
    claude_button.add_css_class("limux-ws-claude-btn");
    claude_button.set_focus_on_click(false);
    claude_button.set_valign(gtk::Align::Center);
    claude_button.set_halign(gtk::Align::End);
    claude_button.set_tooltip_text(Some("New Claude Code session in this workspace"));

    let codex_button = gtk::Button::builder()
        .icon_name("limux-codex-color")
        .has_frame(false)
        .build();
    codex_button.add_css_class("flat");
    codex_button.add_css_class("limux-ws-codex-btn");
    codex_button.set_focus_on_click(false);
    codex_button.set_valign(gtk::Align::Center);
    codex_button.set_halign(gtk::Align::End);
    codex_button.set_tooltip_text(Some("New Codex session in this workspace"));

    let idea_button = gtk::Button::builder()
        .icon_name("limux-idea-color")
        .has_frame(false)
        .build();
    idea_button.add_css_class("flat");
    idea_button.add_css_class("limux-ws-idea-btn");
    idea_button.set_focus_on_click(false);
    idea_button.set_valign(gtk::Align::Center);
    idea_button.set_halign(gtk::Align::End);
    idea_button.set_tooltip_text(Some("Open this workspace's folder in IntelliJ IDEA"));

    // Power toggle — swaps in for the Claude/Codex pair when any tab in this
    // workspace has a saved pin_command. Click ON ⇒ Run on every pinned-cmd
    // tab; click OFF ⇒ interrupt the foreground process in each one.
    let power_button = gtk::ToggleButton::builder().build();
    power_button.set_child(Some(&gtk::Label::new(Some("\u{23FB}")))); // ⏻ POWER
    power_button.add_css_class("flat");
    power_button.add_css_class("limux-ws-power-btn");
    power_button.set_focus_on_click(false);
    power_button.set_valign(gtk::Align::Center);
    power_button.set_halign(gtk::Align::End);
    power_button.set_tooltip_text(Some("Run / stop pinned commands in this workspace"));
    power_button.set_visible(false);

    let top_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    top_row.add_css_class("limux-ws-top-row");
    top_row.append(&expander_button);
    top_row.append(&notify_dot);
    top_row.append(&name_label);
    top_row.append(&claude_button);
    top_row.append(&codex_button);
    top_row.append(&idea_button);
    top_row.append(&power_button);

    let path_label = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .margin_start(8)
        .build();
    path_label.add_css_class("limux-ws-path");
    if let Some(p) = folder_path {
        path_label.set_label(&abbreviate_path(p));
        path_label.set_tooltip_text(Some(p));
        path_label.set_visible(true);
    } else {
        path_label.set_visible(false);
    }

    let notify_label = gtk::Label::builder()
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .visible(false)
        .margin_start(8)
        .build();
    notify_label.add_css_class("limux-notify-msg");

    let sessions_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(0)
        .build();
    sessions_box.add_css_class("limux-ws-sessions");

    let sessions_revealer = gtk::Revealer::builder()
        .transition_type(gtk::RevealerTransitionType::SlideDown)
        .reveal_child(false)
        .child(&sessions_box)
        .build();

    // Toggle the revealer + swap the chevron icon when the expander is clicked.
    {
        let revealer = sessions_revealer.clone();
        expander_button.connect_toggled(move |btn| {
            let open = btn.is_active();
            revealer.set_reveal_child(open);
            btn.set_icon_name(if open {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            });
        });
    }

    let vbox = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(2)
        .build();
    vbox.add_css_class("limux-sidebar-row-box");
    vbox.append(&top_row);
    vbox.append(&path_label);
    vbox.append(&notify_label);
    vbox.append(&sessions_revealer);

    let row = gtk::ListBoxRow::new();
    row.set_child(Some(&vbox));

    SidebarRowWidgets {
        row,
        name_label,
        claude_button,
        codex_button,
        idea_button,
        power_button,
        notify_dot,
        notify_label,
        path_label,
        expander_button,
        sessions_revealer,
        sessions_box,
    }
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

#[cfg(test)]
fn workspace_drop_layout_path(layout: &LayoutNodeState) -> Vec<bool> {
    match layout {
        LayoutNodeState::Pane(_) => Vec::new(),
        LayoutNodeState::Split(split) => {
            let mut path = vec![true];
            path.extend(workspace_drop_layout_path(&split.start));
            path
        }
    }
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

    let is_favorite = state
        .borrow()
        .workspaces
        .iter()
        .any(|w| w.id == workspace_id && w.favorite);
    let pin_btn = gtk::Button::with_label(if is_favorite { "Unpin" } else { "Pin to top" });
    pin_btn.add_css_class("flat");

    let color_btn = gtk::Button::with_label("Color…");
    color_btn.add_css_class("flat");

    let delete_btn = gtk::Button::with_label("Delete");
    delete_btn.add_css_class("flat");
    delete_btn.add_css_class("destructive-action");

    menu_box.append(&rename_btn);
    menu_box.append(&pin_btn);
    menu_box.append(&color_btn);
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
        pin_btn.connect_clicked(move |_| {
            pop.popdown();
            toggle_workspace_favorite(&state, &ws_id);
        });
    }
    {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.clone();
        let row_for_anchor = row.clone();
        color_btn.connect_clicked(move |_| {
            pop.popdown();
            show_workspace_color_picker(&state, &ws_id, &row_for_anchor);
        });
    }
    {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.clone();
        delete_btn.connect_clicked(move |_| {
            pop.popdown();
            close_workspace_by_id(&state, &ws_id);
            request_session_save(&state);
        });
    }
    {
        popover.connect_closed(move |p| {
            p.unparent();
        });
    }

    popover.popup();
}

fn show_workspace_color_picker(state: &State, workspace_id: &str, row: &gtk::ListBoxRow) {
    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    menu_box.set_margin_top(4);
    menu_box.set_margin_bottom(4);
    menu_box.set_margin_start(4);
    menu_box.set_margin_end(4);

    let popover = gtk::Popover::new();
    popover.set_child(Some(&menu_box));
    popover.set_parent(row);
    popover.set_position(gtk::PositionType::Right);

    // 16-color preset grid (4 wide × 4 tall) of small squares, each tinted with
    // its color. Hovering shows the color name as a tooltip.
    let grid = gtk::Grid::new();
    grid.set_row_spacing(4);
    grid.set_column_spacing(4);
    grid.set_margin_bottom(4);
    for (i, (name, hex)) in WORKSPACE_COLOR_PALETTE.iter().enumerate() {
        let swatch = gtk::Button::new();
        swatch.set_size_request(20, 20);
        swatch.set_tooltip_text(Some(name));
        swatch.add_css_class("limux-ws-color-swatch");
        let provider = gtk::CssProvider::new();
        provider.load_from_data(&format!("button {{ background-color: {hex}; }}"));
        #[allow(deprecated)]
        swatch
            .style_context()
            .add_provider(&provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        let row = i / 4;
        let col = i % 4;
        grid.attach(&swatch, col as i32, row as i32, 1, 1);

        let state_for_click = state.clone();
        let ws_id = workspace_id.to_string();
        let hex_for_click = hex.to_string();
        let pop_for_click = popover.clone();
        swatch.connect_clicked(move |_| {
            set_workspace_color(&state_for_click, &ws_id, Some(hex_for_click.clone()));
            pop_for_click.popdown();
        });
    }
    menu_box.append(&grid);

    let none_btn = gtk::Button::with_label("None");
    none_btn.add_css_class("flat");
    {
        let state = state.clone();
        let ws_id = workspace_id.to_string();
        let pop = popover.clone();
        none_btn.connect_clicked(move |_| {
            set_workspace_color(&state, &ws_id, None);
            pop.popdown();
        });
    }
    menu_box.append(&none_btn);

    popover.connect_closed(move |p| p.unparent());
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

fn is_command_workspace(workspace: &Workspace) -> bool {
    pane::workspace_has_pinned_command(&workspace.root)
}

/// Rebuild the two sidebar ListBoxes from `state.workspaces`. Regular
/// workspaces go into `sidebar_list`; command workspaces (any tab with a
/// `pin_command`) go into `commands_list`. The COMMANDS section is hidden
/// when no command workspaces exist; the middle paned hides when both
/// COMMANDS and RECENT SESSIONS are hidden.
fn sync_sidebar_row_order(state: &mut AppState) {
    let mut row = state.sidebar_list.first_child();
    while let Some(child) = row {
        let next = child.next_sibling();
        state.sidebar_list.remove(&child);
        row = next;
    }
    let mut row = state.commands_list.first_child();
    while let Some(child) = row {
        let next = child.next_sibling();
        state.commands_list.remove(&child);
        row = next;
    }
    let mut has_commands = false;
    for workspace in &state.workspaces {
        if is_command_workspace(workspace) {
            state.commands_list.append(&workspace.sidebar_row);
            has_commands = true;
        } else {
            state.sidebar_list.append(&workspace.sidebar_row);
        }
    }
    state.commands_section.set_visible(has_commands);
}

/// Find the workspace index whose sidebar_row matches the given row, across
/// both ListBoxes. Used by selection handlers since the per-list `row.index()`
/// no longer maps directly to `state.workspaces` after the split.
fn workspace_idx_for_row(state: &AppState, row: &gtk::ListBoxRow) -> Option<usize> {
    state
        .workspaces
        .iter()
        .position(|w| w.sidebar_row == *row)
}

/// Programmatic counterpart to user-driven selection. Selects the active
/// workspace's row on the right ListBox and clears any selection on the other
/// list, so there's never a stale highlight visible on both sides. Drops the
/// state borrow before calling `select_row` so the signal handler (which also
/// borrows state) can reenter safely.
fn select_active_workspace_row(state: &State) {
    let (target_list, other_list, row_to_select) = {
        let s = state.borrow();
        let Some(ws) = s.workspaces.get(s.active_idx) else {
            return;
        };
        let row = ws.sidebar_row.clone();
        if is_command_workspace(ws) {
            (s.commands_list.clone(), s.sidebar_list.clone(), row)
        } else {
            (s.sidebar_list.clone(), s.commands_list.clone(), row)
        }
    };
    other_list.unselect_all();
    target_list.select_row(Some(&row_to_select));
}

fn set_workspace_favorite_visual(workspace: &Workspace) {
    // The visible cue for favorited workspaces is now the row order (favorites
    // sort to the top via sync_sidebar_row_order). We also flip a CSS class on
    // the name label so the user can opt into a custom highlight via stylesheet
    // if they want — leaving it on by default is harmless.
    if workspace.favorite {
        workspace.name_label.add_css_class("limux-ws-name-favorite");
    } else {
        workspace
            .name_label
            .remove_css_class("limux-ws-name-favorite");
    }
}

/// 16-color preset palette mirroring cmux's workspace accent colors. Names
/// match the human-friendly labels shown in the right-click menu. Also reused
/// for tab accent colors (pane::show_tab_color_picker).
pub(crate) const WORKSPACE_COLOR_PALETTE: &[(&str, &str)] = &[
    ("Red", "#e01b24"),
    ("Crimson", "#dc143c"),
    ("Orange", "#ff7800"),
    ("Amber", "#ffbf00"),
    ("Yellow", "#f6d32d"),
    ("Lime", "#a3be8c"),
    ("Green", "#33d17a"),
    ("Teal", "#2aa198"),
    ("Cyan", "#00bcd4"),
    ("Sky", "#87ceeb"),
    ("Blue", "#3584e4"),
    ("Indigo", "#4b0082"),
    ("Purple", "#9141ac"),
    ("Violet", "#7c3aed"),
    ("Pink", "#e91e8c"),
    ("Rose", "#f43f5e"),
];

/// Apply (or clear) the workspace's custom-color CSS to its sidebar row.
/// A 4px solid left border is shown using the per-row inline `CssProvider`.
#[allow(deprecated)] // gtk::Widget::style_context is the only stable per-widget provider hook in GTK4
fn apply_workspace_color_visual(workspace: &Workspace) {
    apply_workspace_color_to_row(&workspace.sidebar_row, workspace.custom_color.as_deref());
}

/// Build a 2px-wide vertical stripe widget tinted to `color`, or an invisible
/// placeholder (same width, no fill) when `color` is `None`. Vexpand so it
/// fills the row's content height; the row's padding keeps it clear of the
/// button's rounded corners, so the stripe renders as a clean rectangle.
#[allow(deprecated)] // gtk::Widget::style_context is the only stable per-widget provider hook in GTK4
fn build_recent_row_stripe(color: Option<&str>) -> gtk::Box {
    let stripe = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .width_request(2)
        .vexpand(true)
        .build();
    stripe.add_css_class("limux-recent-row-stripe");
    if let Some(c) = color {
        let css = gtk::CssProvider::new();
        let safe = sanitize_css_color(c);
        css.load_from_data(&format!("box {{ background-color: {safe}; }}"));
        stripe
            .style_context()
            .add_provider(&css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
    stripe
}

#[allow(deprecated)] // gtk::Widget::style_context is the only stable per-widget provider hook in GTK4
fn apply_workspace_color_to_row(row: &gtk::ListBoxRow, color: Option<&str>) {
    if let Some(color) = color {
        row.add_css_class("limux-ws-row-colored");
        let css = gtk::CssProvider::new();
        let safe = sanitize_css_color(color);
        css.load_from_data(&format!("row {{ border-left-color: {safe}; }}"));
        row.style_context()
            .add_provider(&css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    } else {
        row.remove_css_class("limux-ws-row-colored");
    }
}

/// Allow only `#RRGGBB` / `#RGB` strings through to the CSS layer. Anything
/// else collapses to transparent — defensive in case a malformed value sneaks
/// in through session.json.
pub(crate) fn sanitize_css_color(raw: &str) -> String {
    let s = raw.trim();
    let ok = (s.len() == 4 || s.len() == 7)
        && s.starts_with('#')
        && s[1..].chars().all(|c| c.is_ascii_hexdigit());
    if ok { s.to_string() } else { "transparent".to_string() }
}

/// Set or clear the custom color for a workspace, refresh the visual, and
/// persist the change to session.json.
fn set_workspace_color(state: &State, workspace_id: &str, color: Option<String>) {
    let row_and_color = {
        let mut s = state.borrow_mut();
        let Some(workspace) = s.workspaces.iter_mut().find(|w| w.id == workspace_id) else {
            return;
        };
        workspace.custom_color = color.clone();
        Some((workspace.sidebar_row.clone(), color))
    };
    if let Some((row, color)) = row_and_color {
        apply_workspace_color_to_row(&row, color.as_deref());
    }
    request_session_save(state);
}

/// Find an active rename Entry in either sidebar list (if any).
fn find_active_rename_entry(lists: &[&gtk::ListBox]) -> Option<gtk::Entry> {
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
    for list in lists {
        let mut row = list.first_child();
        while let Some(r) = row {
            if let Some(entry) = find_entry(&r) {
                return Some(entry);
            }
            row = r.next_sibling();
        }
    }
    None
}

/// Find any active rename Entry in either sidebar list and trigger its activate signal to commit.
fn commit_any_active_rename(lists: &[&gtk::ListBox]) {
    if let Some(entry) = find_active_rename_entry(lists) {
        entry.emit_activate();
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

    label.set_visible(false);
    parent.insert_child_after(&entry, Some(&label));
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
                let mut s = state_for_commit.borrow_mut();
                if let Some(workspace) = s
                    .workspaces
                    .iter_mut()
                    .find(|workspace| workspace.id == workspace_id)
                {
                    workspace.name = next_name;
                }
                drop(s);
                request_session_save(&state_for_commit);
            }

            label_for_commit.set_visible(true);
            parent_for_commit.remove(entry);
        }
    };

    {
        let commit = commit.clone();
        entry.connect_activate(move |entry| {
            commit(entry);
        });
    }
    {
        let commit = commit.clone();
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
    {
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
    }
    select_active_workspace_row(state);
    request_session_save(state);

    true
}

fn toggle_workspace_favorite(state: &State, workspace_id: &str) {
    {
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
    }
    select_active_workspace_row(state);
    request_session_save(state);
}

/// Vertical drop zone within a workspace row. The middle 50% triggers a merge;
/// the top and bottom quarters reorder. We keep the reorder zones small so
/// the merge gesture is the easy one to hit — reordering is also reachable
/// via the row's right-click menu and drag-end position is forgiving.
#[derive(Debug, PartialEq, Eq)]
enum DropZone {
    Above,
    Merge,
    Below,
}

fn drop_zone_for_y(y: f64, h: f64) -> DropZone {
    if h <= 0.0 {
        return DropZone::Merge;
    }
    let frac = y / h;
    if frac < 0.25 {
        DropZone::Above
    } else if frac >= 0.75 {
        DropZone::Below
    } else {
        DropZone::Merge
    }
}

/// Move every tab from the source workspace into the target's focused leaf
/// pane, then close the source. Tab IDs and per-tab state (pin_command,
/// custom_color, terminal handles) are preserved by `move_tab_to_pane`, so
/// sidecar lookups, attention badges and the recent-sessions list keep
/// working — only the owning workspace changes.
///
/// Returns `true` to acknowledge the drop. `close_workspace_by_id` handles
/// shifting `active_idx`, dropping the sidebar row, and saving the session.
fn merge_workspaces(state: &State, source_id: &str, target_id: &str) -> bool {
    if source_id == target_id {
        return false;
    }

    let (source_root, target_root) = {
        let s = state.borrow();
        let Some(src) = s.workspaces.iter().find(|w| w.id == source_id) else {
            return false;
        };
        let Some(tgt) = s.workspaces.iter().find(|w| w.id == target_id) else {
            return false;
        };
        (src.root.clone(), tgt.root.clone())
    };

    let target_pane = find_leaf_pane(&target_root, gtk::Orientation::Horizontal, true);

    // Snapshot the source's (pane_id, tab_id) pairs *before* moving anything.
    // move_tab_to_pane reparents the tab widget out of the source pane, so
    // re-walking the source mid-iteration would skip entries.
    let movements = pane::workspace_tab_locations(&source_root);

    for (pane_id, tab_id) in movements {
        let Some(source_pane) = pane::find_pane_widget_by_id(pane_id) else {
            continue;
        };
        let _ = pane::move_tab_to_pane(&source_pane, &tab_id, &target_pane);
    }

    // Recompute the target's per-row sidebar buttons (pinned-command toggle
    // visibility) since we may have brought pinned tabs in.
    refresh_workspace_sidebar_controls(state, target_id);

    // Close the (now-empty) source workspace. This handles active_idx fixup,
    // sidebar row removal, and queues a session save internally.
    close_workspace_by_id(state, source_id);

    true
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
        find_leaf_pane(&workspace.root, gtk::Orientation::Horizontal, true)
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
    let split_container = SplitTreeContainer::new(state, pane.clone().upcast());
    let root = split_container.widget().clone();

    let SidebarRowWidgets {
        row,
        name_label,
        claude_button,
        codex_button,
        idea_button,
        power_button,
        notify_dot,
        notify_label,
        path_label,
        expander_button,
        sessions_revealer,
        sessions_box,
    } = build_sidebar_row(&seed.name, seed.folder_path.as_deref());
    let row_clone = row.clone();
    {
        let mut app_state = state.borrow_mut();
        app_state.stack.add_named(&root, Some(&stack_name));
        app_state.sidebar_list.append(&row);
        install_workspace_row_interactions(
            state,
            &new_workspace_id,
            &row,
            &claude_button,
            &codex_button,
            &idea_button,
            &power_button,
        );

        app_state.workspaces.push(Workspace {
            id: new_workspace_id.clone(),
            name: seed.name.clone(),
            root: root.clone().upcast(),
            split_container,
            sidebar_row: row,
            name_label,
            claude_button,
            codex_button,
            idea_button,
            power_button,
            notify_dot,
            notify_label,
            unread: false,
            favorite: false,
            custom_color: None,
            cwd: Rc::new(RefCell::new(seed.cwd.clone())),
            folder_path: seed.folder_path.clone(),
            path_label,
            expander_button,
            sessions_revealer,
            sessions_box,
            restore_expanded: Cell::new(false),
        });
        app_state.active_idx = app_state.workspaces.len() - 1;
        app_state.stack.set_visible_child_name(&stack_name);
    }

    let _ = &row_clone;
    select_active_workspace_row(state);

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
    claude_button: &gtk::Button,
    codex_button: &gtk::Button,
    idea_button: &gtk::Button,
    power_button: &gtk::ToggleButton,
) {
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
            r.remove_css_class("limux-drop-above");
            r.remove_css_class("limux-drop-below");
            r.remove_css_class("limux-drop-merge");
            r.remove_css_class("limux-tab-drop-target");

            let dragged_workspace = state.borrow().workspace_dragging.clone();
            match dragged_workspace {
                Some(ref dragged_workspace_id) if dragged_workspace_id != &target_workspace_id => {
                    // Three zones: top quarter = reorder above, bottom quarter
                    // = reorder below, middle 50% = merge (drop tabs into the
                    // target workspace and close the source).
                    match drop_zone_for_y(y, h) {
                        DropZone::Above => r.add_css_class("limux-drop-above"),
                        DropZone::Merge => r.add_css_class("limux-drop-merge"),
                        DropZone::Below => r.add_css_class("limux-drop-below"),
                    }
                }
                None => {
                    r.add_css_class("limux-tab-drop-target");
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
                        let target_idx = {
                            let app_state = state.borrow();
                            app_state
                                .workspaces
                                .iter()
                                .position(|workspace| workspace.id == target_workspace_id)
                        };
                        if let Some(target_idx) = target_idx {
                            switch_workspace(&state, target_idx);
                            select_active_workspace_row(&state);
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
            r.remove_css_class("limux-drop-above");
            r.remove_css_class("limux-drop-below");
            r.remove_css_class("limux-drop-merge");
            r.remove_css_class("limux-tab-drop-target");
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
            r.remove_css_class("limux-drop-above");
            r.remove_css_class("limux-drop-below");
            r.remove_css_class("limux-drop-merge");
            r.remove_css_class("limux-tab-drop-target");
            if let Some(source) = hover_timer.borrow_mut().take() {
                source.remove();
            }
            if let Ok(payload) = value.get::<String>() {
                if payload.contains(':') {
                    return handle_tab_drop_to_workspace(&state, &target_workspace_id, &payload);
                }
                if payload != target_workspace_id {
                    let h = r.height() as f64;
                    return match drop_zone_for_y(y, h) {
                        DropZone::Above => reorder_workspace_by_id(
                            &state,
                            &payload,
                            &target_workspace_id,
                            false,
                        ),
                        DropZone::Below => reorder_workspace_by_id(
                            &state,
                            &payload,
                            &target_workspace_id,
                            true,
                        ),
                        DropZone::Merge => {
                            merge_workspaces(&state, &payload, &target_workspace_id)
                        }
                    };
                }
            }
            false
        });
    }
    row.add_controller(drop_target);

    {
        let state = state.clone();
        let workspace_id = workspace_id.to_string();
        claude_button.connect_clicked(move |_| {
            spawn_command_in_workspace(&state, &workspace_id, "claude");
        });
    }

    {
        let state = state.clone();
        let workspace_id = workspace_id.to_string();
        codex_button.connect_clicked(move |_| {
            spawn_command_in_workspace(&state, &workspace_id, "codex");
        });
    }

    {
        let state = state.clone();
        let workspace_id = workspace_id.to_string();
        idea_button.connect_clicked(move |_| {
            open_workspace_in_idea(&state, &workspace_id);
        });
    }

    {
        let state = state.clone();
        let workspace_id = workspace_id.to_string();
        power_button.connect_toggled(move |btn| {
            if btn.is_active() {
                run_pinned_commands_in_workspace(&state, &workspace_id);
            } else {
                stop_pinned_commands_in_workspace(&state, &workspace_id);
            }
        });
    }
}

fn run_pinned_commands_in_workspace(state: &State, workspace_id: &str) {
    // Run is the "first time after restart" path — terminals in non-active
    // workspaces have not realized their GLArea yet, so their ghostty surface
    // is None and `run_shell_command` would silently no-op. Switch to the
    // workspace first so GTK realizes the GLAreas (which spawns the ghostty
    // surface in the realize callback), then defer the actual command fan-out
    // to the next idle tick to give realization time to complete.
    let target_idx = {
        let s = state.borrow();
        s.workspaces.iter().position(|w| w.id == workspace_id)
    };
    let Some(target_idx) = target_idx else { return };
    let active_idx = state.borrow().active_idx;

    if target_idx == active_idx {
        // Already active — surfaces are live, run immediately.
        if let Some(root) = workspace_root(state, workspace_id) {
            pane::set_pinned_commands_active(&root, true);
        }
        return;
    }

    switch_workspace(state, target_idx);
    // switch_workspace changes active_idx and the stack's visible child, but
    // does not touch the sidebar ListBox selection — sync it so the
    // highlighted row matches the workspace we just switched to.
    select_active_workspace_row(state);

    let state_clone = state.clone();
    let workspace_id = workspace_id.to_string();
    glib::timeout_add_local_once(std::time::Duration::from_millis(150), move || {
        if let Some(root) = workspace_root(&state_clone, &workspace_id) {
            pane::set_pinned_commands_active(&root, true);
        }
    });
}

fn stop_pinned_commands_in_workspace(state: &State, workspace_id: &str) {
    let Some(root) = workspace_root(state, workspace_id) else {
        return;
    };
    pane::set_pinned_commands_active(&root, false);
}

fn workspace_root(state: &State, workspace_id: &str) -> Option<gtk::Widget> {
    state
        .borrow()
        .workspaces
        .iter()
        .find(|w| w.id == workspace_id)
        .map(|w| w.root.clone())
}

/// Show the power toggle and hide the Claude/Codex icons when the workspace
/// has at least one tab with a saved pin_command. Called whenever pin_command
/// state changes (pin/unpin/edit) and once per workspace at restore time.
pub(crate) fn refresh_workspace_sidebar_controls(state: &State, workspace_id: &str) {
    // Track the previous section assignment so we only reorder rows when the
    // workspace actually moves between the Regular and Commands sections.
    let needs_reorder = {
        let s = state.borrow();
        let Some(workspace) = s.workspaces.iter().find(|w| w.id == workspace_id) else {
            return;
        };
        let has_pinned = pane::workspace_has_pinned_command(&workspace.root);
        workspace.claude_button.set_visible(!has_pinned);
        workspace.codex_button.set_visible(!has_pinned);
        workspace.idea_button.set_visible(!has_pinned);
        workspace.power_button.set_visible(has_pinned);
        if !has_pinned && workspace.power_button.is_active() {
            // Workspace lost its last pin_command — no commands to control any
            // more. Reset the toggle so re-pinning starts in the OFF position.
            workspace.power_button.set_active(false);
        }
        if has_pinned {
            // Command workspaces don't participate in the per-workspace agent
            // session expander — hide the chevron and collapse the drawer.
            workspace.expander_button.set_visible(false);
            if workspace.expander_button.is_active() {
                workspace.expander_button.set_active(false);
            }
            workspace.sessions_revealer.set_reveal_child(false);
        }
        // Detect whether the row currently lives in the list it should belong
        // to. If not, the workspace just transitioned across the divider —
        // re-route it via sync_sidebar_row_order.
        let row = &workspace.sidebar_row;
        let in_commands_list = row
            .parent()
            .and_then(|p| p.downcast::<gtk::ListBox>().ok())
            .map(|list| list == s.commands_list)
            .unwrap_or(false);
        has_pinned != in_commands_list
    };
    if needs_reorder {
        {
            let mut s = state.borrow_mut();
            sync_sidebar_row_order(&mut s);
        }
        select_active_workspace_row(state);
    }
}

/// Open the workspace's folder in IntelliJ IDEA. Resolves the folder by
/// preferring `folder_path` (the path the workspace was opened with), then the
/// live `cwd` (last OSC 7 from any terminal). Tries `idea` on PATH first; if
/// it is not installed as a launcher, falls back to the highest-versioned
/// `~/dev/tools/idea-IU-*/bin/idea` (the manual install layout used on this
/// machine). Errors surface via `show_runtime_error`.
fn open_workspace_in_idea(state: &State, workspace_id: &str) {
    let folder = {
        let s = state.borrow();
        s.workspaces
            .iter()
            .find(|w| w.id == workspace_id)
            .and_then(|w| {
                w.folder_path
                    .clone()
                    .or_else(|| w.cwd.borrow().clone())
            })
    };

    let mut primary = std::process::Command::new("idea");
    if let Some(ref path) = folder {
        primary.arg(path);
    }
    match primary.spawn() {
        Ok(_) => return,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // `idea` not on PATH — fall through to the manual-install lookup.
        }
        Err(err) => {
            let detail = match folder.as_ref() {
                Some(p) => format!("Failed to launch `idea {p}`: {err}"),
                None => format!("Failed to launch `idea`: {err}"),
            };
            eprintln!("limux: {detail}");
            show_runtime_error(state, "Failed to open IDEA", &detail);
            return;
        }
    }

    let Some(fallback_path) = find_idea_in_dev_tools() else {
        let detail = "IntelliJ IDEA is not on PATH and no `~/dev/tools/idea-IU-*/bin/idea` install was found.".to_string();
        eprintln!("limux: {detail}");
        show_runtime_error(state, "Failed to open IDEA", &detail);
        return;
    };

    let mut fallback = std::process::Command::new(&fallback_path);
    if let Some(ref path) = folder {
        fallback.arg(path);
    }
    if let Err(err) = fallback.spawn() {
        let detail = format!(
            "Failed to launch `{}`: {err}",
            fallback_path.display()
        );
        eprintln!("limux: {detail}");
        show_runtime_error(state, "Failed to open IDEA", &detail);
    }
}

/// Locate `idea` under `~/dev/tools/idea-IU-*/bin/idea`. Returns the
/// lexicographically-greatest match (which, for JetBrains' versioned dir
/// names like `idea-IU-261.22158.277`, picks the newest install).
fn find_idea_in_dev_tools() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    let tools_dir = std::path::Path::new(&home).join("dev/tools");
    let mut best: Option<(String, std::path::PathBuf)> = None;
    for entry in std::fs::read_dir(&tools_dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("idea-IU-") {
            continue;
        }
        let candidate = entry.path().join("bin/idea");
        if !candidate.is_file() {
            continue;
        }
        match best {
            Some((ref bn, _)) if bn >= &name => {}
            _ => best = Some((name, candidate)),
        }
    }
    best.map(|(_, p)| p)
}

/// Activate the given workspace and add a new terminal tab in its focused pane
/// that runs the given shell command (e.g. `claude` or `codex`).
fn spawn_command_in_workspace(state: &State, workspace_id: &str, command: &str) {
    let idx = state
        .borrow()
        .workspaces
        .iter()
        .position(|workspace| workspace.id == workspace_id);
    let Some(idx) = idx else { return };
    activate_workspace_shortcut(state, idx);

    let Some((_ws_id, pane_widget)) = find_focused_pane(state) else {
        return;
    };
    pane::add_terminal_tab_to_pane_with_command(&pane_widget, command.to_string());
}

#[allow(deprecated)]
fn add_workspace(state: &State, _working_directory: Option<&str>) {
    // Open a folder chooser dialog (using FileChooserDialog to avoid portal crashes)
    let window: Option<gtk::Window> = {
        let s = state.borrow();
        s.stack
            .root()
            .and_then(|r| r.downcast::<gtk::Window>().ok())
    };

    let dialog = gtk::FileChooserDialog::new(
        Some("Open Folder as Workspace"),
        window.as_ref(),
        gtk::FileChooserAction::SelectFolder,
        &[
            ("Cancel", gtk::ResponseType::Cancel),
            ("Open", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_modal(true);

    // Start in the home directory
    if let Some(home) = dirs::home_dir() {
        let home_file = gtk::gio::File::for_path(&home);
        let _ = dialog.set_current_folder(Some(&home_file));
    }

    let state = state.clone();
    dialog.connect_response(move |dlg, response| {
        if response == gtk::ResponseType::Accept {
            if let Some(file) = dlg.file() {
                if let Some(path) = file.path() {
                    let path_str = path.to_string_lossy().to_string();
                    let folder_name = path
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_else(|| path_str.clone());
                    create_workspace_with_folder(&state, &folder_name, &path_str);
                }
            }
        }
        dlg.close();
    });

    dialog.show();
}

fn create_workspace_with_folder(state: &State, name: &str, folder_path: &str) {
    let workspace = WorkspaceState {
        name: name.to_string(),
        favorite: false,
        cwd: Some(folder_path.to_string()),
        folder_path: Some(folder_path.to_string()),
        custom_color: None,
        expanded: false,
        layout: LayoutNodeState::Pane(PaneState::fallback(Some(folder_path))),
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
                let app_state = state.borrow();
                let focused = workspace_payload(&app_state, app_state.active_idx)
                    .map(|payload| {
                        serde_json::json!({
                            "workspace_id": payload["workspace_id"],
                            "workspace_ref": payload["workspace_ref"],
                            "title": payload["title"],
                            "name": payload["name"],
                        })
                    })
                    .unwrap_or(serde_json::Value::Null);
                serde_json::json!({
                    "name": "limux-control",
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

            switch_workspace(state, index);
            select_active_workspace_row(state);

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
                pane::terminal_handle_for_surface(&workspace.root, surface_hint.as_deref()).map(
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

            handle.send_text(&text);
            if let Some(map) = payload.as_object_mut() {
                map.insert("ok".to_string(), serde_json::Value::Bool(true));
            }
            let _ = reply.send(Ok(payload));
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
    let id = uuid::Uuid::new_v4().to_string();
    let stack_name = format!("ws-{id}");
    let working_dir = workspace
        .folder_path
        .as_deref()
        .or(workspace.cwd.as_deref());
    let (root, split_container) =
        build_workspace_root(state, &shortcuts, &id, working_dir, &workspace.layout);
    stack.add_named(&root, Some(&stack_name));

    let SidebarRowWidgets {
        row,
        name_label,
        claude_button,
        codex_button,
        idea_button,
        power_button,
        notify_dot,
        notify_label,
        path_label,
        expander_button,
        sessions_revealer,
        sessions_box,
    } = build_sidebar_row(&workspace.name, workspace.folder_path.as_deref());
    sidebar_list.append(&row);
    install_workspace_row_interactions(
        state,
        &id,
        &row,
        &claude_button,
        &codex_button,
        &idea_button,
        &power_button,
    );

    let cwd: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(workspace.cwd.clone()));
    let ws = Workspace {
        id,
        name: workspace.name.clone(),
        root,
        split_container,
        sidebar_row: row.clone(),
        name_label,
        claude_button,
        codex_button,
        idea_button,
        power_button,
        notify_dot,
        notify_label,
        unread: false,
        favorite: workspace.favorite,
        custom_color: workspace.custom_color.clone(),
        cwd,
        folder_path: workspace.folder_path.clone(),
        path_label,
        expander_button,
        sessions_revealer,
        sessions_box,
        restore_expanded: Cell::new(workspace.expanded),
    };

    if workspace.favorite {
        set_workspace_favorite_visual(&ws);
    }
    apply_workspace_color_visual(&ws);

    let workspace_id_for_refresh = ws.id.clone();
    {
        let mut s = state.borrow_mut();
        s.workspaces.push(ws);
        s.active_idx = s.workspaces.len() - 1;
    }

    refresh_workspace_sidebar_controls(state, &workspace_id_for_refresh);

    stack.set_visible_child_name(&stack_name);
    select_active_workspace_row(state);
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
    let state_for_split = state.clone();
    let state_for_close = state.clone();
    let state_for_bell = state.clone();
    let state_for_desktop_notification = state.clone();
    let state_for_keybinds = state.clone();
    let state_for_pwd = state.clone();
    let state_for_empty = state.clone();
    let state_for_state_changed = state.clone();
    let ws_id_state_changed = ws_id.to_string();
    let ws_id_split = ws_id.to_string();
    let ws_id_close = ws_id.to_string();
    let ws_id_bell = ws_id.to_string();
    let ws_id_desktop_notification = ws_id.to_string();
    let ws_id_pwd = ws_id.to_string();
    let ws_id_empty = ws_id.to_string();
    let state_for_split_with_tab = state.clone();
    let state_for_config = state.clone();
    let ws_id_split_with_tab = ws_id.to_string();

    let callbacks = Rc::new(PaneCallbacks {
        on_split: Box::new(move |pane_widget, orientation| {
            split_pane(
                &state_for_split,
                &ws_id_split,
                pane_widget,
                orientation,
                SplitPaneOptions {
                    initial_state: None,
                    skip_default_tab: false,
                    new_pane_first: false,
                    persist: true,
                },
            );
        }),
        on_close_pane: Box::new(move |pane_widget| {
            remove_pane_internal(&state_for_close, &ws_id_close, pane_widget, true);
        }),
        on_bell: Box::new(move || {
            // Defer to avoid RefCell borrow conflicts — bell can fire during state mutation
            let state = state_for_bell.clone();
            let ws_id = ws_id_bell.clone();
            glib::idle_add_local_once(move || {
                mark_workspace_unread(&state, &ws_id);
            });
        }),
        on_desktop_notification: Box::new(move |title: &str, body: &str| {
            let state = state_for_desktop_notification.clone();
            let ws_id = ws_id_desktop_notification.clone();
            let message = workspace_notification_message(title, body);
            glib::idle_add_local_once(move || {
                mark_workspace_unread_with_message(&state, &ws_id, &message);
            });
        }),
        on_open_browser_here: Box::new(move |pane_widget| {
            pane::add_browser_tab_to_pane(pane_widget);
        }),
        on_open_keybinds: Box::new(move |anchor| {
            open_keybind_editor_tab(&state_for_keybinds, anchor);
        }),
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
        on_empty: Box::new(move |pane_widget, reason| {
            let persist = matches!(reason, pane::PaneEmptyReason::ClosedLastTab);
            // Closing the last tab of the only pane in a workspace would
            // otherwise destroy the workspace. Keep it alive by spawning a
            // fresh default terminal tab instead.
            if matches!(reason, pane::PaneEmptyReason::ClosedLastTab) {
                let is_single_pane = state_for_empty
                    .borrow()
                    .workspaces
                    .iter()
                    .find(|w| w.id == ws_id_empty)
                    .map(|ws| ws.split_container.is_single_pane())
                    .unwrap_or(false);
                if is_single_pane {
                    pane::add_terminal_tab_to_pane(pane_widget);
                    return;
                }
            }
            remove_pane_internal(&state_for_empty, &ws_id_empty, pane_widget, persist);
        }),
        on_state_changed: Box::new({
            let state = state_for_state_changed.clone();
            let ws_id = ws_id_state_changed.clone();
            move || {
                request_session_save(&state);
                refresh_workspace_sidebar_controls(&state, &ws_id);
            }
        }),
        on_split_with_tab: Box::new(
            move |source_pane, target_pane, orientation, tab_id, new_pane_first| {
                handle_split_with_tab(
                    &state_for_split_with_tab,
                    &ws_id_split_with_tab,
                    source_pane,
                    target_pane,
                    orientation,
                    &tab_id,
                    new_pane_first,
                );
            },
        ),
        current_config: Box::new(move || {
            let s = state_for_config.borrow();
            s.config.clone()
        }),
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
        close_workspace_by_id(state, &id);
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
    s.stack.remove(&ws.root);
    if let Some(parent) = ws.sidebar_row.parent() {
        if let Ok(list) = parent.downcast::<gtk::ListBox>() {
            list.remove(&ws.sidebar_row);
        }
    }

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

    drop(s);

    // Removing a workspace may have emptied the COMMANDS section. Rebuild
    // both lists so the section visibility reflects the new state.
    {
        let mut s = state.borrow_mut();
        sync_sidebar_row_order(&mut s);
    }
    select_active_workspace_row(state);
    if persist {
        request_session_save(state);
    }
}

fn switch_workspace(state: &State, idx: usize) {
    let (stack, stack_name, unread_handles, focus_root, attn_tabs_to_clear) = {
        let mut s = state.borrow_mut();
        if idx >= s.workspaces.len() || idx == s.active_idx {
            return;
        }
        s.active_idx = idx;
        let stack = s.stack.clone();
        let stack_name = format!("ws-{}", s.workspaces[idx].id);
        let focus_root = s.workspaces[idx].root.clone();
        // Treat the workspace switch as the user acknowledging any pending
        // turn-complete signals for tabs in this workspace. Reconcile no
        // longer auto-clears, so without this explicit clear the blue tint
        // would persist forever on cross-workspace attention.
        let attn_tabs_to_clear = pane::workspace_tab_ids(&focus_root);

        let unread_handles = if s.workspaces[idx].unread {
            let ws = &mut s.workspaces[idx];
            ws.unread = false;
            Some((
                ws.notify_dot.clone(),
                ws.notify_label.clone(),
                ws.sidebar_row.clone(),
            ))
        } else {
            None
        };

        (
            stack,
            stack_name,
            unread_handles,
            focus_root,
            attn_tabs_to_clear,
        )
    };

    stack.set_visible_child_name(&stack_name);
    glib::idle_add_local_once(move || {
        focus_workspace_entrypoint(&focus_root);
    });

    if let Some((notify_dot, notify_label, sidebar_row)) = unread_handles {
        notify_dot.remove_css_class("limux-notify-dot");
        notify_dot.add_css_class("limux-notify-dot-hidden");
        notify_label.remove_css_class("limux-notify-msg-unread");
        notify_label.add_css_class("limux-notify-msg");
        notify_label.set_visible(false);
        if let Some(row_box) = sidebar_row.child() {
            row_box.remove_css_class("limux-sidebar-row-unread");
        }
    }

    for tab_id in attn_tabs_to_clear {
        crate::limux_tab_sidecar::clear_attention(&tab_id);
    }

    reconcile_attention_now(state);

    request_session_save(state);
}

fn cycle_workspace(state: &State, direction: i32) {
    let new_idx = {
        let s = state.borrow();
        let len = s.workspaces.len();
        if len <= 1 {
            return;
        }
        ((s.active_idx as i32 + direction).rem_euclid(len as i32)) as usize
    };
    switch_workspace(state, new_idx);
    select_active_workspace_row(state);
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
    let (paned, sidebar, current, is_visible, target_width, prior_animation, epoch) = {
        let mut s = state.borrow_mut();
        let Some(sidebar) = s.paned.start_child() else {
            return;
        };
        let current = s.paned.position();
        let is_visible = current > 10; // treat < 10px as collapsed
        if is_visible {
            s.sidebar_expanded_width = current;
        }
        let target_width = s.sidebar_expanded_width.max(SIDEBAR_WIDTH);
        let prior_animation = s.sidebar_animation.take();
        s.sidebar_animation_epoch = s.sidebar_animation_epoch.wrapping_add(1);
        (
            s.paned.clone(),
            sidebar,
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
            let p = paned.clone();
            move |value| {
                p.set_position(value as i32);
            }
        });
        let animation = adw::TimedAnimation::builder()
            .widget(&paned)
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
                sidebar.set_visible(false);
                request_session_save(&state_for_done);
            }
        });
        state.borrow_mut().sidebar_animation = Some(animation.clone());
        animation.play();
    } else {
        // Expand: make sidebar visible, then animate position from 0 to remembered width.
        sidebar.set_visible(true);
        paned.set_position(0);
        let target = adw::CallbackAnimationTarget::new({
            let p = paned.clone();
            move |value| {
                p.set_position(value as i32);
            }
        });
        let animation = adw::TimedAnimation::builder()
            .widget(&paned)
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

struct SplitPaneOptions {
    initial_state: Option<PaneState>,
    skip_default_tab: bool,
    new_pane_first: bool,
    persist: bool,
}

fn split_pane(
    state: &State,
    ws_id: &str,
    pane_widget: &gtk::Widget,
    orientation: gtk::Orientation,
    options: SplitPaneOptions,
) -> gtk::Widget {
    let (shortcuts, wd, container) = {
        let s = state.borrow();
        (
            s.shortcuts.clone(),
            s.workspaces
                .iter()
                .find(|w| w.id == ws_id)
                .and_then(|ws| ws.folder_path.clone().or_else(|| ws.cwd.borrow().clone())),
            s.workspaces
                .iter()
                .find(|w| w.id == ws_id)
                .map(|ws| ws.split_container.clone()),
        )
    };
    let Some(container) = container else {
        return pane_widget.clone();
    };

    let new_pane = create_pane_for_workspace(
        state,
        &shortcuts,
        ws_id,
        wd.as_deref(),
        options.initial_state.as_ref(),
        options.skip_default_tab,
    );

    // Mutate the data model and trigger async widget tree rebuild.
    // The existing pane's GLArea will be unrealized then re-realized
    // on separate ticks, avoiding the GTK4 GLArea breakage.
    container.split(
        pane_widget,
        new_pane.clone().upcast(),
        orientation,
        options.new_pane_first,
        layout_state::DEFAULT_SPLIT_RATIO,
    );
    if options.persist {
        request_session_save(state);
    }
    new_pane.upcast()
}

fn remove_pane(state: &State, ws_id: &str, pane_widget: &gtk::Widget) {
    remove_pane_internal(state, ws_id, pane_widget, true);
}

fn remove_pane_internal(state: &State, ws_id: &str, pane_widget: &gtk::Widget, persist: bool) {
    let container = {
        let s = state.borrow();
        s.workspaces
            .iter()
            .find(|w| w.id == ws_id)
            .map(|ws| ws.split_container.clone())
    };

    let Some(container) = container else { return };

    // If this is the only pane, close the entire workspace
    if container.is_single_pane() {
        close_workspace_by_id(state, ws_id);
        return;
    }

    // Mutate the data model and trigger async widget tree rebuild
    container.remove(pane_widget);

    if persist {
        request_session_save(state);
    }
}

fn handle_split_with_tab(
    state: &State,
    ws_id: &str,
    source_pane: &gtk::Widget,
    target_pane: &gtk::Widget,
    orientation: gtk::Orientation,
    tab_id: &str,
    new_pane_first: bool,
) {
    if pane::tab_title(source_pane, tab_id).is_none() {
        return;
    }
    let new_pane = split_pane(
        state,
        ws_id,
        target_pane,
        orientation,
        SplitPaneOptions {
            initial_state: None,
            skip_default_tab: true,
            new_pane_first,
            persist: false,
        },
    );
    if pane::move_tab_to_pane(source_pane, tab_id, &new_pane) {
        request_session_save(state);
    }
}

/// Find the focused pane widget (a gtk::Box with class limux-pane-toolbar child)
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

    let mut widget: Option<gtk::Widget> = Some(focus);
    while let Some(w) = widget {
        if let Some(bx) = w.downcast_ref::<gtk::Box>() {
            let mut child = bx.first_child();
            while let Some(c) = child {
                if c.has_css_class("limux-pane-header") {
                    return Some((ws_id, w));
                }
                child = c.next_sibling();
            }
        }
        widget = w.parent();
    }

    let _ = root;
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

    Some((ws_id, first_leaf_pane(&root)))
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

fn quit_app(state: &State) {
    save_session_now(state);
    state.borrow().app.quit();
}

fn spawn_new_instance(state: &State) -> bool {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            let detail = format!("Failed to resolve the current Limux executable: {err}");
            eprintln!("limux: {detail}");
            show_runtime_error(state, "Failed to open a new Limux instance", &detail);
            return false;
        }
    };

    match std::process::Command::new(exe).spawn() {
        Ok(_) => true,
        Err(err) => {
            let detail = format!("Failed to launch a new Limux instance: {err}");
            eprintln!("limux: {detail}");
            show_runtime_error(state, "Failed to open a new Limux instance", &detail);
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
        ShortcutCommand::TerminalPaste => target.paste_clipboard_smart(),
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
    let detail = format!("Failed to save Limux settings: {err}");
    eprintln!("limux: {detail}");
    show_runtime_error(state, "Failed to save settings", &detail);
}

fn broadcast_font_size(size: f32) {
    let action = format!("set_font_size:{size}");
    crate::terminal::broadcast_binding_action(&action);
}

fn dispatch_browser_command(state: &State, command: ShortcutCommand) -> bool {
    let pane::FocusedShortcutTarget::Browser(target) = focused_shortcut_target(state) else {
        return false;
    };

    match command {
        ShortcutCommand::BrowserFocusLocation => target.focus_location(),
        ShortcutCommand::BrowserBack => target.go_back(),
        ShortcutCommand::BrowserForward => target.go_forward(),
        ShortcutCommand::BrowserReload => target.reload(),
        ShortcutCommand::BrowserInspector => target.show_inspector(),
        ShortcutCommand::BrowserConsole => target.show_console(),
        ShortcutCommand::SurfaceFind => target.show_find(),
        ShortcutCommand::SurfaceFindNext => target.find_next(),
        ShortcutCommand::SurfaceFindPrevious => target.find_previous(),
        ShortcutCommand::SurfaceFindHide => target.hide_find(),
        ShortcutCommand::SurfaceUseSelectionForFind => target.use_selection_for_find(),
        ShortcutCommand::OpenBrowserInSplit => {
            let uri = target.current_uri();
            let Some((ws_id, pane_widget)) = find_leaf_focused_pane(state) else {
                return false;
            };
            let _ = split_pane(
                state,
                &ws_id,
                &pane_widget,
                gtk::Orientation::Horizontal,
                SplitPaneOptions {
                    initial_state: Some(PaneState::browser_only(uri.as_deref())),
                    skip_default_tab: false,
                    new_pane_first: false,
                    persist: true,
                },
            );
            true
        }
        _ => false,
    }
}

fn split_focused_pane(state: &State, orientation: gtk::Orientation) {
    if let Some((ws_id, pane_widget)) = find_focused_pane(state) {
        let _ = split_pane(
            state,
            &ws_id,
            &pane_widget,
            orientation,
            SplitPaneOptions {
                initial_state: None,
                skip_default_tab: false,
                new_pane_first: false,
                persist: true,
            },
        );
    }
}

fn cycle_focused_pane_tab(state: &State, delta: i32) {
    if let Some((_ws_id, pane_widget)) = find_focused_pane(state) {
        pane::cycle_tab_in_pane(&pane_widget, delta);
    }
}

fn close_focused_tab(state: &State) {
    if let Some((ws_id, pane_widget)) = find_focused_pane(state) {
        let parent = pane_widget.parent();
        // If this is the only pane (parent is Stack), don't close — keep workspace alive
        if let Some(ref p) = parent {
            if p.downcast_ref::<gtk::Stack>().is_some() {
                return;
            }
        }
        remove_pane(state, &ws_id, &pane_widget);
    }
}

fn add_tab_to_focused_pane(_state: &State, _browser: bool) {
    if let Some((_ws_id, pane_widget)) = find_focused_pane(_state) {
        if _browser {
            pane::add_browser_tab_to_pane(&pane_widget);
        } else {
            pane::add_terminal_tab_to_pane(&pane_widget);
        }
    }
}

/// Direction for pane navigation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Direction {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PaneBounds {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct NeighborScore {
    has_overlap: bool,
    overlap: i32,
    gap: i32,
    center_delta: i32,
}

/// Focus the neighboring pane in the given direction by walking the gtk::Paned tree.
fn focus_pane_in_direction(state: &State, direction: Direction) {
    let (_ws_id, pane_widget) = match find_focused_pane(state) {
        Some(v) => v,
        None => return,
    };
    let root = state.borrow().window.clone().upcast::<gtk::Widget>();

    // Determine which axis and sides we care about.
    let (target_orientation, must_be_start) = match direction {
        Direction::Left => (gtk::Orientation::Horizontal, false), // must be end_child to go left
        Direction::Right => (gtk::Orientation::Horizontal, true), // must be start_child to go right
        Direction::Up => (gtk::Orientation::Vertical, false),     // must be end_child to go up
        Direction::Down => (gtk::Orientation::Vertical, true),    // must be start_child to go down
    };

    // Walk up from the focused pane to find a gtk::Paned with the right
    // orientation where the current subtree is on the correct side.
    let mut current: gtk::Widget = pane_widget.clone();
    loop {
        let parent = match current.parent() {
            Some(p) => p,
            None => return, // reached the top without finding a valid split
        };
        if let Some(paned) = parent.downcast_ref::<gtk::Paned>() {
            if paned.orientation() == target_orientation {
                let is_start = paned.start_child().map(|c| c == current).unwrap_or(false);
                if is_start == must_be_start {
                    // Found the split point. Navigate to the sibling subtree.
                    let sibling = if must_be_start {
                        paned.end_child()
                    } else {
                        paned.start_child()
                    };
                    if let Some(sibling) = sibling {
                        let leaf =
                            best_directional_leaf_pane(&pane_widget, &sibling, &root, direction)
                                .unwrap_or_else(|| {
                                    // Fall back to the old edge-based heuristic if bounds
                                    // are unavailable for some reason.
                                    let prefer_start = !must_be_start;
                                    find_leaf_pane(&sibling, target_orientation, prefer_start)
                                });
                        // Find the GLArea inside the pane and focus it directly
                        if let Some(gl) = find_gl_area(&leaf) {
                            gl.grab_focus();
                        }
                    }
                    return;
                }
            }
        }
        current = parent;
    }
}

fn widget_bounds_in_root(widget: &gtk::Widget, root: &gtk::Widget) -> Option<PaneBounds> {
    let allocation = widget.allocation();
    let width = allocation.width();
    let height = allocation.height();
    if width <= 0 || height <= 0 {
        return None;
    }

    let (left, top) = widget.translate_coordinates(root, 0.0, 0.0)?;
    Some(PaneBounds {
        left,
        top,
        right: left + f64::from(width),
        bottom: top + f64::from(height),
    })
}

fn overlap_1d(a_start: f64, a_end: f64, b_start: f64, b_end: f64) -> i32 {
    (a_end.min(b_end) - a_start.max(b_start)).max(0.0).round() as i32
}

fn directional_neighbor_score(
    current: PaneBounds,
    candidate: PaneBounds,
    direction: Direction,
) -> Option<NeighborScore> {
    let (gap, overlap, current_center, candidate_center) = match direction {
        Direction::Left => (
            current.left - candidate.right,
            overlap_1d(current.top, current.bottom, candidate.top, candidate.bottom),
            (current.top + current.bottom) / 2.0,
            (candidate.top + candidate.bottom) / 2.0,
        ),
        Direction::Right => (
            candidate.left - current.right,
            overlap_1d(current.top, current.bottom, candidate.top, candidate.bottom),
            (current.top + current.bottom) / 2.0,
            (candidate.top + candidate.bottom) / 2.0,
        ),
        Direction::Up => (
            current.top - candidate.bottom,
            overlap_1d(current.left, current.right, candidate.left, candidate.right),
            (current.left + current.right) / 2.0,
            (candidate.left + candidate.right) / 2.0,
        ),
        Direction::Down => (
            candidate.top - current.bottom,
            overlap_1d(current.left, current.right, candidate.left, candidate.right),
            (current.left + current.right) / 2.0,
            (candidate.left + candidate.right) / 2.0,
        ),
    };

    if gap < -0.5 {
        return None;
    }

    Some(NeighborScore {
        has_overlap: overlap > 0,
        overlap,
        gap: gap.max(0.0).round() as i32,
        center_delta: (candidate_center - current_center).abs().round() as i32,
    })
}

fn neighbor_score_better(candidate: NeighborScore, best: NeighborScore) -> bool {
    (
        candidate.has_overlap,
        candidate.overlap,
        -candidate.gap,
        -candidate.center_delta,
    ) > (
        best.has_overlap,
        best.overlap,
        -best.gap,
        -best.center_delta,
    )
}

fn collect_leaf_panes(widget: &gtk::Widget, panes: &mut Vec<gtk::Widget>) {
    if pane::is_pane_widget(widget) {
        panes.push(widget.clone());
        return;
    }

    if let Some(paned) = widget.downcast_ref::<gtk::Paned>() {
        if let Some(child) = paned.start_child() {
            collect_leaf_panes(&child, panes);
        }
        if let Some(child) = paned.end_child() {
            collect_leaf_panes(&child, panes);
        }
        return;
    }

    if let Some(stack) = widget.downcast_ref::<gtk::Stack>() {
        if let Some(visible) = stack.visible_child() {
            collect_leaf_panes(&visible, panes);
        }
        return;
    }

    let mut child = widget.first_child();
    while let Some(current) = child {
        collect_leaf_panes(&current, panes);
        child = current.next_sibling();
    }
}

fn best_directional_leaf_pane(
    current_pane: &gtk::Widget,
    sibling_subtree: &gtk::Widget,
    root: &gtk::Widget,
    direction: Direction,
) -> Option<gtk::Widget> {
    let current_bounds = widget_bounds_in_root(current_pane, root)?;
    let mut leaves = Vec::new();
    collect_leaf_panes(sibling_subtree, &mut leaves);

    let mut best: Option<(gtk::Widget, NeighborScore)> = None;
    for leaf in leaves {
        let Some(bounds) = widget_bounds_in_root(&leaf, root) else {
            continue;
        };
        let Some(score) = directional_neighbor_score(current_bounds, bounds, direction) else {
            continue;
        };

        let should_replace = best
            .as_ref()
            .map(|(_, best_score)| neighbor_score_better(score, *best_score))
            .unwrap_or(true);
        if should_replace {
            best = Some((leaf, score));
        }
    }

    best.map(|(leaf, _)| leaf)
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

/// Descend a pane/split subtree to find a leaf pane widget.
/// When encountering a gtk::Paned matching `axis`, prefer `start_child` if
/// `prefer_start` is true (to find the nearest edge). For Paned widgets on
/// the other axis, prefer start_child (arbitrary but consistent).
fn find_leaf_pane(widget: &gtk::Widget, axis: gtk::Orientation, prefer_start: bool) -> gtk::Widget {
    if let Some(paned) = widget.downcast_ref::<gtk::Paned>() {
        let pick_start = if paned.orientation() == axis {
            prefer_start
        } else {
            true // arbitrary default for orthogonal splits
        };
        let child = if pick_start {
            paned.start_child()
        } else {
            paned.end_child()
        };
        match child {
            Some(c) => find_leaf_pane(&c, axis, prefer_start),
            None => widget.clone(),
        }
    } else {
        // Leaf pane — this is a pane gtk::Box
        widget.clone()
    }
}

fn mark_workspace_unread(state: &State, ws_id: &str) {
    mark_workspace_unread_with_message(state, ws_id, "Process needs attention");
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

fn mark_workspace_unread_with_message(state: &State, ws_id: &str, message: &str) {
    let mut s = state.borrow_mut();
    let active_idx = s.active_idx;
    if let Some((idx, ws)) = s
        .workspaces
        .iter_mut()
        .enumerate()
        .find(|(_, w)| w.id == ws_id)
    {
        if idx != active_idx {
            ws.unread = true;
            ws.notify_dot.remove_css_class("limux-notify-dot-hidden");
            ws.notify_dot.add_css_class("limux-notify-dot");
            ws.notify_label.set_label(message);
            ws.notify_label.remove_css_class("limux-notify-msg");
            ws.notify_label.add_css_class("limux-notify-msg-unread");
            ws.notify_label.set_visible(true);
            // Add glow pulse to the sidebar row box
            if let Some(row_box) = ws.sidebar_row.child() {
                row_box.add_css_class("limux-sidebar-row-unread");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::glib;
    use super::gtk::ffi;
    use super::gtk::gdk;
    use super::{
        build_window_css, clamp_workspace_insert_index_for_pinning, directional_neighbor_score,
        drop_zone_for_y, favorites_prefix_len, font_size_after_delta, ghostty_prefers_dark,
        gtk_system_prefers_dark_from_raw, next_active_workspace_index, path_is_ancestor_or_equal,
        queue_session_save_request, resolved_system_prefers_dark, sanitize_background_opacity,
        shortcut_allowed_while_browser_find_active, shortcut_blocked_by_editable,
        shortcut_command_from_key_event, shortcut_dispatch_propagation, tab_drag_workspace_seed,
        use_opaque_window_background, workspace_drop_layout_path, workspace_notification_message,
        Direction, DropZone, EditableCaptureContext, NeighborScore, PaneBounds,
        PortalColorSchemePreference, SessionSaveAccess, SessionSaveRequest, WorkspaceSeedSource,
        BASE_CSS, HOST_ENTRY_CSS_CLASS, WORKSPACE_RENAME_ENTRY_CSS_CLASS,
        WORKSPACE_RENAME_ENTRY_CSS_CLASSES,
    };
    use crate::layout_state::{LayoutNodeState, PaneState, SplitOrientation, SplitState};
    use crate::shortcut_config::{
        default_shortcuts, resolve_shortcuts_from_str, EditableCapturePolicy, ShortcutCommand,
    };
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
    fn directional_neighbor_score_prefers_row_overlap_when_moving_left() {
        let current = PaneBounds {
            left: 100.0,
            top: 100.0,
            right: 200.0,
            bottom: 200.0,
        };
        let top_left = PaneBounds {
            left: 0.0,
            top: 0.0,
            right: 100.0,
            bottom: 100.0,
        };
        let bottom_left = PaneBounds {
            left: 0.0,
            top: 100.0,
            right: 100.0,
            bottom: 200.0,
        };

        let top_score =
            directional_neighbor_score(current, top_left, Direction::Left).expect("top score");
        let bottom_score = directional_neighbor_score(current, bottom_left, Direction::Left)
            .expect("bottom score");

        assert_eq!(
            top_score,
            NeighborScore {
                has_overlap: false,
                overlap: 0,
                gap: 0,
                center_delta: 100,
            }
        );
        assert_eq!(
            bottom_score,
            NeighborScore {
                has_overlap: true,
                overlap: 100,
                gap: 0,
                center_delta: 0,
            }
        );
    }

    #[test]
    fn directional_neighbor_score_prefers_column_overlap_when_moving_up() {
        let current = PaneBounds {
            left: 100.0,
            top: 100.0,
            right: 200.0,
            bottom: 200.0,
        };
        let top_left = PaneBounds {
            left: 0.0,
            top: 0.0,
            right: 100.0,
            bottom: 100.0,
        };
        let top_right = PaneBounds {
            left: 100.0,
            top: 0.0,
            right: 200.0,
            bottom: 100.0,
        };

        let left_score =
            directional_neighbor_score(current, top_left, Direction::Up).expect("left score");
        let right_score =
            directional_neighbor_score(current, top_right, Direction::Up).expect("right score");

        assert_eq!(left_score.overlap, 0);
        assert_eq!(right_score.overlap, 100);
        assert!(right_score.has_overlap);
    }

    #[test]
    fn drop_zone_partitions_row_into_quarter_half_quarter() {
        let h = 40.0;
        // Top quarter → reorder above.
        assert_eq!(drop_zone_for_y(0.0, h), DropZone::Above);
        assert_eq!(drop_zone_for_y(9.0, h), DropZone::Above);
        // Middle 50% → merge.
        assert_eq!(drop_zone_for_y(10.0, h), DropZone::Merge);
        assert_eq!(drop_zone_for_y(20.0, h), DropZone::Merge);
        assert_eq!(drop_zone_for_y(29.99, h), DropZone::Merge);
        // Bottom quarter → reorder below.
        assert_eq!(drop_zone_for_y(30.0, h), DropZone::Below);
        assert_eq!(drop_zone_for_y(39.9, h), DropZone::Below);
        // Degenerate height → merge by default (drop is acknowledged).
        assert_eq!(drop_zone_for_y(0.0, 0.0), DropZone::Merge);
    }

    #[test]
    fn path_is_ancestor_or_equal_handles_boundaries() {
        // Equal paths match.
        assert!(path_is_ancestor_or_equal("/project", "/project"));
        // True ancestor.
        assert!(path_is_ancestor_or_equal("/project", "/project/e2e"));
        assert!(path_is_ancestor_or_equal("/project", "/project/e2e/foo"));
        // Path-component boundary — ancestor must end at a `/`.
        assert!(!path_is_ancestor_or_equal("/project", "/project-other"));
        assert!(!path_is_ancestor_or_equal("/project/e2e", "/project/e2e-bak"));
        // Trailing slashes don't break equality.
        assert!(path_is_ancestor_or_equal("/project/", "/project"));
        assert!(path_is_ancestor_or_equal("/project", "/project/"));
        // Descendant-then-ancestor isn't a match (only the other direction).
        assert!(!path_is_ancestor_or_equal("/project/e2e", "/project"));
    }

    #[test]
    fn build_window_css_uses_resolved_background_opacity() {
        let css = build_window_css(0.42);
        assert!(css.contains(".limux-host-entry"));
        assert!(css.contains(".limux-host-entry text"));
        assert!(css.contains(".limux-host-entry text placeholder"));
        assert!(css.contains(".limux-content"));
        assert!(css.contains("background-color: rgba(23, 23, 23, 0.420);"));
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
    fn base_css_defines_theme_aware_host_entry_styles() {
        assert!(BASE_CSS.contains(":root"));
        assert!(BASE_CSS.contains("@media (prefers-color-scheme: dark)"));
        assert!(BASE_CSS.contains(".limux-host-entry"));
        assert!(BASE_CSS.contains(".limux-host-entry text"));
        assert!(BASE_CSS.contains(".limux-host-entry text placeholder"));
        assert!(BASE_CSS.contains("caret-color: currentColor;"));
    }

    #[test]
    fn workspace_rename_entry_uses_shared_host_entry_class() {
        assert_eq!(
            WORKSPACE_RENAME_ENTRY_CSS_CLASSES,
            [HOST_ENTRY_CSS_CLASS, WORKSPACE_RENAME_ENTRY_CSS_CLASS]
        );
        assert!(BASE_CSS.contains(".limux-ws-rename-entry"));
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
                gdk::Key::Page_Down,
                gdk::ModifierType::CONTROL_MASK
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
            EditableCaptureContext {
                gtk_editable: true,
                ..EditableCaptureContext::default()
            }
        ));
        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFind,
            EditableCapturePolicy::AlwaysCapture,
            EditableCaptureContext {
                gtk_editable: true,
                ..EditableCaptureContext::default()
            }
        ));
        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFind,
            EditableCapturePolicy::BypassInEditable,
            EditableCaptureContext::default()
        ));
    }

    #[test]
    fn shortcut_blocked_by_editable_blocks_dom_editable_browser_content() {
        assert!(shortcut_blocked_by_editable(
            ShortcutCommand::BrowserReload,
            EditableCapturePolicy::BypassInEditable,
            EditableCaptureContext {
                browser_dom_editable: true,
                ..EditableCaptureContext::default()
            }
        ));
    }

    #[test]
    fn browser_find_navigation_shortcuts_are_allowed_while_find_ui_is_active() {
        let context = EditableCaptureContext {
            gtk_editable: true,
            browser_find_active: true,
            ..EditableCaptureContext::default()
        };

        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFindNext,
            EditableCapturePolicy::BypassInEditable,
            context
        ));
        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFindPrevious,
            EditableCapturePolicy::BypassInEditable,
            context
        ));
        assert!(!shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFindHide,
            EditableCapturePolicy::BypassInEditable,
            context
        ));
        assert!(shortcut_blocked_by_editable(
            ShortcutCommand::SurfaceFind,
            EditableCapturePolicy::BypassInEditable,
            context
        ));
    }

    #[test]
    fn browser_find_active_exception_is_limited_to_navigation_shortcuts() {
        assert!(shortcut_allowed_while_browser_find_active(
            ShortcutCommand::SurfaceFindNext
        ));
        assert!(shortcut_allowed_while_browser_find_active(
            ShortcutCommand::SurfaceFindPrevious
        ));
        assert!(shortcut_allowed_while_browser_find_active(
            ShortcutCommand::SurfaceFindHide
        ));
        assert!(!shortcut_allowed_while_browser_find_active(
            ShortcutCommand::SurfaceFind
        ));
    }

    #[test]
    fn workspace_drop_layout_path_prefers_deterministic_startmost_leaf() {
        let layout = LayoutNodeState::Split(SplitState {
            orientation: SplitOrientation::Horizontal,
            ratio: 0.5,
            start: Box::new(LayoutNodeState::Split(SplitState {
                orientation: SplitOrientation::Vertical,
                ratio: 0.5,
                start: Box::new(LayoutNodeState::Pane(PaneState::fallback(Some("/a")))),
                end: Box::new(LayoutNodeState::Pane(PaneState::fallback(Some("/b")))),
            })),
            end: Box::new(LayoutNodeState::Pane(PaneState::fallback(Some("/c")))),
        });

        assert_eq!(workspace_drop_layout_path(&layout), vec![true, true]);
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
            "Browser",
            None,
        );

        assert_eq!(seed.name, "Browser");
        assert_eq!(seed.cwd.as_deref(), Some("/workspace-folder"));
        assert_eq!(seed.folder_path.as_deref(), Some("/workspace-folder"));
    }
}
