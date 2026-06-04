//! PaneWidget: tabbed container with action icons in the tab bar.
//! Layout: [tab1 x] [tab2 x] ... ←spacer→ [terminal] [browser] [split-h] [split-v] [close]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

use gtk::glib;
#[allow(unused_imports)]
use gtk::prelude::*;
use gtk4 as gtk;
#[cfg(feature = "webkit")]
use webkit6::prelude::*;

use crate::app_config::AppConfig;
use crate::keybind_editor;
use crate::layout_state::{PaneState, TabContentState, TabState as SavedTabState};
use limux_control;
use crate::limux_tab_sidecar;
use crate::shortcut_config::{NormalizedShortcut, ResolvedShortcutConfig, ShortcutId};
use crate::terminal::{self, TerminalCallbacks};

fn next_pane_id() -> u32 {
    static COUNTER: AtomicU32 = AtomicU32::new(1);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

type TabDragCallback = dyn Fn(bool);

thread_local! {
    static TAB_DRAGGING: Cell<bool> = const { Cell::new(false) };
    static TAB_DRAG_LISTENERS: RefCell<std::collections::HashMap<usize, Box<TabDragCallback>>> =
        RefCell::new(std::collections::HashMap::new());
    static TAB_DRAG_NEXT_ID: Cell<usize> = const { Cell::new(1) };
    static PANE_REGISTRY: RefCell<std::collections::HashMap<u32, std::rc::Weak<PaneInternals>>> =
        RefCell::new(std::collections::HashMap::new());
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TabDragPayload {
    pane_id: u32,
    tab_id: String,
}

impl TabDragPayload {
    fn new(pane_id: u32, tab_id: impl Into<String>) -> Self {
        Self {
            pane_id,
            tab_id: tab_id.into(),
        }
    }

    fn encode(&self) -> String {
        format!("{}:{}", self.pane_id, self.tab_id)
    }

    fn decode(raw: &str) -> Option<Self> {
        let (pane_id, tab_id) = raw.split_once(':')?;
        if tab_id.is_empty() {
            return None;
        }
        Some(Self::new(pane_id.parse::<u32>().ok()?, tab_id))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentDropZone {
    Center,
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneEmptyReason {
    ClosedLastTab,
    MovedLastTabOut,
}

const HOST_ENTRY_CSS_CLASS: &str = "limux-host-entry";
const TAB_RENAME_ENTRY_CSS_CLASS: &str = "limux-tab-rename-entry";
const TAB_RENAME_ENTRY_CSS_CLASSES: [&str; 2] = [HOST_ENTRY_CSS_CLASS, TAB_RENAME_ENTRY_CSS_CLASS];
const BROWSER_URL_ENTRY_CSS_CLASS: &str = "limux-browser-url-entry";
const BROWSER_URL_ENTRY_CSS_CLASSES: [&str; 2] =
    [HOST_ENTRY_CSS_CLASS, BROWSER_URL_ENTRY_CSS_CLASS];
const BROWSER_SEARCH_ENTRY_CSS_CLASS: &str = "limux-browser-search-entry";
const BROWSER_SEARCH_ENTRY_CSS_CLASSES: [&str; 2] =
    [HOST_ENTRY_CSS_CLASS, BROWSER_SEARCH_ENTRY_CSS_CLASS];
#[cfg(feature = "webkit")]
const BROWSER_WEB_VIEW_CSS_CLASS: &str = "limux-browser-web-view";

/// Floor for split-pane sizing. Split paths refuse to bisect a container
/// that can't fit two children at this size — keeps `gtk::Paned` from
/// allocating zero-sized GL areas that crash ghostty on rebuild
/// (upstream `00d485a`).
pub(crate) const MIN_PANE_WIDTH: i32 = 260;
pub(crate) const MIN_PANE_HEIGHT: i32 = 160;

pub fn is_tab_dragging() -> bool {
    TAB_DRAGGING.with(|value| value.get())
}

pub fn on_tab_drag_change(callback: impl Fn(bool) + 'static) -> usize {
    TAB_DRAG_LISTENERS.with(|listeners| {
        let id = TAB_DRAG_NEXT_ID.with(|next| {
            let id = next.get();
            next.set(id + 1);
            id
        });
        listeners.borrow_mut().insert(id, Box::new(callback));
        id
    })
}

pub fn remove_tab_drag_listener(id: usize) {
    TAB_DRAG_LISTENERS.with(|listeners| {
        listeners.borrow_mut().remove(&id);
    });
}

fn set_tab_dragging(active: bool) {
    TAB_DRAGGING.with(|value| value.set(active));
    TAB_DRAG_LISTENERS.with(|listeners| {
        for callback in listeners.borrow().values() {
            callback(active);
        }
    });
}

fn register_pane(id: u32, internals: &Rc<PaneInternals>) {
    PANE_REGISTRY.with(|registry| {
        registry.borrow_mut().insert(id, Rc::downgrade(internals));
    });
}

fn unregister_pane(id: u32) {
    PANE_REGISTRY.with(|registry| {
        registry.borrow_mut().remove(&id);
    });
}

fn lookup_pane_internals(id: u32) -> Option<Rc<PaneInternals>> {
    PANE_REGISTRY.with(|registry| registry.borrow().get(&id)?.upgrade())
}

pub fn find_pane_widget_by_id(pane_id: u32) -> Option<gtk::Widget> {
    lookup_pane_internals(pane_id).map(|internals| internals.pane_outer.clone().upcast())
}

pub fn set_workspace_dragging_all(active: bool) {
    PANE_REGISTRY.with(|registry| {
        for weak in registry.borrow().values() {
            if let Some(internals) = weak.upgrade() {
                internals.workspace_dragging.set(active);
            }
        }
    });
}

type PaneSplitCallback = dyn Fn(&gtk::Widget, gtk::Orientation);
type PaneWidgetCallback = dyn Fn(&gtk::Widget);
type PaneSignalCallback = dyn Fn();
/// `(source_focused, pane_id, tab_id)` — fired on terminal bell, carries
/// enough identity to route an OS notification back to this exact tab on
/// click. Upstream `f7c9418`.
type PaneBellCallback = dyn Fn(bool, u32, &str);
type PanePathCallback = dyn Fn(&str);
/// `(title, body, source_focused, pane_id, tab_id)` — `source_focused`
/// lets the host suppress OS notifications when the user is already
/// looking at the source surface. Upstream `f7c9418`.
type PaneDesktopNotificationCallback = dyn Fn(&str, &str, bool, u32, &str);
type PaneEmptyCallback = dyn Fn(&gtk::Widget, PaneEmptyReason);
type PaneOpenBrowserHereCallback = dyn Fn(&gtk::Widget);
type PaneShortcutStateCallback = dyn Fn() -> Rc<ResolvedShortcutConfig>;
type PaneShortcutCaptureCallback =
    dyn Fn(ShortcutId, Option<NormalizedShortcut>) -> Result<ResolvedShortcutConfig, String>;
type PaneSplitWithTabCallback = dyn Fn(&gtk::Widget, &gtk::Widget, gtk::Orientation, String, bool);
type PaneConfigCallback = dyn Fn() -> Rc<RefCell<AppConfig>>;
/// Resolve the workspace id that owns a given pane widget. Returns `None`
/// during early pane construction; callers treat `None` as "don't stamp
/// `LIMUX_WORKSPACE_ID`". Upstream `1295d12`.
type PaneWorkspaceLookupCallback = dyn Fn(&gtk::Widget) -> Option<String>;

pub struct PaneCallbacks {
    pub on_split: Box<PaneSplitCallback>,
    pub on_close_pane: Box<PaneWidgetCallback>,
    pub on_bell: Box<PaneBellCallback>,
    pub on_desktop_notification: Box<PaneDesktopNotificationCallback>,
    pub on_open_browser_here: Box<PaneOpenBrowserHereCallback>,
    pub on_open_keybinds: Box<PaneWidgetCallback>,
    pub current_shortcuts: Box<PaneShortcutStateCallback>,
    pub on_capture_shortcut: Rc<PaneShortcutCaptureCallback>,
    pub on_pwd_changed: Box<PanePathCallback>,
    pub on_empty: Box<PaneEmptyCallback>,
    pub on_state_changed: Box<PaneSignalCallback>,
    pub on_split_with_tab: Box<PaneSplitWithTabCallback>,
    pub current_config: Box<PaneConfigCallback>,
    pub workspace_for_pane: Box<PaneWorkspaceLookupCallback>,
}

#[derive(Clone)]
struct TerminalTabState {
    cwd: Rc<RefCell<Option<String>>>,
    handle: terminal::TerminalHandle,
}

#[derive(Clone)]
pub struct TerminalShortcutTarget {
    handle: terminal::TerminalHandle,
}

impl TerminalShortcutTarget {
    pub fn perform_binding_action(&self, action: &str) -> bool {
        self.handle.perform_binding_action(action)
    }

    pub fn paste_clipboard_smart(&self) -> bool {
        self.handle.paste_clipboard_smart()
    }

    pub fn show_find(&self) -> bool {
        self.handle.show_find()
    }

    pub fn find_next(&self) -> bool {
        self.handle.find_next()
    }

    pub fn find_previous(&self) -> bool {
        self.handle.find_previous()
    }

    pub fn hide_find(&self) -> bool {
        self.handle.hide_find()
    }

    pub fn use_selection_for_find(&self) -> bool {
        self.handle.use_selection_for_find()
    }
}

#[derive(Clone)]
struct BrowserTabState {
    uri: Rc<RefCell<Option<String>>>,
    handles: BrowserHandles,
}

#[derive(Clone)]
pub struct BrowserShortcutTarget {
    uri: Rc<RefCell<Option<String>>>,
    handles: BrowserHandles,
}

#[derive(Clone)]
pub enum FocusedShortcutTarget {
    None,
    Terminal(TerminalShortcutTarget),
    Browser(BrowserShortcutTarget),
    Keybinds,
}

#[derive(Clone)]
struct TabContextMenuContext {
    tab_strip: gtk::Box,
    content_stack: gtk::Stack,
    tab_state: Rc<RefCell<TabState>>,
    callbacks: Rc<PaneCallbacks>,
    pane_outer: gtk::Box,
    label: gtk::Label,
    pin_icon: gtk::Label,
}

pub const PANE_CSS: &str = r#"
.limux-pane-header {
    background-color: @window_bg_color;
    color: @window_fg_color;
    border-bottom: 1px solid alpha(@window_fg_color, 0.08);
    min-height: 34px;
    padding: 0 2px;
}
.limux-tab {
    background: none;
    border: none;
    border-radius: 0;
    padding: 5px 5px 5px 12px;
    color: alpha(@window_fg_color, 0.5);
    min-height: 0;
    font-size: 14px;
}
.limux-tab-pinned {
    /* Close button is hidden on pinned tabs, so its visual padding is gone —
       match the left padding on the right to keep the label centered. */
    padding-right: 12px;
}
.limux-tab:hover {
    color: alpha(@window_fg_color, 0.72);
    background: alpha(@window_fg_color, 0.04);
}
.limux-tab-active {
    color: @window_fg_color;
    background: alpha(@window_fg_color, 0.08);
    /* Focus cue: a 2px underline along the bottom edge. inset box-shadow draws
       it inside the box so it adds no height (no layout shift vs inactive tabs).
       Uncolored tabs use the system accent; colored tabs override this with
       their own hue in the per-tab provider (apply_tab_color_visual). */
    box-shadow: inset 0 -2px 0 0 @accent_bg_color;
}
.limux-tab-close {
    background: none;
    border: none;
    border-radius: 0;
    padding: 1px;
    min-height: 0;
    min-width: 0;
    color: alpha(@window_fg_color, 0.28);
    margin-left: 4px;
}
.limux-tab-close:hover {
    color: alpha(@window_fg_color, 0.8);
    background: alpha(@window_fg_color, 0.1);
}
.limux-pane-action {
    background: none;
    border: none;
    border-radius: 4px;
    padding: 4px 5px;
    min-height: 0;
    min-width: 0;
    color: alpha(@window_fg_color, 0.4);
}
.limux-pane-action:hover {
    background: alpha(@window_fg_color, 0.08);
    color: alpha(@window_fg_color, 0.8);
}
.limux-split-icon {
    border: 1px solid alpha(@window_fg_color, 0.4);
    border-radius: 2px;
    min-width: 16px;
    min-height: 12px;
    padding: 0;
}
.limux-split-icon:hover {
    border-color: alpha(@window_fg_color, 0.8);
}
.limux-split-half-v {
    min-width: 6px;
    min-height: 10px;
}
.limux-split-half-h {
    min-width: 14px;
    min-height: 4px;
}
.limux-split-btn {
    background: none;
    border: none;
    border-radius: 4px;
    padding: 4px 5px;
    min-height: 0;
    min-width: 0;
}
.limux-split-btn:hover {
    background: alpha(@window_fg_color, 0.08);
}
.limux-pin-icon {
    font-size: 9px;
    margin-right: 2px;
}
/* Power-style pin icon for tabs that have a saved pin_command. Bigger glyph
 * than the regular 📌, neutral grey when the command isn't running, green
 * when the user has flipped it on (per-tab middle-click or workspace toggle).
 */
.limux-pin-cmd {
    font-size: 12px;
    color: alpha(@window_fg_color, 0.55);
}
.limux-pin-cmd.limux-pin-cmd-active {
    color: #33d17a;
}
.limux-tab-rename-entry {
    padding: 1px 4px;
    min-height: 0;
    font-size: 12px;
}
.limux-browser-url-entry {
    min-height: 0;
    font-size: 12px;
}
.limux-browser-search-entry {
    min-height: 0;
    font-size: 12px;
}
.limux-browser,
.limux-browser-web-view {
    min-width: 0;
    min-height: 0;
}
.limux-tab-drop-indicator {
    background-color: @accent_bg_color;
    min-width: 2px;
    margin: 2px 0;
}
.limux-tab-overlay:drop(active) {
    box-shadow: none;
}
.limux-drop-preview {
    background: alpha(@accent_bg_color, 0.24);
    border: 1px solid alpha(@accent_bg_color, 0.65);
    border-radius: 10px;
}
.limux-drop-preview-center {
    background: alpha(@accent_bg_color, 0.14);
}
"#;

pub fn create_pane(
    callbacks: Rc<PaneCallbacks>,
    shortcuts: Rc<ResolvedShortcutConfig>,
    working_directory: Option<&str>,
    initial_state: Option<&PaneState>,
    skip_default_tab: bool,
) -> gtk::Box {
    let outer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(true)
        .vexpand(true)
        .build();
    outer.set_size_request(MIN_PANE_WIDTH, MIN_PANE_HEIGHT);

    let header = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .build();
    header.add_css_class("limux-pane-header");

    let tab_overlay = gtk::Overlay::new();
    tab_overlay.add_css_class("limux-tab-overlay");
    tab_overlay.set_hexpand(true);

    let tab_strip = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(0)
        .hexpand(true)
        .build();
    tab_overlay.set_child(Some(&tab_strip));

    let drop_indicator = gtk::Box::new(gtk::Orientation::Vertical, 0);
    drop_indicator.add_css_class("limux-tab-drop-indicator");
    drop_indicator.set_halign(gtk::Align::Start);
    drop_indicator.set_valign(gtk::Align::Fill);
    drop_indicator.set_visible(false);
    tab_overlay.add_overlay(&drop_indicator);
    tab_overlay.set_clip_overlay(&drop_indicator, false);

    let content_stack = gtk::Stack::new();
    content_stack.set_transition_type(gtk::StackTransitionType::None);
    content_stack.set_hexpand(true);
    content_stack.set_vexpand(true);

    let content_overlay = gtk::Overlay::new();
    content_overlay.set_hexpand(true);
    content_overlay.set_vexpand(true);
    content_overlay.set_child(Some(&content_stack));

    let content_drop_overlay = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    content_drop_overlay.set_halign(gtk::Align::Start);
    content_drop_overlay.set_valign(gtk::Align::Start);
    content_drop_overlay.set_visible(false);
    content_drop_overlay.set_can_target(false);
    content_overlay.add_overlay(&content_drop_overlay);

    let actions = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(1)
        .build();

    let new_term_btn = icon_button(
        "utilities-terminal-symbolic",
        &pane_action_tooltip(
            &shortcuts,
            "New terminal tab",
            Some(ShortcutId::NewTerminal),
        ),
    );
    let new_browser_btn = icon_button(
        "limux-globe-symbolic",
        &pane_action_tooltip(&shortcuts, "New browser tab", None),
    );
    let split_h_btn = icon_button(
        "limux-split-horizontal-symbolic",
        &pane_action_tooltip(&shortcuts, "Split right", Some(ShortcutId::SplitRight)),
    );
    let split_v_btn = icon_button(
        "limux-split-vertical-symbolic",
        &pane_action_tooltip(&shortcuts, "Split down", Some(ShortcutId::SplitDown)),
    );
    let close_btn = icon_button(
        "window-close-symbolic",
        &pane_action_tooltip(&shortcuts, "Close pane", Some(ShortcutId::CloseFocusedPane)),
    );

    actions.append(&new_term_btn);
    actions.append(&new_browser_btn);
    // Split/close buttons constructed but not appended — keyboard shortcuts reach
    // them; kept on PaneInternals so refresh_shortcut_tooltips stays unconditional.
    let _ = (&split_h_btn, &split_v_btn, &close_btn);

    header.append(&tab_overlay);
    header.append(&actions);

    outer.append(&header);
    outer.append(&content_overlay);

    let ws_wd = Rc::new(RefCell::new(
        working_directory.map(|value| value.to_string()),
    ));
    let tab_state = Rc::new(RefCell::new(TabState {
        tabs: Vec::new(),
        active_tab: None,
    }));
    let workspace_dragging = Rc::new(Cell::new(false));
    let pane_id = next_pane_id();
    let internals = Rc::new(PaneInternals {
        pane_id,
        tab_state: tab_state.clone(),
        tab_strip: tab_strip.clone(),
        content_stack: content_stack.clone(),
        drop_indicator: drop_indicator.clone(),
        content_drop_overlay: content_drop_overlay.clone(),
        pane_outer: outer.clone(),
        callbacks: callbacks.clone(),
        working_directory: ws_wd.clone(),
        workspace_dragging: workspace_dragging.clone(),
        new_terminal_button: new_term_btn.clone(),
        split_right_button: split_h_btn.clone(),
        split_down_button: split_v_btn.clone(),
        close_pane_button: close_btn.clone(),
    });

    if let Some(saved_state) = initial_state {
        restore_tabs_from_state(&internals, working_directory, saved_state);
    } else if !skip_default_tab {
        add_terminal_tab_inner(&internals, working_directory, None);
    }

    {
        let internals = internals.clone();
        let wd = ws_wd.clone();
        new_term_btn.connect_clicked(move |_| {
            let dir = wd.borrow().clone();
            add_terminal_tab_inner(&internals, dir.as_deref(), None);
        });
    }
    {
        let internals = internals.clone();
        new_browser_btn.connect_clicked(move |_| {
            add_browser_tab_inner(&internals, None);
        });
    }
    {
        let pw = outer.clone();
        let cb = callbacks.clone();
        split_h_btn.connect_clicked(move |_| {
            (cb.on_split)(&pw.clone().upcast(), gtk::Orientation::Horizontal);
        });
    }
    {
        let pw = outer.clone();
        let cb = callbacks.clone();
        split_v_btn.connect_clicked(move |_| {
            (cb.on_split)(&pw.clone().upcast(), gtk::Orientation::Vertical);
        });
    }
    {
        let pw = outer.clone();
        let cb = callbacks.clone();
        close_btn.connect_clicked(move |_| {
            (cb.on_close_pane)(&pw.clone().upcast());
        });
    }

    install_tab_strip_drop_target(&tab_overlay, &internals);
    install_content_drop_target(&internals);

    register_pane(pane_id, &internals);
    unsafe {
        outer.set_data("limux-pane-internals", internals);
    }
    outer.connect_destroy(move |_| {
        unregister_pane(pane_id);
    });

    outer
}

pub fn cycle_tab_in_pane(pane_widget: &gtk::Widget, delta: i32) {
    let outer = pane_widget.downcast_ref::<gtk::Box>();
    let outer = match outer {
        Some(o) => o,
        None => return,
    };
    let internals: Rc<PaneInternals> = unsafe {
        match outer.data::<Rc<PaneInternals>>("limux-pane-internals") {
            Some(ptr) => ptr.as_ref().clone(),
            None => return,
        }
    };

    let ts = internals.tab_state.borrow();
    let len = ts.tabs.len();
    if len <= 1 {
        return;
    }

    let active_idx = ts
        .active_tab
        .as_ref()
        .and_then(|id| ts.tabs.iter().position(|e| e.id == *id))
        .unwrap_or(0);

    let new_idx = (active_idx as i32 + delta).rem_euclid(len as i32) as usize;
    let new_id = ts.tabs[new_idx].id.clone();
    drop(ts);

    activate_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        &new_id,
    );
    (internals.callbacks.on_state_changed)();
}

/// Force every terminal under `root` to redraw with its current allocation.
/// Used after split-tree rebuilds: GTK4's GLArea can lose its size/scale
/// across reparenting, so without this nudge the ghostty surface paints
/// at the old size until the next user keystroke (upstream `00d485a`).
pub fn refresh_terminal_displays_in_root(root: &gtk::Widget) {
    walk_panes(root, &mut |internals| {
        for entry in &internals.tab_state.borrow().tabs {
            if let TabKind::Terminal { state } = &entry.kind {
                state.handle.refresh_display();
            }
        }
        true
    });
}

/// Switch the pane's content stack to `tab_id` if it exists, returning
/// `true` on success. Used when an OS notification's click routes back
/// here. Upstream `f7c9418`.
pub fn activate_tab_in_pane(pane_widget: &gtk::Widget, tab_id: &str) -> bool {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return false;
    };
    let has_tab = internals
        .tab_state
        .borrow()
        .tabs
        .iter()
        .any(|entry| entry.id == tab_id);
    if !has_tab {
        return false;
    }
    activate_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        tab_id,
    );
    true
}

pub fn focus_active_tab_in_pane(pane_widget: &gtk::Widget) -> bool {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return false;
    };

    let target_tab_id = {
        let tab_state = internals.tab_state.borrow();
        tab_state
            .active_tab
            .clone()
            .or_else(|| tab_state.tabs.first().map(|entry| entry.id.clone()))
    };

    let Some(tab_id) = target_tab_id else {
        return false;
    };

    activate_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        &tab_id,
    );
    true
}

fn normalize_surface_hint(raw: &str) -> &str {
    raw.trim()
        .strip_prefix("surface:")
        .unwrap_or_else(|| raw.trim())
}

pub fn terminal_handle_for_surface(
    pane_widget: &gtk::Widget,
    surface_hint: Option<&str>,
) -> Option<(String, terminal::TerminalHandle)> {
    let internals = find_pane_internals(pane_widget)?;
    let tab_state = internals.tab_state.borrow();
    let requested = surface_hint
        .map(normalize_surface_hint)
        .filter(|value| !value.is_empty());
    let active_tab = tab_state.active_tab.as_deref();
    let mut fallback = None;

    for entry in &tab_state.tabs {
        let TabKind::Terminal { state } = &entry.kind else {
            continue;
        };

        if requested == Some(entry.id.as_str()) {
            return Some((entry.id.clone(), state.handle.clone()));
        }

        if active_tab == Some(entry.id.as_str()) {
            return Some((entry.id.clone(), state.handle.clone()));
        }

        if fallback.is_none() {
            fallback = Some((entry.id.clone(), state.handle.clone()));
        }
    }

    fallback
}

#[derive(Clone)]
enum TabKind {
    Terminal { state: TerminalTabState },
    Browser { state: BrowserTabState },
    Keybinds,
}

enum TabFocusTarget {
    Terminal(terminal::TerminalHandle),
    Browser(BrowserHandles),
    Widget(gtk::Widget),
}

impl TabFocusTarget {
    fn from_entry(entry: &TabEntry) -> Self {
        match &entry.kind {
            TabKind::Terminal { state } => Self::Terminal(state.handle.clone()),
            TabKind::Browser { state } => Self::Browser(state.handles.clone()),
            TabKind::Keybinds => Self::Widget(entry.content.clone()),
        }
    }

    fn focus(self) {
        match self {
            Self::Terminal(handle) => {
                handle.focus_surface();
            }
            Self::Browser(handles) => {
                handles.focus_content();
            }
            Self::Widget(widget) => {
                if widget.is_focus() || widget.can_focus() {
                    widget.grab_focus();
                } else {
                    widget.child_focus(gtk::DirectionType::TabForward);
                }
            }
        }
    }
}

struct TabEntry {
    id: String,
    tab_button: gtk::Box,
    title_label: gtk::Label,
    content: gtk::Widget,
    custom_name: Option<String>,
    pinned: bool,
    pin_command: Option<String>,
    /// Transient (not persisted): user has Run the pin_command. Reset on every
    /// limux start; we don't track the actual process.
    command_active: bool,
    custom_color: Option<String>,
    /// Lazily created on first color set so empty providers aren't wasted.
    color_provider: Option<gtk::CssProvider>,
    /// Workspace ON toggle skips tabs with this false; OFF stops every pinned-command tab regardless.
    start_by_default: bool,
    kind: TabKind,
}

struct TabState {
    tabs: Vec<TabEntry>,
    active_tab: Option<String>,
}

pub struct PaneInternals {
    pane_id: u32,
    tab_state: Rc<std::cell::RefCell<TabState>>,
    tab_strip: gtk::Box,
    content_stack: gtk::Stack,
    drop_indicator: gtk::Box,
    content_drop_overlay: gtk::Box,
    pane_outer: gtk::Box,
    callbacks: Rc<PaneCallbacks>,
    working_directory: Rc<std::cell::RefCell<Option<String>>>,
    workspace_dragging: Rc<Cell<bool>>,
    new_terminal_button: gtk::Button,
    split_right_button: gtk::Button,
    split_down_button: gtk::Button,
    close_pane_button: gtk::Button,
}

impl TabState {
    fn find_tab_mut(&mut self, id: &str) -> Option<&mut TabEntry> {
        self.tabs.iter_mut().find(|e| e.id == id)
    }
}

fn next_tab_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn icon_button(icon_name: &str, tooltip: &str) -> gtk::Button {
    let btn = gtk::Button::builder()
        .icon_name(icon_name)
        .tooltip_text(tooltip)
        .has_frame(false)
        .build();
    btn.add_css_class("limux-pane-action");
    btn
}

fn pane_action_tooltip(
    shortcuts: &ResolvedShortcutConfig,
    base: &str,
    shortcut_id: Option<ShortcutId>,
) -> String {
    shortcut_id
        .map(|id| shortcuts.tooltip_text(id, base))
        .unwrap_or_else(|| base.to_string())
}

#[allow(dead_code)]
fn split_icon_button(orientation: gtk::Orientation, tooltip: &str) -> gtk::Button {
    let icon = gtk::Box::new(orientation, 1);
    icon.add_css_class("limux-split-icon");

    let (class_name, count) = match orientation {
        gtk::Orientation::Horizontal => ("limux-split-half-v", 2),
        _ => ("limux-split-half-h", 2),
    };

    for _ in 0..count {
        let half = gtk::Box::new(gtk::Orientation::Vertical, 0);
        half.add_css_class(class_name);
        icon.append(&half);
    }

    let btn = gtk::Button::builder()
        .child(&icon)
        .tooltip_text(tooltip)
        .has_frame(false)
        .build();
    btn.add_css_class("limux-split-btn");
    btn
}

struct TerminalTabOptions<'a> {
    id: Option<&'a str>,
    custom_name: Option<&'a str>,
    pinned: bool,
    cwd: Option<&'a str>,
    /// Transient one-shot command for this surface (sidecar resume or pinned-cmd run).
    command: Option<String>,
    /// Persistent pinned command, round-trips through session.json.
    pin_command: Option<String>,
    /// Last OSC title seen at save time — seeds the label so unvisited tabs show real names.
    last_title: Option<&'a str>,
    custom_color: Option<&'a str>,
    start_by_default: bool,
}

struct BrowserTabOptions<'a> {
    id: Option<&'a str>,
    custom_name: Option<&'a str>,
    pinned: bool,
    uri: Option<&'a str>,
    custom_color: Option<&'a str>,
    start_by_default: bool,
}

struct KeybindsTabOptions<'a> {
    id: Option<&'a str>,
    custom_name: Option<&'a str>,
    pinned: bool,
    custom_color: Option<&'a str>,
    start_by_default: bool,
}

struct KeybindsTabInput<'a> {
    shortcuts: Rc<ResolvedShortcutConfig>,
    on_capture: Rc<PaneShortcutCaptureCallback>,
    options: Option<KeybindsTabOptions<'a>>,
}

fn restore_tabs_from_state(
    internals: &Rc<PaneInternals>,
    working_directory: Option<&str>,
    saved_state: &PaneState,
) {
    if saved_state.tabs.is_empty() {
        add_terminal_tab_inner(internals, working_directory, None);
        return;
    }

    for saved_tab in &saved_state.tabs {
        match &saved_tab.content {
            TabContentState::Terminal { cwd } => {
                // pin_command is preserved but NOT auto-run — user starts via Right-click Run or workspace toggle.
                let pin_command = if saved_tab.pinned {
                    saved_tab.pin_command.clone()
                } else {
                    None
                };
                // Sidecar resume skipped when a pin_command is set — user wants manual control.
                let resume = if pin_command.is_none() {
                    limux_tab_sidecar::lookup_resume(saved_tab.id.as_str())
                } else {
                    None
                };
                let effective_cwd = resume
                    .as_ref()
                    .map(|r| r.cwd.clone())
                    .or_else(|| cwd.clone())
                    .or_else(|| working_directory.map(|s| s.to_string()));
                let surface_command = resume.map(|r| r.command);
                add_terminal_tab_inner(
                    internals,
                    effective_cwd.as_deref(),
                    Some(TerminalTabOptions {
                        id: Some(saved_tab.id.as_str()),
                        custom_name: saved_tab.custom_name.as_deref(),
                        pinned: saved_tab.pinned,
                        cwd: effective_cwd.as_deref(),
                        command: surface_command,
                        pin_command,
                        last_title: saved_tab.last_title.as_deref(),
                        custom_color: saved_tab.custom_color.as_deref(),
                        start_by_default: saved_tab.start_by_default,
                    }),
                )
            }
            TabContentState::Browser { uri } => add_browser_tab_inner(
                internals,
                Some(BrowserTabOptions {
                    id: Some(saved_tab.id.as_str()),
                    custom_name: saved_tab.custom_name.as_deref(),
                    pinned: saved_tab.pinned,
                    uri: uri.as_deref(),
                    custom_color: saved_tab.custom_color.as_deref(),
                    start_by_default: saved_tab.start_by_default,
                }),
            ),
            TabContentState::Keybinds {} => add_keybind_editor_tab_inner(
                internals,
                KeybindsTabInput {
                    shortcuts: (internals.callbacks.current_shortcuts)(),
                    on_capture: internals.callbacks.on_capture_shortcut.clone(),
                    options: Some(KeybindsTabOptions {
                        id: Some(saved_tab.id.as_str()),
                        custom_name: saved_tab.custom_name.as_deref(),
                        pinned: saved_tab.pinned,
                        custom_color: saved_tab.custom_color.as_deref(),
                        start_by_default: saved_tab.start_by_default,
                    }),
                },
            ),
            TabContentState::Settings {} => {}
        }
    }

    if internals.tab_state.borrow().tabs.is_empty() {
        add_terminal_tab_inner(internals, working_directory, None);
    }

    let active_tab_id = saved_state
        .active_tab_id
        .as_deref()
        .filter(|candidate| {
            internals
                .tab_state
                .borrow()
                .tabs
                .iter()
                .any(|tab| tab.id == *candidate)
        })
        .map(|value| value.to_string())
        .or_else(|| {
            internals
                .tab_state
                .borrow()
                .tabs
                .first()
                .map(|tab| tab.id.clone())
        });

    if let Some(active_tab_id) = active_tab_id {
        activate_tab(
            &internals.tab_strip,
            &internals.content_stack,
            &internals.tab_state,
            &active_tab_id,
        );
    }
}

fn make_terminal_callbacks(
    internals: &Rc<PaneInternals>,
    tab_id: &str,
    title_label: &gtk::Label,
    term_cwd: &Rc<RefCell<Option<String>>>,
) -> TerminalCallbacks {
    let tid_for_title = tab_id.to_string();
    let tid_for_title_sidecar = tab_id.to_string();
    let title_label = title_label.clone();
    let state_for_title = internals.tab_state.clone();
    let callbacks_for_title = internals.callbacks.clone();
    let callbacks_for_bell = internals.callbacks.clone();
    let callbacks_for_pwd = internals.callbacks.clone();
    let callbacks_for_close = internals.callbacks.clone();
    let callbacks_for_browser_here = internals.callbacks.clone();
    let callbacks_for_split_right = internals.callbacks.clone();
    let callbacks_for_split_down = internals.callbacks.clone();
    let callbacks_for_keybinds = internals.callbacks.clone();
    let tab_strip = internals.tab_strip.clone();
    let content_stack = internals.content_stack.clone();
    let tab_state = internals.tab_state.clone();
    let pane_outer = internals.pane_outer.clone();
    let term_cwd_for_pwd = term_cwd.clone();
    let tid_for_close = tab_id.to_string();
    let tid_for_notification = tab_id.to_string();
    let pane_id = internals.pane_id;
    let tab_state_for_cmd_finished = internals.tab_state.clone();
    let tid_for_cmd_finished = tab_id.to_string();
    let tab_state_for_user_enter = internals.tab_state.clone();
    let tid_for_user_enter = tab_id.to_string();
    // Settle-throttle for title persistence. A busy Codex tab retitles every
    // frame (live ASCII spinner); the tab-strip label follows that live (cheap
    // in-place set_label), but persisting to the sidecar + poking the sidebar to
    // rebuild its rows must NOT run per frame — that churn tore down sidebar rows
    // under the cursor (hover flicker, dropped clicks) and restarted the
    // working-dot animation. We re-arm this timer on every change so the
    // persist + refresh fires only once the title has been stable for the settle
    // window — i.e. once when the turn ends, not once per frame.
    let title_persist_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let title_pending: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    TerminalCallbacks {
        on_title_changed: Box::new(move |title: &str| {
            /// Title must hold steady this long before it reaches the sidecar /
            /// sidebar. A Codex spinner cycles faster than this, so it never
            /// settles mid-turn and the sidebar stays quiet until the turn ends.
            const TITLE_SETTLE: std::time::Duration = std::time::Duration::from_millis(600);
            let has_custom = state_for_title
                .borrow()
                .tabs
                .iter()
                .any(|entry| entry.id == tid_for_title && entry.custom_name.is_some());
            if has_custom || title.is_empty() {
                return;
            }
            let display = if title.len() > 22 {
                format!("{}…", &title[..21])
            } else {
                title.to_string()
            };
            if title_label.label().as_str() == display {
                // Skip no-op state-changed ping to avoid spamming request_session_save.
                return;
            }
            // Tab-strip label tracks the title live — in place, no rebuild.
            title_label.set_label(&display);
            // Everything below (sidecar write + sidebar rebuild) is deferred to
            // the settle timer so a per-frame spinner doesn't churn the sidebar.
            *title_pending.borrow_mut() = Some(display);
            if let Some(source) = title_persist_timer.borrow_mut().take() {
                source.remove();
            }
            let timer_slot = title_persist_timer.clone();
            let pending = title_pending.clone();
            let tid = tid_for_title_sidecar.clone();
            let callbacks = callbacks_for_title.clone();
            let source = glib::timeout_add_local_once(TITLE_SETTLE, move || {
                // Clear our own slot first so the next change doesn't try to
                // remove an already-fired source.
                *timer_slot.borrow_mut() = None;
                let Some(display) = pending.borrow_mut().take() else {
                    return;
                };
                // Persist into the sidecar (if one exists for this tab) so the
                // Recent Sessions row keeps this title after the tab is closed.
                crate::limux_tab_sidecar::write_last_title(&tid, &display);
                // Poke window layer so sidebar session-row titles re-render.
                (callbacks.on_state_changed)();
            });
            *title_persist_timer.borrow_mut() = Some(source);
        }),
        on_pwd_changed: Box::new(move |pwd: &str| {
            *term_cwd_for_pwd.borrow_mut() = Some(pwd.to_string());
            (callbacks_for_pwd.on_pwd_changed)(pwd);
            (callbacks_for_pwd.on_state_changed)();
        }),
        on_desktop_notification: Box::new({
            let callbacks = internals.callbacks.clone();
            let tab_id = tid_for_notification.clone();
            move |title: &str, body: &str, source_focused: bool| {
                (callbacks.on_desktop_notification)(
                    title,
                    body,
                    source_focused,
                    pane_id,
                    &tab_id,
                );
            }
        }),
        on_bell: Box::new({
            let tab_id = tid_for_notification.clone();
            move |source_focused: bool| {
                (callbacks_for_bell.on_bell)(source_focused, pane_id, &tab_id);
            }
        }),
        on_close: Box::new(move || {
            let tab_strip = tab_strip.clone();
            let content_stack = content_stack.clone();
            let tab_state = tab_state.clone();
            let callbacks = callbacks_for_close.clone();
            let pane_outer = pane_outer.clone();
            let tab_id = tid_for_close.clone();
            glib::idle_add_local_once(move || {
                remove_tab(
                    &tab_strip,
                    &content_stack,
                    &tab_state,
                    &tab_id,
                    &callbacks,
                    &pane_outer,
                    PaneEmptyReason::ClosedLastTab,
                );
            });
        }),
        on_command_finished: Box::new(move || {
            // No-op for tabs without pin_command (helper checks).
            let tab_state = tab_state_for_cmd_finished.clone();
            let tab_id = tid_for_cmd_finished.clone();
            glib::idle_add_local_once(move || {
                clear_tab_command_active_visual(&tab_state, &tab_id);
            });
        }),
        on_user_enter: Box::new(move || {
            // Optimistic ON: plain Enter in a pin-command tab flips icon green.
            let tab_state = tab_state_for_user_enter.clone();
            let tab_id = tid_for_user_enter.clone();
            glib::idle_add_local_once(move || {
                set_tab_command_active_visual(&tab_state, &tab_id);
            });
        }),
        on_open_browser_here: Box::new({
            let pane_outer = internals.pane_outer.clone();
            move || {
                let pane_widget: gtk::Widget = pane_outer.clone().upcast();
                (callbacks_for_browser_here.on_open_browser_here)(&pane_widget);
            }
        }),
        on_split_right: Box::new({
            let pane_outer = internals.pane_outer.clone();
            move || {
                let pane_widget: gtk::Widget = pane_outer.clone().upcast();
                (callbacks_for_split_right.on_split)(&pane_widget, gtk::Orientation::Horizontal);
            }
        }),
        on_split_down: Box::new({
            let pane_outer = internals.pane_outer.clone();
            move || {
                let pane_widget: gtk::Widget = pane_outer.clone().upcast();
                (callbacks_for_split_down.on_split)(&pane_widget, gtk::Orientation::Vertical);
            }
        }),
        on_open_keybinds: Box::new({
            let pane_outer = internals.pane_outer.clone();
            move |_anchor| {
                let pane_widget: gtk::Widget = pane_outer.clone().upcast();
                (callbacks_for_keybinds.on_open_keybinds)(&pane_widget);
            }
        }),
    }
}

// Refresh callbacks for per-tab session bars (the bottom strip on agent
// tabs). Keyed by tab id. Invoked on sidecar dir changes (from window.rs)
// and on the relative-time tick.
thread_local! {
    static SESSION_BAR_REFRESHERS: RefCell<std::collections::HashMap<String, Rc<dyn Fn()>>> =
        RefCell::new(std::collections::HashMap::new());
}

/// Re-read every visible session bar's sidecar. Called from the sidecar dir
/// `gio::FileMonitor` so the bar updates as the agent submits / finishes
/// turns without requiring user interaction.
pub fn refresh_all_session_bars() {
    let cbs: Vec<Rc<dyn Fn()>> = SESSION_BAR_REFRESHERS
        .with(|m| m.borrow().values().cloned().collect());
    for cb in cbs {
        cb();
    }
}

fn register_session_bar(tab_id: &str, refresh: Rc<dyn Fn()>) {
    SESSION_BAR_REFRESHERS.with(|m| {
        m.borrow_mut().insert(tab_id.to_string(), refresh);
    });
}

fn unregister_session_bar(tab_id: &str) {
    SESSION_BAR_REFRESHERS.with(|m| {
        m.borrow_mut().remove(tab_id);
    });
    GIT_DIFFSTATS.with(|m| {
        m.borrow_mut().remove(tab_id);
    });
}

// Live tab-strip title labels keyed by tab id. The label text is kept current
// for every tab by the OSC title callback (`on_title_changed`), which runs off
// the global 120 Hz `ghostty_app_tick` — so this is the single source of truth
// for a tab's *current* title (agent spinner included), independent of focus.
// The sidebar's pulse driver reads it per frame to animate working session rows
// in place, without the throttled sidebar rebuild that `on_title_changed` defers.
thread_local! {
    static TAB_TITLE_LABELS: RefCell<std::collections::HashMap<String, glib::WeakRef<gtk::Label>>> =
        RefCell::new(std::collections::HashMap::new());
}

fn register_tab_title_label(tab_id: &str, label: &gtk::Label) {
    TAB_TITLE_LABELS.with(|m| {
        m.borrow_mut().insert(tab_id.to_string(), label.downgrade());
    });
}

fn unregister_tab_title_label(tab_id: &str) {
    TAB_TITLE_LABELS.with(|m| {
        m.borrow_mut().remove(tab_id);
    });
}

/// The tab's current tab-strip title, or `None` if the tab is gone. Reads the
/// live label text (same value the tab strip shows), so callers see the agent's
/// in-progress title without walking the pane widget tree.
pub fn live_tab_title(tab_id: &str) -> Option<String> {
    TAB_TITLE_LABELS.with(|m| {
        m.borrow()
            .get(tab_id)
            .and_then(|weak| weak.upgrade())
            .map(|label| label.label().to_string())
    })
}

/// Re-run a single tab's session-bar refresh closure (no-op if the tab is
/// gone). Used to repaint the bar when an async git diff completes.
fn refresh_session_bar(tab_id: &str) {
    if let Some(cb) = SESSION_BAR_REFRESHERS.with(|m| m.borrow().get(tab_id).cloned()) {
        cb();
    }
}

/// Cached git diff stats per tab, computed off the main thread. The 1 s
/// session-bar tick reads `text` directly (no git); a fresh compute is kicked
/// only by `maybe_refresh_git_diffstat` under tight gates.
struct GitDiffEntry {
    /// Formatted segment as red/green Pango markup (green `+N`, red `-N`), or
    /// `None` for a clean tree / no commits / not-yet-computed.
    text: Option<String>,
    /// Current branch name (or short SHA when detached); `None` outside a repo
    /// or before the first compute.
    branch: Option<String>,
    /// Did the last compute find a git work tree? Non-repos aren't polled.
    repo: bool,
    /// cwd the cached value was computed for — a change forces a recompute.
    cwd: String,
    last_run: std::time::Instant,
    in_flight: bool,
}

thread_local! {
    static GIT_DIFFSTATS: RefCell<std::collections::HashMap<String, GitDiffEntry>> =
        RefCell::new(std::collections::HashMap::new());
}

fn git_diffstat_text(tab_id: &str) -> Option<String> {
    GIT_DIFFSTATS.with(|m| m.borrow().get(tab_id).and_then(|e| e.text.clone()))
}

fn git_branch_text(tab_id: &str) -> Option<String> {
    GIT_DIFFSTATS.with(|m| m.borrow().get(tab_id).and_then(|e| e.branch.clone()))
}

/// Decide whether to recompute this tab's git diff stats and, if so, run git on
/// a background thread and post the result back to the main context. Cheap and
/// quiet by construction:
/// - skips entirely unless the bar is mapped (visible active tab),
/// - polls a repo at most once per `GIT_POLL`,
/// - never re-polls a non-repo cwd (only a cwd change re-triggers it),
/// - the git process runs off-thread so this never blocks the UI.
fn maybe_refresh_git_diffstat(tab_id: &str, cwd: Option<&str>, visible: bool) {
    /// Minimum gap between git invocations for one tab. Unstaged edits can't be
    /// detected without polling, so this is the cost ceiling: one backgrounded
    /// `git diff` every few seconds for the focused tab only.
    const GIT_POLL: std::time::Duration = std::time::Duration::from_secs(4);
    if !visible {
        return;
    }
    let Some(cwd) = cwd else {
        return;
    };
    let now = std::time::Instant::now();
    let should = GIT_DIFFSTATS.with(|m| match m.borrow().get(tab_id) {
        None => true,
        Some(e) if e.in_flight => false,
        Some(e) if e.cwd != cwd => true, // cd'd elsewhere → recompute now
        Some(e) if e.repo && now.duration_since(e.last_run) >= GIT_POLL => true,
        _ => false, // clean throttle window, or known non-repo → leave it
    });
    if !should {
        return;
    }
    GIT_DIFFSTATS.with(|m| {
        let mut map = m.borrow_mut();
        let entry = map.entry(tab_id.to_string()).or_insert_with(|| GitDiffEntry {
            text: None,
            branch: None,
            repo: true,
            cwd: cwd.to_string(),
            last_run: now,
            in_flight: false,
        });
        entry.in_flight = true;
        entry.last_run = now;
        entry.cwd = cwd.to_string();
    });

    let tab_id_owned = tab_id.to_string();
    let cwd_owned = cwd.to_string();
    let context = glib::MainContext::default();
    let spawned = std::thread::Builder::new()
        .name("limux-gitstat".into())
        .spawn(move || {
            let (repo, text, branch) = compute_git_diffstat(&cwd_owned);
            context.invoke(move || {
                GIT_DIFFSTATS.with(|m| {
                    if let Some(e) = m.borrow_mut().get_mut(&tab_id_owned) {
                        e.in_flight = false;
                        e.repo = repo;
                        e.text = text;
                        e.branch = branch;
                    }
                });
                refresh_session_bar(&tab_id_owned);
            });
        });
    if spawned.is_err() {
        // Couldn't spawn — clear the flag so we retry next tick instead of
        // wedging this tab's stats in a permanent in-flight state.
        GIT_DIFFSTATS.with(|m| {
            if let Some(e) = m.borrow_mut().get_mut(tab_id) {
                e.in_flight = false;
            }
        });
    }
}

/// Runs on a worker thread. Returns `(is_repo, formatted_stats, branch)`. The
/// stats are the total uncommitted change vs HEAD (staged + unstaged tracked
/// files); untracked files aren't counted, matching `git diff`. `branch` is the
/// current branch name, or a short SHA when HEAD is detached.
fn compute_git_diffstat(cwd: &str) -> (bool, Option<String>, Option<String>) {
    // Detect the repo explicitly: outside a work tree `git diff` falls back to
    // --no-index and emits a locale-dependent usage error (not a clean
    // "not a git repository" string), so parsing diff's stderr is unreliable.
    // rev-parse --is-inside-work-tree is the canonical, locale-independent test.
    let is_repo = std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success() && o.stdout.starts_with(b"true"))
        .unwrap_or(false);
    if !is_repo {
        return (false, None, None);
    }
    let branch = compute_git_branch(cwd);
    // --no-optional-locks: never take the index lock, so polling can't race a
    // real git command in that worktree.
    let output = std::process::Command::new("git")
        .args(["--no-optional-locks", "-C", cwd, "diff", "--shortstat", "HEAD"])
        .output();
    match output {
        Ok(o) if o.status.success() => (
            true,
            format_shortstat(&String::from_utf8_lossy(&o.stdout)),
            branch,
        ),
        // In a repo but diff failed (e.g. unborn HEAD, no commits yet) — still a
        // repo (so polling continues), just no stats to show.
        _ => (true, None, branch),
    }
}

/// Current branch name for `cwd`, or a short SHA when HEAD is detached. `None`
/// only on outright git failure (e.g. unborn HEAD with no commits).
fn compute_git_branch(cwd: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if name.is_empty() {
        return None;
    }
    if name != "HEAD" {
        return Some(name); // on a branch
    }
    // Detached HEAD — show the short commit instead of the literal "HEAD".
    let sha = std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    if !sha.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&sha.stdout).trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(format!("@{sha}"))
    }
}

/// Parse `git diff --shortstat` output — e.g.
/// " 3 files changed, 120 insertions(+), 45 deletions(-)" — into colored Pango
/// markup: a green `+120` and a red `-45`. `None` when there are no insertions
/// or deletions (clean tree). The result is fed straight to `Label::set_markup`.
fn format_shortstat(s: &str) -> Option<String> {
    /// Insertions green, deletions red — saturated mid-bright hues (not pastel,
    /// not dark) for strong contrast against the dark bar. Forced opaque
    /// (alpha="100%") so the dim bar text color's 0.55 alpha doesn't wash them
    /// out, and at the bar's normal size to match the rest of the status.
    const ADD_COLOR: &str = "#1ed760";
    const DEL_COLOR: &str = "#ff4040";
    let mut ins: u64 = 0;
    let mut del: u64 = 0;
    for part in s.split(',') {
        let p = part.trim();
        if let Some(n) = p
            .strip_suffix(" insertions(+)")
            .or_else(|| p.strip_suffix(" insertion(+)"))
        {
            ins = n.trim().parse().unwrap_or(0);
        } else if let Some(n) = p
            .strip_suffix(" deletions(-)")
            .or_else(|| p.strip_suffix(" deletion(-)"))
        {
            del = n.trim().parse().unwrap_or(0);
        }
    }
    if ins == 0 && del == 0 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    if ins > 0 {
        parts.push(format!(
            "<span foreground=\"{ADD_COLOR}\" alpha=\"90%\">+{ins}</span>"
        ));
    }
    if del > 0 {
        parts.push(format!(
            "<span foreground=\"{DEL_COLOR}\" alpha=\"90%\">-{del}</span>"
        ));
    }
    Some(parts.join(" "))
}

/// Locate the IDE binary: PATH first, then `~/dev/tools/idea-*/bin/idea`
/// (so version bumps under that dir keep working without config). None if
/// no candidate exists — the "Open in IDE" button is a no-op in that case.
fn find_idea_binary() -> Option<std::path::PathBuf> {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if dir.is_empty() {
                continue;
            }
            let candidate = std::path::Path::new(dir).join("idea");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let home = dirs::home_dir()?;
    let tools = home.join("dev/tools");
    let entries = std::fs::read_dir(&tools).ok()?;
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("idea-") {
            continue;
        }
        let bin = entry.path().join("bin/idea");
        if bin.is_file() {
            candidates.push(bin);
        }
    }
    // Pick lexicographically largest — version strings sort by latest.
    candidates.sort();
    candidates.pop()
}

fn launch_idea_at(cwd: &str) {
    let Some(idea) = find_idea_binary() else {
        eprintln!("limux: 'idea' not found in PATH or ~/dev/tools/idea-*/bin/idea");
        return;
    };
    let _ = std::process::Command::new(idea)
        .arg(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Open `cwd` in the desktop file manager. Prefers Dolphin (KDE); falls back to
/// `xdg-open` so it still works if Dolphin isn't installed.
fn open_in_file_manager(cwd: &str) {
    let spawn = |cmd: &str, arg: &str| {
        std::process::Command::new(cmd)
            .arg(arg)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    };
    if spawn("dolphin", cwd).is_ok() {
        return;
    }
    if let Err(e) = spawn("xdg-open", cwd) {
        eprintln!("limux: failed to open file manager for {cwd}: {e}");
    }
}

/// "512 B" / "8.3 KB" / "1.2 MB". Binary units (1024). Sub-KB stays exact;
/// KB/MB show one decimal so a growing transcript visibly ticks.
fn humanize_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{:.1} MB", b / MB)
    }
}

/// "5m ago" / "2h ago" / "3d ago". Sub-minute resolution stays as seconds so
/// fresh prompts visibly tick; older entries collapse to coarser units.
fn humanize_relative(past: std::time::SystemTime) -> String {
    let now = std::time::SystemTime::now();
    let secs = now
        .duration_since(past)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if secs < 5 {
        "just now".to_string()
    } else if secs < 60 {
        format!("{}s ago", secs)
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

/// Abbreviate an absolute cwd for the session bar: the home directory becomes
/// `~` (e.g. `/home/serg/dev/limux` → `~/dev/limux`). Non-home paths pass
/// through unchanged. The label middle-ellipsizes, so long paths still keep
/// their leaf directory visible.
fn abbreviate_cwd(cwd: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let home = home.to_string_lossy();
        if cwd == home {
            return "~".to_string();
        }
        if let Some(rest) = cwd.strip_prefix(home.as_ref()) {
            if rest.starts_with('/') {
                return format!("~{rest}");
            }
        }
    }
    cwd.to_string()
}

/// Open (or close, if already open) an embedded `delta` diff viewer to the
/// right of an agent terminal, inside the same tab. Triggered by clicking the
/// branch / +/- diff-stats in the session bar. Transient — never persisted, so
/// a restored tab always comes back as just the agent terminal.
fn toggle_delta_split(
    split_paned: &gtk::Paned,
    term_cwd: &Rc<RefCell<Option<String>>>,
    delta_slot: &Rc<RefCell<Option<gtk::Widget>>>,
    hover_focus: &Rc<dyn Fn() -> bool>,
    saved_font_size: Option<f32>,
    agent_handle: &terminal::TerminalHandle,
) {
    // Already open → toggle closed.
    if delta_slot.borrow().is_some() {
        close_delta_split(split_paned, delta_slot, agent_handle);
        return;
    }
    let Some(cwd) = term_cwd.borrow().clone() else {
        return;
    };
    // diffnav: a read-only, GitHub-style diff pager — a changed-file tree on the
    // left, the diff on the right, and nothing else. It renders through `delta`
    // so it inherits the Catppuccin theme from ~/.gitconfig. Unlike lazygit it
    // shows one UNIFIED diff per file (staged + unstaged combined), never the
    // staged/unstaged split (which lazygit hardcodes; see #4915/#4202). Selecting
    // a file shows only that file; selecting a folder shows only that subtree.
    //
    // We pipe the diff in ONE-SHOT (no `--watch`) on purpose. diffnav's --watch
    // refresh path (its tui.go `fileTreeMsg` → `SetDirPatch("/", …)`) rebuilds the
    // tree and re-applies a root/current-node patch on every tick, which CLOBBERS
    // the per-selection isolation — so a folder/file you selected intermittently
    // shows files from other packages. One-shot avoids that entirely; the cost is
    // no live auto-refresh (toggle the diff-stats closed/open to re-pull).
    //
    // The helper script emits one standard, globally path-sorted `git diff`
    // (tracked + untracked inline, via a temp-index intent-to-add) so diffnav's
    // tree order matches the diff stream. It's a script, not inline, because the
    // command threads through the ghostty shell → diffnav layers and inline
    // quoting breaks. Layout (unified, file tree, filetype icons) comes from
    // ~/.config/diffnav/config.yml.
    //
    // No trailing shell: quitting diffnav (`q`) exits the child, and the surface
    // is flagged `close_on_child_exit` so that collapses the split (see the
    // GHOSTTY_ACTION_SHOW_CHILD_EXITED handler in terminal.rs). Close from
    // outside via the diff-stats toggle.
    let command = "$HOME/.config/diffnav/limux-diff.sh | diffnav".to_string();
    let callbacks = make_delta_callbacks(split_paned, delta_slot, agent_handle);
    let term = terminal::create_terminal(
        Some(&cwd),
        terminal::TerminalOptions {
            hover_focus: hover_focus.clone(),
            saved_font_size,
            extra_env: Vec::new(),
            command: Some(command),
            close_on_child_exit: true,
        },
        callbacks,
    );
    term.overlay.set_hexpand(true);
    term.overlay.set_vexpand(true);

    split_paned.set_end_child(Some(&term.overlay));
    *delta_slot.borrow_mut() = Some(term.overlay.clone().upcast());

    // Even 50/50 split. The tab is visible when its session bar is clicked, so
    // the paned is normally already allocated; fall back to an idle tick if not.
    let half = |paned: &gtk::Paned| {
        let w = paned.width();
        if w > 0 {
            paned.set_position(w / 2);
            true
        } else {
            false
        }
    };
    if !half(split_paned) {
        let split_paned = split_paned.clone();
        glib::idle_add_local_once(move || {
            half(&split_paned);
        });
    }
    term.handle.focus_surface();
}

/// Collapse the embedded delta split: drop limux's last ref to the delta
/// overlay (its `connect_destroy` in terminal.rs then frees the ghostty
/// surface) and return focus to the agent terminal. Idempotent — guarded on the
/// slot so the ESC controller and the surface's own `on_close` can't double-fire.
fn close_delta_split(
    split_paned: &gtk::Paned,
    delta_slot: &Rc<RefCell<Option<gtk::Widget>>>,
    agent_handle: &terminal::TerminalHandle,
) {
    if delta_slot.borrow().is_none() {
        return;
    }
    split_paned.set_end_child(gtk::Widget::NONE);
    *delta_slot.borrow_mut() = None;
    agent_handle.focus_surface();
}

/// Callbacks for the secondary `delta` surface in an embedded diff split. Most
/// events are irrelevant for a throwaway viewer; the one that matters is
/// `on_close` — when the delta shell exits we collapse the split (remove the
/// paned's end child) instead of closing the whole tab.
fn make_delta_callbacks(
    split_paned: &gtk::Paned,
    delta_slot: &Rc<RefCell<Option<gtk::Widget>>>,
    agent_handle: &terminal::TerminalHandle,
) -> TerminalCallbacks {
    let split_for_close = split_paned.clone();
    let slot_for_close = delta_slot.clone();
    let agent_for_close = agent_handle.clone();
    TerminalCallbacks {
        on_title_changed: Box::new(|_| {}),
        on_pwd_changed: Box::new(|_| {}),
        on_desktop_notification: Box::new(|_, _, _| {}),
        on_bell: Box::new(|_| {}),
        on_close: Box::new(move || {
            let split_paned = split_for_close.clone();
            let delta_slot = slot_for_close.clone();
            let agent_handle = agent_for_close.clone();
            glib::idle_add_local_once(move || {
                close_delta_split(&split_paned, &delta_slot, &agent_handle);
            });
        }),
        on_command_finished: Box::new(|| {}),
        on_user_enter: Box::new(|| {}),
        on_open_browser_here: Box::new(|| {}),
        on_split_right: Box::new(|| {}),
        on_split_down: Box::new(|| {}),
        on_open_keybinds: Box::new(|_| {}),
    }
}

/// Builds the bottom-of-tab strip: "Last prompt: 5m ago" on the left,
/// Fork + Open-in-IDE buttons on the right. Hidden when the tab has no
/// agent sidecar — registration is unconditional so a fresh agent session
/// inside an existing tab can reveal the bar without rebuilding the widget.
fn build_session_bar(
    tab_id: &str,
    term_cwd: &Rc<RefCell<Option<String>>>,
    pane_outer: &gtk::Box,
    on_diff: Rc<dyn Fn()>,
) -> gtk::Box {
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bar.add_css_class("limux-session-bar");
    bar.set_visible(false);

    // Order in the bar: Fork, Open in IDE, then the status — all flush-left:
    // `status_label` (branch + diff-stats, branch hugging the +/-), then
    // `cwd_label`, then `time_label` (activity time + transcript size) last.
    //
    // Only the cwd label middle-ellipsizes, so when the bar is narrow the path
    // truncates in its middle (leaf dir stays visible) and the branch/stats/time
    // around it always render in full. Nothing expands, so it all stays packed
    // to the left with any slack trailing off the right end.
    let status_label = gtk::Label::new(None);
    status_label.add_css_class("limux-session-bar-time");
    status_label.add_css_class("limux-session-bar-diff");
    status_label.set_xalign(0.0);
    status_label.set_hexpand(false);
    // Click the branch / +/- diff-stats → toggle an embedded `delta` diff view
    // split to the right of this agent terminal (handled in add_terminal_tab_inner).
    status_label.set_cursor_from_name(Some("pointer"));
    status_label.set_tooltip_text(Some(
        "Toggle a diff view (lazygit) beside this session",
    ));
    {
        let on_diff = on_diff.clone();
        let click = gtk::GestureClick::new();
        click.connect_released(move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            on_diff();
        });
        status_label.add_controller(click);
    }

    let cwd_label = gtk::Label::new(None);
    cwd_label.add_css_class("limux-session-bar-time");
    cwd_label.add_css_class("limux-session-bar-cwd");
    cwd_label.set_xalign(0.0);
    cwd_label.set_hexpand(false);
    cwd_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    cwd_label.set_cursor_from_name(Some("pointer"));
    cwd_label.set_tooltip_text(Some("Open this directory in the file manager"));
    {
        // Click the cwd → open its folder in the file manager (Dolphin). Read
        // the cwd live from term_cwd so it tracks the tab's current directory.
        let term_cwd = term_cwd.clone();
        let click = gtk::GestureClick::new();
        click.connect_released(move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let Some(cwd) = term_cwd.borrow().clone() {
                open_in_file_manager(&cwd);
            }
        });
        cwd_label.add_controller(click);
    }

    let time_label = gtk::Label::new(None);
    time_label.add_css_class("limux-session-bar-time");
    time_label.set_xalign(0.0);
    time_label.set_hexpand(false);

    let fork_btn = gtk::Button::with_label("Fork");
    fork_btn.add_css_class("flat");
    fork_btn.add_css_class("limux-session-bar-button");
    fork_btn.set_tooltip_text(Some("Fork this agent session into a new tab"));
    fork_btn.set_visible(false);
    {
        let tab_id = tab_id.to_string();
        let pane_outer = pane_outer.clone();
        fork_btn.connect_clicked(move |_| {
            let Some(plan) = limux_tab_sidecar::fork_plan_for(&tab_id) else {
                return;
            };
            let new_tab_id = next_tab_id();
            limux_tab_sidecar::seed_pending_fork_sidecar(
                &new_tab_id,
                &plan.tool,
                &plan.cwd,
                &plan.parent_session_id,
            );
            let widget: gtk::Widget = pane_outer.clone().upcast();
            add_terminal_tab_to_pane_with_command_and_cwd(
                &widget,
                plan.command,
                plan.cwd,
                Some(new_tab_id),
            );
        });
    }
    bar.append(&fork_btn);

    let ide_btn = gtk::Button::with_label("Open in IDE");
    ide_btn.add_css_class("flat");
    ide_btn.add_css_class("limux-session-bar-button");
    ide_btn.set_tooltip_text(Some("Open the tab's current directory in IntelliJ IDEA"));
    {
        let term_cwd = term_cwd.clone();
        ide_btn.connect_clicked(move |_| {
            let cwd = term_cwd.borrow().clone();
            let Some(cwd) = cwd else {
                eprintln!("limux: tab cwd unknown — cannot open IDE");
                return;
            };
            launch_idea_at(&cwd);
        });
    }
    bar.append(&ide_btn);

    bar.append(&status_label);
    bar.append(&cwd_label);
    bar.append(&time_label);

    let refresh: Rc<dyn Fn()> = {
        let label = status_label.clone();
        let cwd_label = cwd_label.clone();
        let time_label = time_label.clone();
        let bar = bar.clone();
        let fork_btn = fork_btn.clone();
        let tab_id = tab_id.to_string();
        let term_cwd = term_cwd.clone();
        Rc::new(move || {
            let Some(info) = limux_tab_sidecar::session_bar_info(&tab_id) else {
                bar.set_visible(false);
                return;
            };
            bar.set_visible(true);
            fork_btn.set_visible(info.fork_available);
            let mut prompt = match info.last_activity {
                Some(t) => humanize_relative(t),
                None => "No prompts yet".to_string(),
            };
            // Append transcript size after the time, e.g. "5m ago · 1.2 MB".
            if let Some(bytes) = info.transcript_bytes {
                prompt.push_str(" · ");
                prompt.push_str(&humanize_bytes(bytes));
            }
            // Kick a throttled, off-main-thread git diff for the tab's cwd (only
            // when this bar is actually on screen). The git subprocess never
            // blocks this closure; the values shown (diff stats + branch) are
            // whatever the last completed compute cached.
            let cwd = term_cwd.borrow().clone();
            maybe_refresh_git_diffstat(&tab_id, cwd.as_deref(), bar.is_mapped());

            // Status (flush-left): branch then the +/- diff stats — branch sits
            // right next to the stats since both are git context. Both are
            // trusted markup we build.
            let mut status_parts: Vec<String> = Vec::new();
            if let Some(branch) = git_branch_text(&tab_id) {
                let branch = glib::markup_escape_text(&branch);
                status_parts.push(format!(
                    "<span foreground=\"#a76bff\" alpha=\"90%\">\u{2387} {branch}</span>"
                ));
            }
            if let Some(git) = git_diffstat_text(&tab_id) {
                status_parts.push(git);
            }
            label.set_markup(&status_parts.join("    "));

            // cwd next, then the activity time + size last. cwd is markup-escaped
            // and the only ellipsizing label, so a long path yields width to keep
            // the trailing time visible.
            let cwd_markup = match &cwd {
                Some(cwd) => glib::markup_escape_text(&abbreviate_cwd(cwd)).to_string(),
                None => String::new(),
            };
            cwd_label.set_markup(&cwd_markup);
            time_label.set_text(&prompt);
            let _ = info.tool; // reserved for future per-tool styling
        })
    };
    refresh();
    register_session_bar(tab_id, refresh);

    bar
}

fn add_terminal_tab_inner(
    internals: &Rc<PaneInternals>,
    working_directory: Option<&str>,
    options: Option<TerminalTabOptions<'_>>,
) {
    let tab_id = options
        .as_ref()
        .and_then(|value| value.id.map(|id| id.to_string()))
        .unwrap_or_else(next_tab_id);
    let (tab_btn, title_label) = build_tab_button("Terminal", &tab_id, internals);
    // Publish this tab's title label so the sidebar pulse driver can read the
    // live agent title per frame (see `live_tab_title`). Only terminal tabs run
    // agents, so only they need to feed the working-row animation.
    register_tab_title_label(&tab_id, &title_label);

    let term_cwd = Rc::new(RefCell::new(
        options
            .as_ref()
            .and_then(|value| value.cwd.map(|cwd| cwd.to_string()))
            .or_else(|| working_directory.map(|cwd| cwd.to_string())),
    ));
    let term_callbacks = make_terminal_callbacks(internals, &tab_id, &title_label, &term_cwd);
    let hover_focus: Rc<dyn Fn() -> bool> = {
        let callbacks = internals.callbacks.clone();
        Rc::new(move || {
            let config = (callbacks.current_config)();
            let hover_focus = config.borrow().focus.hover_terminal_focus;
            hover_focus
        })
    };

    let resume_command = options.as_ref().and_then(|value| value.command.clone());

    // Stamp identity env vars onto the spawned shell so CLI helpers can
    // target the current surface without flags (upstream `1295d12`).
    // `LIMUX_TAB_ID` used to be injected inline in terminal.rs; routes
    // through `extra_env` now alongside workspace / pane / surface / socket.
    let pane_widget_for_env: gtk::Widget = internals.pane_outer.clone().upcast();
    let workspace_id_for_env =
        (internals.callbacks.workspace_for_pane)(&pane_widget_for_env);
    let surface_id_for_env = format!("{}:{}", internals.pane_id, tab_id);
    let mut extra_env: Vec<(String, String)> = Vec::new();
    if let Some(ws) = workspace_id_for_env {
        extra_env.push(("LIMUX_WORKSPACE_ID".to_string(), ws));
    }
    extra_env.push(("LIMUX_SURFACE_ID".to_string(), surface_id_for_env));
    extra_env.push(("LIMUX_PANE_ID".to_string(), internals.pane_id.to_string()));
    extra_env.push(("LIMUX_TAB_ID".to_string(), tab_id.clone()));
    if let Some(sock) = limux_control::socket_path::resolve_socket_path(
        None,
        limux_control::socket_path::SocketMode::Runtime,
    )
    .to_str()
    {
        extra_env.push(("LIMUX_SOCKET".to_string(), sock.to_string()));
    }

    let saved_font_size = (internals.callbacks.current_config)().borrow().font_size;
    let term = terminal::create_terminal(
        working_directory,
        terminal::TerminalOptions {
            hover_focus: hover_focus.clone(),
            saved_font_size,
            extra_env,
            command: resume_command,
            close_on_child_exit: false,
        },
        term_callbacks,
    );
    // Wrap the terminal overlay with a vertical container so agent tabs can
    // render a "Last prompt time / Fork / Open in IDE" strip above the
    // surface. The strip hides itself on plain shells via `build_session_bar`.
    //
    // The terminal lives as the start child of a horizontal GtkPaned. Its end
    // child is empty until the user clicks the diff-stats in the session bar,
    // which spawns a `delta` diff viewer beside the agent (an embedded split
    // bound to this one tab). The agent's GLArea is the paned's start child from
    // the start, so opening / closing the delta split never reparents it —
    // reparenting a live GLArea is the fragile operation limux avoids (see
    // split_tree.rs's full-tree-rebuild dance).
    let container = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let split_paned = gtk::Paned::new(gtk::Orientation::Horizontal);
    split_paned.set_hexpand(true);
    split_paned.set_vexpand(true);
    split_paned.set_shrink_start_child(false);
    split_paned.set_shrink_end_child(false);
    split_paned.set_resize_start_child(true);
    split_paned.set_resize_end_child(true);
    term.overlay.set_hexpand(true);
    term.overlay.set_vexpand(true);
    split_paned.set_start_child(Some(&term.overlay));

    // Holds the delta surface's overlay while the split is open (None = closed).
    let delta_slot: Rc<RefCell<Option<gtk::Widget>>> = Rc::new(RefCell::new(None));
    let on_diff: Rc<dyn Fn()> = {
        let split_paned = split_paned.clone();
        let term_cwd = term_cwd.clone();
        let delta_slot = delta_slot.clone();
        let hover_focus = hover_focus.clone();
        let agent_handle = term.handle.clone();
        Rc::new(move || {
            toggle_delta_split(
                &split_paned,
                &term_cwd,
                &delta_slot,
                &hover_focus,
                saved_font_size,
                &agent_handle,
            );
        })
    };

    let session_bar = build_session_bar(&tab_id, &term_cwd, &internals.pane_outer, on_diff);
    container.append(&session_bar);
    container.append(&split_paned);
    let widget: gtk::Widget = container.upcast();
    internals.content_stack.add_named(&widget, Some(&tab_id));

    {
        let mut ts = internals.tab_state.borrow_mut();
        ts.tabs.push(TabEntry {
            id: tab_id.clone(),
            tab_button: tab_btn,
            title_label: title_label.clone(),
            content: widget,
            custom_name: options
                .as_ref()
                .and_then(|value| value.custom_name.map(|name| name.to_string())),
            pinned: options.as_ref().map(|value| value.pinned).unwrap_or(false),
            pin_command: options.as_ref().and_then(|value| value.pin_command.clone()),
            command_active: false,
            custom_color: options
                .as_ref()
                .and_then(|value| value.custom_color.map(|c| c.to_string())),
            color_provider: None,
            start_by_default: options
                .as_ref()
                .map(|value| value.start_by_default)
                .unwrap_or(false),
            kind: TabKind::Terminal {
                state: TerminalTabState {
                    cwd: term_cwd.clone(),
                    handle: term.handle.clone(),
                },
            },
        });
    }
    internals.tab_strip.append(
        &internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
            .expect("terminal tab inserted")
            .tab_button,
    );

    if let Some(custom_name) = options.as_ref().and_then(|value| value.custom_name) {
        title_label.set_label(custom_name);
    } else if let Some(last_title) = options.as_ref().and_then(|value| value.last_title) {
        // Seed label so unvisited tabs don't read "Terminal" until clicked.
        title_label.set_label(last_title);
    }
    if options.as_ref().map(|value| value.pinned).unwrap_or(false) {
        if let Some(entry) = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
        {
            apply_tab_pin_visuals(entry);
        }
    }

    apply_initial_tab_color(&internals.tab_state, &tab_id);

    activate_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        &tab_id,
    );
    term.handle.focus_surface();
    if options.is_none() {
        (internals.callbacks.on_state_changed)();
    }
}

fn add_browser_tab_inner(internals: &Rc<PaneInternals>, options: Option<BrowserTabOptions<'_>>) {
    let tab_id = options
        .as_ref()
        .and_then(|value| value.id.map(|id| id.to_string()))
        .unwrap_or_else(next_tab_id);
    let saved_uri = Rc::new(RefCell::new(
        options
            .as_ref()
            .and_then(|value| value.uri.map(|uri| uri.to_string())),
    ));
    let (widget, title, handles) = create_browser_widget(
        options.as_ref().and_then(|value| value.uri),
        saved_uri.clone(),
        internals.callbacks.clone(),
    );

    let (tab_btn, title_label) = build_tab_button(&title, &tab_id, internals);

    internals.content_stack.add_named(&widget, Some(&tab_id));

    {
        let mut ts = internals.tab_state.borrow_mut();
        ts.tabs.push(TabEntry {
            id: tab_id.clone(),
            tab_button: tab_btn,
            title_label: title_label.clone(),
            content: widget,
            custom_name: options
                .as_ref()
                .and_then(|value| value.custom_name.map(|name| name.to_string())),
            pinned: options.as_ref().map(|value| value.pinned).unwrap_or(false),
            pin_command: None,
            command_active: false,
            custom_color: options
                .as_ref()
                .and_then(|value| value.custom_color.map(|c| c.to_string())),
            color_provider: None,
            start_by_default: options
                .as_ref()
                .map(|value| value.start_by_default)
                .unwrap_or(false),
            kind: TabKind::Browser {
                state: BrowserTabState {
                    uri: saved_uri.clone(),
                    handles,
                },
            },
        });
    }
    internals.tab_strip.append(
        &internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
            .expect("browser tab inserted")
            .tab_button,
    );

    if let Some(custom_name) = options.as_ref().and_then(|value| value.custom_name) {
        title_label.set_label(custom_name);
    }
    if options.as_ref().map(|value| value.pinned).unwrap_or(false) {
        if let Some(entry) = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
        {
            apply_tab_pin_visuals(entry);
        }
    }

    apply_initial_tab_color(&internals.tab_state, &tab_id);

    activate_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        &tab_id,
    );
    if options.is_none() {
        (internals.callbacks.on_state_changed)();
    }
}

fn add_keybind_editor_tab_inner(internals: &Rc<PaneInternals>, input: KeybindsTabInput<'_>) {
    let tab_id = input
        .options
        .as_ref()
        .and_then(|value| value.id.map(|id| id.to_string()))
        .unwrap_or_else(next_tab_id);

    let (tab_btn, title_label) = build_tab_button("Keybinds", &tab_id, internals);

    let widget = keybind_editor::build_keybind_editor(&input.shortcuts, input.on_capture);
    internals.content_stack.add_named(&widget, Some(&tab_id));

    {
        let mut ts = internals.tab_state.borrow_mut();
        ts.tabs.push(TabEntry {
            id: tab_id.clone(),
            tab_button: tab_btn,
            title_label: title_label.clone(),
            content: widget,
            custom_name: input
                .options
                .as_ref()
                .and_then(|value| value.custom_name.map(|name| name.to_string())),
            pinned: input
                .options
                .as_ref()
                .map(|value| value.pinned)
                .unwrap_or(false),
            pin_command: None,
            command_active: false,
            custom_color: input
                .options
                .as_ref()
                .and_then(|value| value.custom_color.map(|c| c.to_string())),
            color_provider: None,
            start_by_default: input
                .options
                .as_ref()
                .map(|value| value.start_by_default)
                .unwrap_or(false),
            kind: TabKind::Keybinds,
        });
    }
    internals.tab_strip.append(
        &internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
            .expect("keybinds tab inserted")
            .tab_button,
    );

    if let Some(custom_name) = input.options.as_ref().and_then(|value| value.custom_name) {
        title_label.set_label(custom_name);
    }
    if input
        .options
        .as_ref()
        .map(|value| value.pinned)
        .unwrap_or(false)
    {
        if let Some(entry) = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| entry.id == tab_id)
        {
            apply_tab_pin_visuals(entry);
        }
    }

    apply_initial_tab_color(&internals.tab_state, &tab_id);

    activate_tab(
        &internals.tab_strip,
        &internals.content_stack,
        &internals.tab_state,
        &tab_id,
    );
    if input.options.is_none() {
        (internals.callbacks.on_state_changed)();
    }
}

#[allow(dead_code)]
pub fn add_terminal_tab_to_pane(pane_widget: &gtk::Widget) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        let dir = internals.working_directory.borrow().clone();
        add_terminal_tab_inner(&internals, dir.as_deref(), None);
    }
}

pub fn add_terminal_tab_to_pane_with_command(pane_widget: &gtk::Widget, command: String) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        let dir = internals.working_directory.borrow().clone();
        add_terminal_tab_inner(
            &internals,
            dir.as_deref(),
            Some(TerminalTabOptions {
                id: None,
                custom_name: None,
                pinned: false,
                cwd: dir.as_deref(),
                command: Some(command),
                pin_command: None,
                last_title: None,
                custom_color: None,
                start_by_default: false,
            }),
        );
    }
}

/// Like [`add_terminal_tab_to_pane_with_command`] but launches in an
/// explicit cwd — used by "Fork Session" so the forked agent runs in the
/// original session's working dir, not the pane's current cwd. The
/// optional `tab_id` lets callers pre-seed a sidecar (so Recent Sessions
/// has a row to show before the child agent has started writing).
pub fn add_terminal_tab_to_pane_with_command_and_cwd(
    pane_widget: &gtk::Widget,
    command: String,
    cwd: String,
    tab_id: Option<String>,
) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        add_terminal_tab_inner(
            &internals,
            Some(cwd.as_str()),
            Some(TerminalTabOptions {
                id: tab_id.as_deref(),
                custom_name: None,
                pinned: false,
                cwd: Some(cwd.as_str()),
                command: Some(command),
                pin_command: None,
                last_title: None,
                custom_color: None,
                start_by_default: false,
            }),
        );
    }
}

#[allow(dead_code)]
pub fn add_browser_tab_to_pane(pane_widget: &gtk::Widget) {
    add_browser_tab_to_pane_with_uri(pane_widget, None);
}

#[allow(dead_code)]
pub fn add_browser_tab_to_pane_with_uri(pane_widget: &gtk::Widget, uri: Option<&str>) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        let options = uri.map(|uri| BrowserTabOptions {
            id: None,
            custom_name: None,
            pinned: false,
            uri: Some(uri),
            custom_color: None,
            start_by_default: false,
        });
        add_browser_tab_inner(&internals, options);
    }
}

pub fn add_keybind_editor_tab_to_pane(
    pane_widget: &gtk::Widget,
    shortcuts: Rc<ResolvedShortcutConfig>,
    on_capture: Rc<PaneShortcutCaptureCallback>,
) {
    if let Some(internals) = find_pane_internals(pane_widget) {
        if let Some(existing_id) = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|entry| matches!(entry.kind, TabKind::Keybinds))
            .map(|entry| entry.id.clone())
        {
            activate_tab(
                &internals.tab_strip,
                &internals.content_stack,
                &internals.tab_state,
                &existing_id,
            );
            (internals.callbacks.on_state_changed)();
            return;
        }

        add_keybind_editor_tab_inner(
            &internals,
            KeybindsTabInput {
                shortcuts,
                on_capture,
                options: None,
            },
        );
    }
}

pub fn refresh_shortcut_tooltips(pane_widget: &gtk::Widget, shortcuts: &ResolvedShortcutConfig) {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return;
    };

    internals
        .new_terminal_button
        .set_tooltip_text(Some(&pane_action_tooltip(
            shortcuts,
            "New terminal tab",
            Some(ShortcutId::NewTerminal),
        )));
    internals
        .split_right_button
        .set_tooltip_text(Some(&pane_action_tooltip(
            shortcuts,
            "Split right",
            Some(ShortcutId::SplitRight),
        )));
    internals
        .split_down_button
        .set_tooltip_text(Some(&pane_action_tooltip(
            shortcuts,
            "Split down",
            Some(ShortcutId::SplitDown),
        )));
    internals
        .close_pane_button
        .set_tooltip_text(Some(&pane_action_tooltip(
            shortcuts,
            "Close pane",
            Some(ShortcutId::CloseFocusedPane),
        )));
}

pub fn snapshot_pane_state(pane_widget: &gtk::Widget) -> Option<PaneState> {
    let internals = find_pane_internals(pane_widget)?;
    let ts = internals.tab_state.borrow();
    let tabs = ts
        .tabs
        .iter()
        .map(|entry| {
            let content = match &entry.kind {
                TabKind::Terminal { state } => TabContentState::Terminal {
                    cwd: state.cwd.borrow().clone(),
                },
                TabKind::Browser { state } => TabContentState::Browser {
                    uri: state.uri.borrow().clone(),
                },
                TabKind::Keybinds => TabContentState::Keybinds {},
            };
            // Only persist live label for terminal tabs without custom_name and
            // past the default "Terminal" placeholder.
            let last_title = if matches!(entry.kind, TabKind::Terminal { .. })
                && entry.custom_name.is_none()
            {
                let label = entry.title_label.label().to_string();
                if label.is_empty() || label == "Terminal" {
                    None
                } else {
                    Some(label)
                }
            } else {
                None
            };
            SavedTabState {
                id: entry.id.clone(),
                custom_name: entry.custom_name.clone(),
                pinned: entry.pinned,
                pin_command: entry.pin_command.clone(),
                last_title,
                custom_color: entry.custom_color.clone(),
                start_by_default: entry.start_by_default,
                content,
            }
        })
        .collect();
    Some(PaneState {
        active_tab_id: ts.active_tab.clone(),
        tabs,
    })
}

pub fn focus_tab_in_workspace(root: &gtk::Widget, tab_id: &str) -> bool {
    let mut activated = false;
    walk_panes(root, &mut |internals| {
        let has = internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .any(|entry| entry.id == tab_id);
        if has {
            activate_tab(
                &internals.tab_strip,
                &internals.content_stack,
                &internals.tab_state,
                tab_id,
            );
            activated = true;
            return false;
        }
        true
    });
    activated
}

pub fn workspace_tab_ids(root: &gtk::Widget) -> Vec<String> {
    let mut ids = Vec::new();
    walk_panes(root, &mut |internals| {
        for entry in &internals.tab_state.borrow().tabs {
            ids.push(entry.id.clone());
        }
        true
    });
    ids
}

pub fn active_tab_id_for_pane(pane_widget: &gtk::Widget) -> Option<String> {
    let internals = find_pane_internals(pane_widget)?;
    let active = internals.tab_state.borrow().active_tab.clone();
    active
}

/// Active tabs per pane — sidebar suppresses "unread" tint for tabs the user is already viewing.
pub fn workspace_active_tab_ids(root: &gtk::Widget) -> Vec<String> {
    let mut ids = Vec::new();
    walk_panes(root, &mut |internals| {
        if let Some(active) = internals.tab_state.borrow().active_tab.clone() {
            ids.push(active);
        }
        true
    });
    ids
}

/// Tab ids tagged with owning pane id — survives intermediate widget moves.
pub fn workspace_tab_locations(root: &gtk::Widget) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    walk_panes(root, &mut |internals| {
        let pane_id = internals.pane_id;
        for entry in &internals.tab_state.borrow().tabs {
            out.push((pane_id, entry.id.clone()));
        }
        true
    });
    out
}

pub fn workspace_has_pinned_command(root: &gtk::Widget) -> bool {
    let mut found = false;
    walk_panes(root, &mut |internals| {
        if internals
            .tab_state
            .borrow()
            .tabs
            .iter()
            .any(|entry| entry.pin_command.is_some())
        {
            found = true;
            return false;
        }
        true
    });
    found
}

/// `next_active=true` runs the saved command in tabs marked `start_by_default`;
/// `false` interrupts the foreground process in every pinned-command tab (hard stop).
pub fn set_pinned_commands_active(root: &gtk::Widget, next_active: bool) {
    if next_active {
        let mut targets: Vec<PinnedRunTarget> = Vec::new();
        walk_panes(root, &mut |internals| {
            let entries = internals.tab_state.borrow();
            for entry in &entries.tabs {
                if entry.pin_command.is_some()
                    && matches!(entry.kind, TabKind::Terminal { .. })
                    && entry.start_by_default
                {
                    targets.push(PinnedRunTarget {
                        tab_state: internals.tab_state.clone(),
                        content_stack: internals.content_stack.clone(),
                        tab_strip: internals.tab_strip.clone(),
                        tab_id: entry.id.clone(),
                    });
                }
            }
            true
        });
        run_pinned_targets_sequentially(targets);
        return;
    }

    // Stop path: no need to wake up unrealized surfaces — if there's no
    // surface there's no child process to interrupt. Hit every pinned-cmd
    // tab whose surface exists.
    let mut targets: Vec<(Rc<RefCell<TabState>>, String)> = Vec::new();
    walk_panes(root, &mut |internals| {
        let entries = internals.tab_state.borrow();
        for entry in &entries.tabs {
            if entry.pin_command.is_some() && matches!(entry.kind, TabKind::Terminal { .. }) {
                targets.push((internals.tab_state.clone(), entry.id.clone()));
            }
        }
        true
    });
    for (tab_state, tab_id) in targets {
        set_tab_command_active(&tab_state, &tab_id, false);
    }
}

#[derive(Clone)]
struct PinnedRunTarget {
    tab_state: Rc<RefCell<TabState>>,
    content_stack: gtk::Stack,
    tab_strip: gtk::Box,
    tab_id: String,
}

/// Iterate pinned-command tabs one at a time, activating each before sending
/// its command. Activation triggers GTK to realize the GLArea + create the
/// ghostty surface; until that fires, `TerminalHandle::run_shell_command`
/// queues the command on the handle and `connect_realize` drains the queue.
///
/// We sequence rather than fan out because `gtk_stack_set_visible_child_name`
/// only fully realizes the LAST child set during a single layout pass — back
/// to back synchronous activations would leave earlier tabs unrealized and
/// their queues never drained. Tabs whose surfaces are already live are run
/// without delay.
fn run_pinned_targets_sequentially(mut targets: Vec<PinnedRunTarget>) {
    while let Some(target) = targets.first().cloned() {
        let surface_ready = handle_for_tab(&target.tab_state, &target.tab_id)
            .map(|h| h.is_surface_ready())
            .unwrap_or(false);

        activate_tab(
            &target.tab_strip,
            &target.content_stack,
            &target.tab_state,
            &target.tab_id,
        );
        set_tab_command_active(&target.tab_state, &target.tab_id, true);
        targets.remove(0);

        if surface_ready {
            // No realize wait needed — keep draining the queue inline.
            continue;
        }
        if targets.is_empty() {
            return;
        }
        // GLArea needs an idle pass to realize + spawn the ghostty surface;
        // 200ms gives the io thread time to wire up the pty before we steal
        // visibility for the next tab. Chosen empirically — matches the
        // 150ms workspace-switch warmup in run_pinned_commands_in_workspace.
        glib::timeout_add_local_once(std::time::Duration::from_millis(200), move || {
            run_pinned_targets_sequentially(targets);
        });
        return;
    }
}

fn handle_for_tab(
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
) -> Option<terminal::TerminalHandle> {
    let ts = tab_state.borrow();
    ts.tabs.iter().find(|e| e.id == tab_id).and_then(|entry| match &entry.kind {
        TabKind::Terminal { state } => Some(state.handle.clone()),
        _ => None,
    })
}

fn walk_panes(widget: &gtk::Widget, visit: &mut dyn FnMut(&Rc<PaneInternals>) -> bool) -> bool {
    if let Some(internals) = find_pane_internals(widget) {
        return visit(&internals);
    }
    let mut child = widget.first_child();
    while let Some(c) = child {
        if !walk_panes(&c, visit) {
            return false;
        }
        child = c.next_sibling();
    }
    true
}

fn find_pane_internals(pane_widget: &gtk::Widget) -> Option<Rc<PaneInternals>> {
    let outer = pane_widget.downcast_ref::<gtk::Box>()?;
    unsafe {
        outer
            .data::<Rc<PaneInternals>>("limux-pane-internals")
            .map(|ptr| ptr.as_ref().clone())
    }
}

pub fn is_pane_widget(widget: &gtk::Widget) -> bool {
    let Some(container) = widget.downcast_ref::<gtk::Box>() else {
        return false;
    };

    let mut child = container.first_child();
    while let Some(current) = child {
        if current.has_css_class("limux-pane-header") {
            return true;
        }
        child = current.next_sibling();
    }

    false
}

pub fn tab_title(pane_widget: &gtk::Widget, tab_id: &str) -> Option<String> {
    // Must walk the split tree, not just the root pane — single-pane lookup misses
    // siblings under splits and makes sidebar titles fall back to cwd basename.
    let mut found: Option<String> = None;
    walk_panes(pane_widget, &mut |internals| {
        let tab_state = internals.tab_state.borrow();
        if let Some(entry) = tab_state.tabs.iter().find(|entry| entry.id == tab_id) {
            found = Some(entry.title_label.label().to_string());
            return false;
        }
        true
    });
    found
}

pub fn tab_color(pane_widget: &gtk::Widget, tab_id: &str) -> Option<String> {
    let mut found: Option<String> = None;
    walk_panes(pane_widget, &mut |internals| {
        let tab_state = internals.tab_state.borrow();
        if let Some(entry) = tab_state.tabs.iter().find(|entry| entry.id == tab_id) {
            found = entry.custom_color.clone();
            return false;
        }
        true
    });
    found
}

pub fn tab_working_directory(pane_widget: &gtk::Widget, tab_id: &str) -> Option<String> {
    let internals = find_pane_internals(pane_widget)?;
    let tab_state = internals.tab_state.borrow();
    let entry = tab_state.tabs.iter().find(|entry| entry.id == tab_id)?;
    match &entry.kind {
        TabKind::Terminal { state } => state.cwd.borrow().clone(),
        TabKind::Browser { .. } | TabKind::Keybinds => None,
    }
}

pub fn move_tab_to_pane(
    source_pane: &gtk::Widget,
    tab_id: &str,
    target_pane: &gtk::Widget,
) -> bool {
    let Some(source) = find_pane_internals(source_pane) else {
        return false;
    };
    let Some(target) = find_pane_internals(target_pane) else {
        return false;
    };
    let insert_idx = target.tab_state.borrow().tabs.len();
    transfer_tab_between_panes(&source, &target, tab_id, insert_idx)
}

pub fn focused_shortcut_target(pane_widget: &gtk::Widget) -> FocusedShortcutTarget {
    let Some(internals) = find_pane_internals(pane_widget) else {
        return FocusedShortcutTarget::None;
    };

    let target = {
        let tab_state = internals.tab_state.borrow();
        let Some(active_id) = tab_state.active_tab.as_deref() else {
            return FocusedShortcutTarget::None;
        };
        match tab_state.tabs.iter().find(|entry| entry.id == active_id) {
            Some(TabEntry {
                kind: TabKind::Terminal { state },
                ..
            }) => FocusedShortcutTarget::Terminal(TerminalShortcutTarget {
                handle: state.handle.clone(),
            }),
            Some(TabEntry {
                kind: TabKind::Browser { state },
                ..
            }) => FocusedShortcutTarget::Browser(BrowserShortcutTarget {
                uri: state.uri.clone(),
                handles: state.handles.clone(),
            }),
            Some(TabEntry {
                kind: TabKind::Keybinds,
                ..
            }) => FocusedShortcutTarget::Keybinds,
            None => FocusedShortcutTarget::None,
        }
    };

    target
}

/// Render pin icon: hidden / "⏻" neutral (cmd off) / "⏻" green (cmd active).
/// Plain pinned tabs show no glyph — missing close button is the cue.
fn apply_pin_visuals(
    tab_button: &gtk::Box,
    pinned: bool,
    has_command: bool,
    command_active: bool,
) {
    if let Some(close_widget) = tab_button.last_child() {
        close_widget.set_visible(!pinned);
    }
    if pinned {
        tab_button.add_css_class("limux-tab-pinned");
    } else {
        tab_button.remove_css_class("limux-tab-pinned");
    }
    let Some(inner_box) = tab_button
        .first_child()
        .and_then(|child| child.downcast::<gtk::Box>().ok())
    else {
        return;
    };
    let Some(pin_icon) = inner_box
        .first_child()
        .and_then(|child| child.downcast::<gtk::Label>().ok())
    else {
        return;
    };
    if !pinned || !has_command {
        pin_icon.set_label("");
        pin_icon.set_visible(false);
        pin_icon.remove_css_class("limux-pin-cmd");
        pin_icon.remove_css_class("limux-pin-cmd-active");
        return;
    }
    pin_icon.set_visible(true);
    pin_icon.set_label("\u{23FB}"); // ⏻ POWER
    pin_icon.add_css_class("limux-pin-cmd");
    if command_active {
        pin_icon.add_css_class("limux-pin-cmd-active");
    } else {
        pin_icon.remove_css_class("limux-pin-cmd-active");
    }
}

fn apply_tab_pin_visuals(entry: &TabEntry) {
    apply_pin_visuals(
        &entry.tab_button,
        entry.pinned,
        entry.pin_command.is_some(),
        entry.command_active,
    );
}

/// USER priority so the per-tab provider beats global `.limux-tab*` rules.
#[allow(deprecated)] // style_context is the only stable per-widget hook in GTK4
fn apply_tab_color_visual(entry: &mut TabEntry) {
    if entry.color_provider.is_none() {
        let p = gtk::CssProvider::new();
        entry
            .tab_button
            .style_context()
            .add_provider(&p, gtk::STYLE_PROVIDER_PRIORITY_USER);
        entry.color_provider = Some(p);
    }
    let provider = entry.color_provider.as_ref().expect("just created");

    if let Some(color) = entry.custom_color.as_deref() {
        let safe = crate::css::sanitize_css_color(color);
        // The active tab gets a 2px underline in its own (full-strength) color —
        // overriding the global accent underline from `.limux-tab-active` — so
        // focus reads at a glance even when several tabs carry custom colors.
        // inset box-shadow adds no height. :hover rules sit last so they win
        // over the inactive base.
        let css = format!(
            "box {{ background: alpha({c}, 0.18); }}\n\
             box.limux-tab-active {{ background: alpha({c}, 0.40); box-shadow: inset 0 -2px 0 0 {c}; }}\n\
             box:hover {{ background: alpha({c}, 0.28); }}\n\
             box.limux-tab-active:hover {{ background: alpha({c}, 0.48); box-shadow: inset 0 -2px 0 0 {c}; }}\n",
            c = safe,
        );
        provider.load_from_data(&css);
    } else {
        provider.load_from_data("");
    }
}

fn apply_initial_tab_color(tab_state: &Rc<RefCell<TabState>>, tab_id: &str) {
    let mut ts = tab_state.borrow_mut();
    if let Some(entry) = ts.tabs.iter_mut().find(|e| e.id == tab_id) {
        if entry.custom_color.is_some() {
            apply_tab_color_visual(entry);
        }
    }
}

fn set_tab_color(
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
    color: Option<String>,
    callbacks: &Rc<PaneCallbacks>,
) {
    {
        let mut ts = tab_state.borrow_mut();
        if let Some(entry) = ts.tabs.iter_mut().find(|e| e.id == tab_id) {
            let setting_color = color.is_some();
            entry.custom_color = color;
            apply_tab_color_visual(entry);
            // Auto-pin: picking a color is a deliberate "I'm keeping this
            // tab" action. Clearing the color (None) doesn't pin.
            if setting_color && !entry.pinned {
                entry.pinned = true;
                apply_tab_pin_visuals(entry);
            }
        }
    }
    (callbacks.on_state_changed)();
}

fn show_tab_color_picker(
    anchor: &gtk::Widget,
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
    callbacks: &Rc<PaneCallbacks>,
) {
    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    menu_box.set_margin_top(4);
    menu_box.set_margin_bottom(4);
    menu_box.set_margin_start(4);
    menu_box.set_margin_end(4);

    let popover = gtk::Popover::new();
    popover.set_child(Some(&menu_box));
    popover.set_parent(anchor);
    popover.set_position(gtk::PositionType::Bottom);
    popover.set_has_arrow(false);

    let grid = gtk::Grid::new();
    grid.set_row_spacing(4);
    grid.set_column_spacing(4);
    grid.set_margin_bottom(4);
    for (i, (name, hex)) in crate::css::WORKSPACE_COLOR_PALETTE.iter().enumerate() {
        let swatch = gtk::Button::new();
        swatch.set_size_request(20, 20);
        swatch.set_tooltip_text(Some(name));
        let provider = gtk::CssProvider::new();
        provider.load_from_data(&format!("button {{ background-color: {hex}; }}"));
        #[allow(deprecated)]
        swatch
            .style_context()
            .add_provider(&provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        let row = (i / 4) as i32;
        let col = (i % 4) as i32;
        grid.attach(&swatch, col, row, 1, 1);

        let tab_state = tab_state.clone();
        let tid = tab_id.to_string();
        let hex = hex.to_string();
        let cb = callbacks.clone();
        let pop = popover.clone();
        swatch.connect_clicked(move |_| {
            set_tab_color(&tab_state, &tid, Some(hex.clone()), &cb);
            pop.popdown();
        });
    }
    menu_box.append(&grid);

    let none_btn = gtk::Button::with_label("None");
    none_btn.add_css_class("flat");
    {
        let tab_state = tab_state.clone();
        let tid = tab_id.to_string();
        let cb = callbacks.clone();
        let pop = popover.clone();
        none_btn.connect_clicked(move |_| {
            set_tab_color(&tab_state, &tid, None, &cb);
            pop.popdown();
        });
    }
    menu_box.append(&none_btn);

    popover.connect_closed(move |p| p.unparent());
    popover.popup();
}

/// Visual-only flip — no shell I/O. Triggered by plain Enter optimistically.
fn set_tab_command_active_visual(tab_state: &Rc<RefCell<TabState>>, tab_id: &str) {
    let mut ts = tab_state.borrow_mut();
    if let Some(entry) = ts.tabs.iter_mut().find(|e| e.id == tab_id) {
        if entry.pin_command.is_some() && !entry.command_active {
            entry.command_active = true;
            apply_tab_pin_visuals(entry);
        }
    }
}

/// Visual-only flip — no Ctrl+C. Driven by shell-integration command-finished signal.
fn clear_tab_command_active_visual(tab_state: &Rc<RefCell<TabState>>, tab_id: &str) {
    let mut ts = tab_state.borrow_mut();
    if let Some(entry) = ts.tabs.iter_mut().find(|e| e.id == tab_id) {
        if entry.pin_command.is_some() && entry.command_active {
            entry.command_active = false;
            apply_tab_pin_visuals(entry);
        }
    }
}

/// `next_active=true` submits the saved command to the pty; false sends Ctrl+C.
fn set_tab_command_active(
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
    next_active: bool,
) {
    let mut ts = tab_state.borrow_mut();
    let Some(entry) = ts.tabs.iter_mut().find(|e| e.id == tab_id) else {
        return;
    };
    let Some(command) = entry.pin_command.clone() else {
        return;
    };
    let TabKind::Terminal { state } = &entry.kind else {
        return;
    };
    let handle = state.handle.clone();
    entry.command_active = next_active;
    apply_tab_pin_visuals(entry);
    drop(ts);
    if next_active {
        handle.run_shell_command(&command);
    } else {
        handle.interrupt_foreground();
    }
}

fn new_tab_title_label(title: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .label(title)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .max_width_chars(20)
        .build();
    label.set_can_target(false);
    label
}

fn build_tab_button(
    title: &str,
    tab_id: &str,
    internals: &Rc<PaneInternals>,
) -> (gtk::Box, gtk::Label) {
    let label = new_tab_title_label(title);
    let tab_button = build_tab_button_from_label(&label, tab_id, internals);
    (tab_button, label)
}

fn build_tab_button_from_label(
    label: &gtk::Label,
    tab_id: &str,
    internals: &Rc<PaneInternals>,
) -> gtk::Box {
    if let Some(parent) = label
        .parent()
        .and_then(|parent| parent.downcast::<gtk::Box>().ok())
    {
        parent.remove(label);
    }

    let pin_icon = gtk::Label::new(None);
    pin_icon.add_css_class("limux-pin-icon");
    pin_icon.set_visible(false);
    pin_icon.set_can_target(false);

    let close_btn = gtk::Button::builder()
        .icon_name("window-close-symbolic")
        .has_frame(false)
        .build();
    close_btn.add_css_class("limux-tab-close");

    let inner_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    inner_box.set_can_target(false);
    inner_box.append(&pin_icon);
    inner_box.append(label);

    let tab_btn = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    tab_btn.add_css_class("limux-tab");
    tab_btn.append(&inner_box);
    tab_btn.append(&close_btn);

    let click = gtk::GestureClick::new();
    click.set_button(1);
    {
        let tab_id = tab_id.to_string();
        let tab_strip = internals.tab_strip.clone();
        let content_stack = internals.content_stack.clone();
        let tab_state = internals.tab_state.clone();
        let callbacks = internals.callbacks.clone();
        click.connect_pressed(move |_, _, _, _| {
            activate_tab(&tab_strip, &content_stack, &tab_state, &tab_id);
            (callbacks.on_state_changed)();
        });
    }
    tab_btn.add_controller(click);

    let right_click = gtk::GestureClick::new();
    right_click.set_button(3);
    {
        let tab_id = tab_id.to_string();
        let context = TabContextMenuContext {
            tab_strip: internals.tab_strip.clone(),
            content_stack: internals.content_stack.clone(),
            tab_state: internals.tab_state.clone(),
            callbacks: internals.callbacks.clone(),
            pane_outer: internals.pane_outer.clone(),
            label: label.clone(),
            pin_icon: pin_icon.clone(),
        };
        let tab_button = tab_btn.clone();
        right_click.connect_pressed(move |_, _, _, _| {
            show_tab_context_menu(&tab_button, &tab_id, &context);
        });
    }
    tab_btn.add_controller(right_click);

    // Middle-click: toggle Run/Stop on pin-cmd tabs, no-op on plain pinned, close otherwise.
    let middle_click = gtk::GestureClick::new();
    middle_click.set_button(2);
    {
        let tab_id = tab_id.to_string();
        let tab_strip = internals.tab_strip.clone();
        let content_stack = internals.content_stack.clone();
        let tab_state = internals.tab_state.clone();
        let callbacks = internals.callbacks.clone();
        let pane_outer = internals.pane_outer.clone();
        middle_click.connect_pressed(move |_, _, _, _| {
            let (has_command, currently_active, plain_pinned) = {
                let ts = tab_state.borrow();
                match ts.tabs.iter().find(|e| e.id == tab_id) {
                    Some(entry) => (
                        entry.pin_command.is_some(),
                        entry.command_active,
                        entry.pinned && entry.pin_command.is_none(),
                    ),
                    None => (false, false, false),
                }
            };
            if has_command {
                let next = !currently_active;
                if next {
                    // Activate so GTK realizes the GLArea + creates the ghostty
                    // surface — otherwise run_shell_command on an unrealized
                    // tab is a no-op (the user's middle-click looks ignored).
                    // The handle queues the Enter-terminated command and drains
                    // it from connect_realize.
                    activate_tab(&tab_strip, &content_stack, &tab_state, &tab_id);
                }
                set_tab_command_active(&tab_state, &tab_id, next);
                return;
            }
            if plain_pinned {
                return;
            }
            remove_tab(
                &tab_strip,
                &content_stack,
                &tab_state,
                &tab_id,
                &callbacks,
                &pane_outer,
                PaneEmptyReason::ClosedLastTab,
            );
        });
    }
    tab_btn.add_controller(middle_click);

    let drag_source = gtk::DragSource::new();
    drag_source.set_actions(gtk::gdk::DragAction::MOVE);
    {
        let tab_id = tab_id.to_string();
        let pane_id = internals.pane_id;
        drag_source.connect_prepare(move |_src, _x, _y| {
            let payload = glib::Value::from(&TabDragPayload::new(pane_id, &tab_id).encode());
            Some(gtk::gdk::ContentProvider::for_value(&payload))
        });
    }
    {
        let drop_indicator = internals.drop_indicator.clone();
        let tab_state = internals.tab_state.clone();
        drag_source.connect_drag_begin(move |source, _drag| {
            set_tab_dragging(true);
            if let Some(widget) = source.widget() {
                let allocation = widget.allocation();
                position_indicator(
                    &tab_state,
                    &drop_indicator,
                    (allocation.x() + allocation.width()) as f64,
                );
                let icon = gtk::WidgetPaintable::new(Some(&widget));
                source.set_icon(Some(&icon), 0, 0);
            }
        });
    }
    {
        let drop_indicator = internals.drop_indicator.clone();
        let content_overlay = internals.content_drop_overlay.clone();
        drag_source.connect_drag_end(move |_, _, _| {
            set_tab_dragging(false);
            drop_indicator.set_visible(false);
            clear_content_drop_zone(&content_overlay);
        });
    }
    tab_btn.add_controller(drag_source);

    {
        let tab_id = tab_id.to_string();
        let tab_strip = internals.tab_strip.clone();
        let content_stack = internals.content_stack.clone();
        let tab_state = internals.tab_state.clone();
        let callbacks = internals.callbacks.clone();
        let pane_outer = internals.pane_outer.clone();
        close_btn.connect_clicked(move |_| {
            let is_pinned = tab_state
                .borrow()
                .tabs
                .iter()
                .any(|entry| entry.id == tab_id && entry.pinned);
            if !is_pinned {
                remove_tab(
                    &tab_strip,
                    &content_stack,
                    &tab_state,
                    &tab_id,
                    &callbacks,
                    &pane_outer,
                    PaneEmptyReason::ClosedLastTab,
                );
            }
        });
    }

    tab_btn
}

fn show_tab_context_menu(tab_btn: &gtk::Box, tab_id: &str, context: &TabContextMenuContext) {
    let menu = gtk::PopoverMenu::from_model(None::<&gtk::gio::MenuModel>);
    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    menu_box.set_margin_top(4);
    menu_box.set_margin_bottom(4);
    menu_box.set_margin_start(4);
    menu_box.set_margin_end(4);

    let rename_btn = gtk::Button::with_label("Rename");
    rename_btn.add_css_class("flat");
    {
        let lbl = context.label.clone();
        let state = context.tab_state.clone();
        let tid = tab_id.to_string();
        let menu_ref = menu.clone();
        let callbacks = context.callbacks.clone();
        rename_btn.connect_clicked(move |_| {
            menu_ref.popdown();
            show_rename_dialog(&lbl, &state, &tid, &callbacks);
        });
    }

    let is_pinned = context
        .tab_state
        .borrow()
        .tabs
        .iter()
        .any(|e| e.id == tab_id && e.pinned);
    let pin_label = if is_pinned { "Unpin" } else { "Pin" };
    let pin_btn = gtk::Button::with_label(pin_label);
    pin_btn.add_css_class("flat");
    {
        let state = context.tab_state.clone();
        let tid = tab_id.to_string();
        let menu_ref = menu.clone();
        let callbacks = context.callbacks.clone();
        pin_btn.connect_clicked(move |_| {
            menu_ref.popdown();
            let mut ts = state.borrow_mut();
            if let Some(entry) = ts.find_tab_mut(&tid) {
                entry.pinned = !entry.pinned;
                // Unpin clears pin_command so re-pinning starts fresh — otherwise stale commands revive on restore.
                if !entry.pinned {
                    entry.pin_command = None;
                }
                apply_tab_pin_visuals(entry);
            }
            drop(ts);
            (callbacks.on_state_changed)();
        });
    }

    let (existing_pin_command, terminal_handle): (Option<String>, Option<terminal::TerminalHandle>) = {
        let ts = context.tab_state.borrow();
        match ts.tabs.iter().find(|e| e.id == tab_id) {
            Some(entry) => {
                let handle = match &entry.kind {
                    TabKind::Terminal { state } => Some(state.handle.clone()),
                    _ => None,
                };
                (entry.pin_command.clone(), handle)
            }
            None => (None, None),
        }
    };
    if existing_pin_command.is_some() && terminal_handle.is_some() {
        let run_btn = gtk::Button::with_label("Run");
        run_btn.add_css_class("flat");
        {
            let menu_ref = menu.clone();
            let tab_state = context.tab_state.clone();
            let tab_strip = context.tab_strip.clone();
            let content_stack = context.content_stack.clone();
            let tid = tab_id.to_string();
            run_btn.connect_clicked(move |_| {
                menu_ref.popdown();
                // Activate so the GLArea realizes — same reason as the
                // middle-click handler above (the handle queues the command
                // until connect_realize fires).
                activate_tab(&tab_strip, &content_stack, &tab_state, &tid);
                set_tab_command_active(&tab_state, &tid, true);
            });
        }
        let stop_btn = gtk::Button::with_label("Stop");
        stop_btn.add_css_class("flat");
        {
            let menu_ref = menu.clone();
            let tab_state = context.tab_state.clone();
            let tid = tab_id.to_string();
            stop_btn.connect_clicked(move |_| {
                menu_ref.popdown();
                set_tab_command_active(&tab_state, &tid, false);
            });
        }
        menu_box.append(&run_btn);
        menu_box.append(&stop_btn);

        // Workspace ON toggle starts only checked tabs; OFF stops all pinned-cmd tabs.
        let initial_start_by_default = context
            .tab_state
            .borrow()
            .tabs
            .iter()
            .find(|e| e.id == tab_id)
            .map(|e| e.start_by_default)
            .unwrap_or(false);
        let start_default_btn = gtk::CheckButton::with_label("Start by default");
        start_default_btn.set_active(initial_start_by_default);
        start_default_btn.add_css_class("flat");
        {
            let state = context.tab_state.clone();
            let tid = tab_id.to_string();
            let callbacks = context.callbacks.clone();
            start_default_btn.connect_toggled(move |btn| {
                let next = btn.is_active();
                let mut ts = state.borrow_mut();
                if let Some(entry) = ts.find_tab_mut(&tid) {
                    if entry.start_by_default == next {
                        return;
                    }
                    entry.start_by_default = next;
                }
                drop(ts);
                (callbacks.on_state_changed)();
            });
        }
        menu_box.append(&start_default_btn);
    }

    let pin_cmd_label = if existing_pin_command.is_some() {
        "Edit pin command…"
    } else {
        "Pin with command…"
    };
    let pin_cmd_btn = gtk::Button::with_label(pin_cmd_label);
    pin_cmd_btn.add_css_class("flat");
    {
        let state = context.tab_state.clone();
        let tid = tab_id.to_string();
        let pin_icon = context.pin_icon.clone();
        let close = tab_btn.last_child();
        let menu_ref = menu.clone();
        let callbacks = context.callbacks.clone();
        let anchor = tab_btn.clone();
        pin_cmd_btn.connect_clicked(move |_| {
            menu_ref.popdown();
            let widget: gtk::Widget = anchor.clone().upcast();
            show_pin_command_dialog(
                &widget,
                &state,
                &tid,
                &pin_icon,
                close.as_ref(),
                &callbacks,
            );
        });
    }

    let color_btn = gtk::Button::with_label("Color");
    color_btn.add_css_class("flat");
    {
        let tab_state = context.tab_state.clone();
        let tid = tab_id.to_string();
        let callbacks = context.callbacks.clone();
        let menu_ref = menu.clone();
        let anchor = tab_btn.clone();
        color_btn.connect_clicked(move |_| {
            menu_ref.popdown();
            let widget: gtk::Widget = anchor.clone().upcast();
            show_tab_color_picker(&widget, &tab_state, &tid, &callbacks);
        });
    }

    // "Fork Session" — only when this tab has an agent sidecar; spawns a
    // new tab running the per-tool fork command in the session's cwd.
    // We pre-generate the new tab_id and seed a `pending_fork` sidecar
    // BEFORE spawning, so the fork row appears in Recent Sessions
    // immediately — claude's SessionStart fires with the parent's id and
    // would otherwise dedupe the row away until the first prompt.
    let fork_plan = limux_tab_sidecar::fork_plan_for(tab_id);
    let fork_btn = fork_plan.as_ref().map(|_| {
        let btn = gtk::Button::with_label("Fork Session");
        btn.add_css_class("flat");
        btn
    });
    if let (Some(btn), Some(plan)) = (fork_btn.as_ref(), fork_plan) {
        let menu_ref = menu.clone();
        let pane_outer = context.pane_outer.clone();
        btn.connect_clicked(move |_| {
            menu_ref.popdown();
            let new_tab_id = next_tab_id();
            limux_tab_sidecar::seed_pending_fork_sidecar(
                &new_tab_id,
                &plan.tool,
                &plan.cwd,
                &plan.parent_session_id,
            );
            let widget: gtk::Widget = pane_outer.clone().upcast();
            add_terminal_tab_to_pane_with_command_and_cwd(
                &widget,
                plan.command.clone(),
                plan.cwd.clone(),
                Some(new_tab_id),
            );
        });
    }

    let close_btn = gtk::Button::with_label("Close");
    close_btn.add_css_class("flat");
    {
        let tid = tab_id.to_string();
        let ts = context.tab_strip.clone();
        let cs = context.content_stack.clone();
        let state = context.tab_state.clone();
        let cb = context.callbacks.clone();
        let po = context.pane_outer.clone();
        let menu_ref = menu.clone();
        close_btn.connect_clicked(move |_| {
            menu_ref.popdown();
            remove_tab(
                &ts,
                &cs,
                &state,
                &tid,
                &cb,
                &po,
                PaneEmptyReason::ClosedLastTab,
            );
        });
    }

    menu_box.append(&rename_btn);
    menu_box.append(&pin_btn);
    menu_box.append(&pin_cmd_btn);
    menu_box.append(&color_btn);
    if let Some(btn) = fork_btn.as_ref() {
        menu_box.append(btn);
    }
    menu_box.append(&close_btn);
    menu.set_child(Some(&menu_box));
    menu.set_parent(tab_btn);
    menu.set_has_arrow(false);

    menu.connect_closed(move |popover| {
        popover.unparent();
    });

    menu.popup();
}

fn show_rename_dialog(
    label: &gtk::Label,
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
    callbacks: &Rc<PaneCallbacks>,
) {
    let current_name = label.label().to_string();

    let parent = label.parent().and_then(|p| p.downcast::<gtk::Box>().ok());
    let Some(parent) = parent else {
        return;
    };

    let entry = gtk::Entry::builder()
        .text(&current_name)
        .width_chars(15)
        .build();
    for css_class in TAB_RENAME_ENTRY_CSS_CLASSES {
        entry.add_css_class(css_class);
    }

    label.set_visible(false);
    parent.insert_child_after(&entry, Some(label));
    entry.grab_focus();
    entry.select_region(0, -1);

    let lbl = label.clone();
    let state = tab_state.clone();
    let tid = tab_id.to_string();
    let parent_for_cleanup = parent.clone();

    let commit = Rc::new(std::cell::Cell::new(false));

    let do_rename = {
        let commit = commit.clone();
        let lbl = lbl.clone();
        let state = state.clone();
        let tid = tid.clone();
        let parent = parent_for_cleanup.clone();
        let callbacks = callbacks.clone();
        move |entry: &gtk::Entry| {
            if commit.get() {
                return;
            }
            commit.set(true);
            let new_name = entry.text().to_string();
            if !new_name.trim().is_empty() {
                lbl.set_label(&new_name);
                let mut ts = state.borrow_mut();
                if let Some(tab) = ts.find_tab_mut(&tid) {
                    tab.custom_name = Some(new_name.clone());
                    // Auto-pin: a manual rename is a strong signal the user
                    // wants to keep this tab across restarts.
                    if !tab.pinned {
                        tab.pinned = true;
                        apply_tab_pin_visuals(tab);
                    }
                }
                drop(ts);
                crate::limux_tab_sidecar::write_last_title(&tid, &new_name);
            }
            lbl.set_visible(true);
            parent.remove(entry);
            (callbacks.on_state_changed)();
        }
    };

    {
        let do_rename = do_rename.clone();
        entry.connect_activate(move |e| {
            do_rename(e);
        });
    }
    {
        let do_rename = do_rename.clone();
        let focus_controller = gtk::EventControllerFocus::new();
        focus_controller.connect_leave(move |ctrl| {
            if let Some(widget) = ctrl.widget() {
                if let Some(entry) = widget.downcast_ref::<gtk::Entry>() {
                    do_rename(entry);
                }
            }
        });
        entry.add_controller(focus_controller);
    }
}

fn show_pin_command_dialog(
    anchor: &gtk::Widget,
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
    pin_icon: &gtk::Label,
    close_button: Option<&gtk::Widget>,
    callbacks: &Rc<PaneCallbacks>,
) {
    let parent_window = anchor
        .root()
        .and_then(|r| r.downcast::<gtk::Window>().ok());
    let current_command = tab_state
        .borrow()
        .tabs
        .iter()
        .find(|e| e.id == tab_id)
        .and_then(|e| e.pin_command.clone())
        .unwrap_or_default();

    let dialog = gtk::Window::builder()
        .modal(true)
        .resizable(false)
        .title("Pin with command")
        .default_width(440)
        .build();
    if let Some(ref window) = parent_window {
        dialog.set_transient_for(Some(window));
    }

    let outer = gtk::Box::new(gtk::Orientation::Vertical, 12);
    outer.set_margin_top(16);
    outer.set_margin_bottom(16);
    outer.set_margin_start(16);
    outer.set_margin_end(16);

    let prompt = gtk::Label::builder()
        .label("Command to run when this tab is restored:")
        .xalign(0.0)
        .build();
    outer.append(&prompt);

    let entry = gtk::Entry::builder()
        .text(&current_command)
        .placeholder_text("e.g. npm run dev")
        .activates_default(true)
        .build();
    outer.append(&entry);

    let hint = gtk::Label::builder()
        .label("Leave empty to clear. The tab will be pinned automatically.")
        .xalign(0.0)
        .css_classes(["dim-label", "caption"])
        .build();
    outer.append(&hint);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let cancel_btn = gtk::Button::with_label("Cancel");
    let save_btn = gtk::Button::with_label("Save");
    save_btn.add_css_class("suggested-action");
    save_btn.set_receives_default(true);
    buttons.append(&cancel_btn);
    buttons.append(&save_btn);
    outer.append(&buttons);

    dialog.set_child(Some(&outer));

    let do_save = {
        let dialog = dialog.clone();
        let entry = entry.clone();
        let tab_state = tab_state.clone();
        let tab_id = tab_id.to_string();
        let pin_icon = pin_icon.clone();
        let close_button = close_button.cloned();
        let callbacks = callbacks.clone();
        move || {
            let typed = entry.text().to_string();
            let trimmed = typed.trim();
            let new_command = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
            let mut ts = tab_state.borrow_mut();
            if let Some(tab) = ts.find_tab_mut(&tab_id) {
                tab.pin_command = new_command.clone();
                // Auto-pin on command-add so user skips a separate Pin click.
                if new_command.is_some() {
                    tab.pinned = true;
                }
                apply_tab_pin_visuals(tab);
            }
            drop(ts);
            // Sync outer pin_icon/close_button refs captured by the dialog (apply_tab_pin_visuals only updated inline).
            let is_pinned_now = tab_state
                .borrow()
                .tabs
                .iter()
                .any(|e| e.id == tab_id && e.pinned);
            pin_icon.set_visible(is_pinned_now);
            if let Some(ref close_widget) = close_button {
                close_widget.set_visible(!is_pinned_now);
            }
            (callbacks.on_state_changed)();
            dialog.close();
        }
    };

    {
        let dialog = dialog.clone();
        cancel_btn.connect_clicked(move |_| {
            dialog.close();
        });
    }
    {
        let do_save = do_save.clone();
        save_btn.connect_clicked(move |_| do_save());
    }
    {
        let do_save = do_save.clone();
        entry.connect_activate(move |_| do_save());
    }

    dialog.present();
    entry.grab_focus();
    if !current_command.is_empty() {
        entry.select_region(0, -1);
    }
}

fn normalize_reorder_insert_index(source_idx: usize, insert_idx: usize) -> Option<usize> {
    if source_idx == insert_idx || source_idx + 1 == insert_idx {
        return None;
    }
    Some(if source_idx < insert_idx {
        insert_idx - 1
    } else {
        insert_idx
    })
}

fn next_active_after_tab_removal(
    tab_ids: &[&str],
    active_id: Option<&str>,
    removed_idx: usize,
) -> Option<String> {
    if tab_ids.len() <= 1 {
        return None;
    }
    let removed_id = tab_ids.get(removed_idx).copied()?;
    if active_id != Some(removed_id) {
        return active_id.map(ToOwned::to_owned);
    }
    let next_idx = removed_idx.min(tab_ids.len() - 2);
    tab_ids
        .iter()
        .enumerate()
        .find_map(|(idx, tab_id)| (idx != removed_idx).then_some(*tab_id))
        .and_then(|_| {
            tab_ids
                .iter()
                .enumerate()
                .filter_map(|(idx, tab_id)| (idx != removed_idx).then_some(*tab_id))
                .nth(next_idx)
        })
        .map(ToOwned::to_owned)
}

fn classify_content_drop_zone(width: f64, height: f64, x: f64, y: f64) -> Option<ContentDropZone> {
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    if x < width * 0.25 {
        Some(ContentDropZone::Left)
    } else if x > width * 0.75 {
        Some(ContentDropZone::Right)
    } else if y < height * 0.25 {
        Some(ContentDropZone::Top)
    } else if y > height * 0.75 {
        Some(ContentDropZone::Bottom)
    } else {
        Some(ContentDropZone::Center)
    }
}

fn content_drop_preview_rect(zone: ContentDropZone) -> (f64, f64, f64, f64) {
    match zone {
        ContentDropZone::Left => (0.0, 0.0, 0.5, 1.0),
        ContentDropZone::Right => (0.5, 0.0, 0.5, 1.0),
        ContentDropZone::Top => (0.0, 0.0, 1.0, 0.5),
        ContentDropZone::Bottom => (0.0, 0.5, 1.0, 0.5),
        ContentDropZone::Center => (0.25, 0.25, 0.5, 0.5),
    }
}

fn effective_drop_target_dimensions(
    preview_width: i32,
    preview_height: i32,
    content_width: i32,
    content_height: i32,
) -> Option<(f64, f64)> {
    let width = preview_width.max(content_width);
    let height = preview_height.max(content_height);
    if width <= 0 || height <= 0 {
        return None;
    }
    Some((width as f64, height as f64))
}

fn clear_content_drop_zone(overlay: &gtk::Box) {
    overlay.remove_css_class("limux-drop-preview");
    overlay.remove_css_class("limux-drop-preview-center");
    overlay.set_size_request(-1, -1);
    overlay.set_margin_start(0);
    overlay.set_margin_top(0);
}

fn highlight_content_drop_zone(overlay: &gtk::Box, zone: ContentDropZone) {
    clear_content_drop_zone(overlay);
    overlay.add_css_class("limux-drop-preview");
    if zone == ContentDropZone::Center {
        overlay.add_css_class("limux-drop-preview-center");
    }
    let (x_frac, y_frac, width_frac, height_frac) = content_drop_preview_rect(zone);
    let total_width = overlay
        .parent()
        .map(|parent| parent.allocation().width())
        .unwrap_or_else(|| overlay.width())
        .max(1);
    let total_height = overlay
        .parent()
        .map(|parent| parent.allocation().height())
        .unwrap_or_else(|| overlay.height())
        .max(1);
    overlay.set_margin_start((total_width as f64 * x_frac).round() as i32);
    overlay.set_margin_top((total_height as f64 * y_frac).round() as i32);
    overlay.set_size_request(
        (total_width as f64 * width_frac).round() as i32,
        (total_height as f64 * height_frac).round() as i32,
    );
}

fn position_indicator(tab_state: &Rc<RefCell<TabState>>, indicator: &gtk::Box, x: f64) {
    let tab_state = tab_state.borrow();
    if tab_state.tabs.is_empty() {
        indicator.set_visible(false);
        return;
    }

    let mut position = 0;
    for entry in &tab_state.tabs {
        let allocation = entry.tab_button.allocation();
        let left = allocation.x();
        let right = allocation.x() + allocation.width();
        let midpoint = allocation.x() as f64 + allocation.width() as f64 / 2.0;
        if x < midpoint {
            position = left;
            break;
        }
        position = right;
    }
    indicator.set_margin_start(position);
    indicator.set_visible(true);
}

fn insert_index_for_drop(
    tab_state: &Rc<RefCell<TabState>>,
    x: f64,
    ignored_tab_id: Option<&str>,
) -> usize {
    let tab_state = tab_state.borrow();
    for (idx, entry) in tab_state.tabs.iter().enumerate() {
        if ignored_tab_id == Some(entry.id.as_str()) {
            continue;
        }
        let allocation = entry.tab_button.allocation();
        let midpoint = allocation.x() as f64 + allocation.width() as f64 / 2.0;
        if x < midpoint {
            return idx;
        }
    }
    tab_state.tabs.len()
}

fn rebuild_tab_strip(tab_strip: &gtk::Box, tab_state: &Rc<RefCell<TabState>>) {
    let buttons: Vec<gtk::Box> = tab_state
        .borrow()
        .tabs
        .iter()
        .map(|entry| entry.tab_button.clone())
        .collect();
    for button in &buttons {
        if button.parent().is_some() {
            tab_strip.remove(button);
        }
    }
    for button in &buttons {
        tab_strip.append(button);
    }
}

fn rebind_moved_tab_entry(entry: &mut TabEntry, target: &Rc<PaneInternals>) {
    if let TabKind::Terminal { state } = &entry.kind {
        state.handle.replace_callbacks(make_terminal_callbacks(
            target,
            &entry.id,
            &entry.title_label,
            &state.cwd,
        ));
    }
    entry.tab_button = build_tab_button_from_label(&entry.title_label, &entry.id, target);
    if entry.pinned {
        apply_tab_pin_visuals(entry);
    }
}

fn reorder_tab_to_index(
    tab_strip: &gtk::Box,
    tab_state: &Rc<RefCell<TabState>>,
    callbacks: &Rc<PaneCallbacks>,
    source_id: &str,
    insert_idx: usize,
) -> bool {
    let mut state = tab_state.borrow_mut();
    let Some(source_idx) = state.tabs.iter().position(|entry| entry.id == source_id) else {
        return false;
    };
    let Some(normalized_idx) = normalize_reorder_insert_index(source_idx, insert_idx) else {
        return false;
    };
    let entry = state.tabs.remove(source_idx);
    state.tabs.insert(normalized_idx, entry);
    drop(state);
    rebuild_tab_strip(tab_strip, tab_state);
    (callbacks.on_state_changed)();
    true
}

fn transfer_tab_between_panes(
    source: &Rc<PaneInternals>,
    target: &Rc<PaneInternals>,
    tab_id: &str,
    insert_idx: usize,
) -> bool {
    if source.pane_id == target.pane_id {
        return false;
    }

    let (mut entry, source_next_active) = {
        let mut source_state = source.tab_state.borrow_mut();
        let Some(source_idx) = source_state.tabs.iter().position(|item| item.id == tab_id) else {
            return false;
        };
        let all_ids: Vec<&str> = source_state
            .tabs
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        let next_active =
            next_active_after_tab_removal(&all_ids, source_state.active_tab.as_deref(), source_idx);
        (source_state.tabs.remove(source_idx), next_active)
    };

    if let Some(window) = entry
        .content
        .root()
        .and_then(|root| root.downcast::<gtk::Window>().ok())
    {
        gtk::prelude::GtkWindowExt::set_focus(&window, gtk::Widget::NONE);
    }

    if entry.tab_button.parent().is_some() {
        source.tab_strip.remove(&entry.tab_button);
    }
    if entry.content.parent().is_some() {
        source.content_stack.remove(&entry.content);
    }

    rebind_moved_tab_entry(&mut entry, target);
    let moved_tab_id = entry.id.clone();
    target
        .content_stack
        .add_named(&entry.content, Some(&moved_tab_id));

    {
        let mut target_state = target.tab_state.borrow_mut();
        let clamped_idx = insert_idx.min(target_state.tabs.len());
        target_state.tabs.insert(clamped_idx, entry);
    }
    rebuild_tab_strip(&target.tab_strip, &target.tab_state);

    let source_empty = source.tab_state.borrow().tabs.is_empty();
    if source_empty {
        (source.callbacks.on_empty)(
            &source.pane_outer.clone().upcast(),
            PaneEmptyReason::MovedLastTabOut,
        );
    } else if let Some(next_active) = source_next_active {
        activate_tab(
            &source.tab_strip,
            &source.content_stack,
            &source.tab_state,
            &next_active,
        );
    }

    activate_tab(
        &target.tab_strip,
        &target.content_stack,
        &target.tab_state,
        &moved_tab_id,
    );
    (target.callbacks.on_state_changed)();
    true
}

fn install_tab_strip_drop_target(tab_overlay: &gtk::Overlay, internals: &Rc<PaneInternals>) {
    let drop_target = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
    drop_target.set_preload(true);
    {
        let tab_state = internals.tab_state.clone();
        let indicator = internals.drop_indicator.clone();
        let workspace_dragging = internals.workspace_dragging.clone();
        drop_target.connect_motion(move |_, x, _| {
            if workspace_dragging.get() || !is_tab_dragging() {
                indicator.set_visible(false);
                return gtk::gdk::DragAction::empty();
            }
            position_indicator(&tab_state, &indicator, x);
            gtk::gdk::DragAction::MOVE
        });
    }
    {
        let indicator = internals.drop_indicator.clone();
        drop_target.connect_leave(move |_| {
            indicator.set_visible(false);
        });
    }
    {
        let target = internals.clone();
        let indicator = internals.drop_indicator.clone();
        drop_target.connect_drop(move |_, value, x, _| {
            indicator.set_visible(false);
            let Ok(raw) = value.get::<String>() else {
                return false;
            };
            let Some(payload) = TabDragPayload::decode(&raw) else {
                return false;
            };
            let same_pane = payload.pane_id == target.pane_id;
            let insert_idx = insert_index_for_drop(
                &target.tab_state,
                x,
                same_pane.then_some(payload.tab_id.as_str()),
            );
            if same_pane {
                return reorder_tab_to_index(
                    &target.tab_strip,
                    &target.tab_state,
                    &target.callbacks,
                    &payload.tab_id,
                    insert_idx,
                );
            }
            let Some(source) = lookup_pane_internals(payload.pane_id) else {
                return false;
            };
            transfer_tab_between_panes(&source, &target, &payload.tab_id, insert_idx)
        });
    }
    tab_overlay.add_controller(drop_target);
}

fn set_browser_targeting_enabled(content_stack: &gtk::Stack, enabled: bool) {
    let mut child = content_stack.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if !widget.has_css_class("limux-browser") {
            continue;
        }
        let webview = widget
            .first_child()
            .and_then(|child| child.next_sibling())
            .and_then(|child| child.next_sibling());
        if let Some(webview) = webview {
            webview.set_can_target(enabled);
        }
    }
}

fn install_content_drop_target(internals: &Rc<PaneInternals>) {
    let drop_target = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
    drop_target.set_preload(true);
    {
        let overlay = internals.content_drop_overlay.clone();
        let content_stack = internals.content_stack.clone();
        let workspace_dragging = internals.workspace_dragging.clone();
        drop_target.connect_motion(move |_, x, y| {
            if workspace_dragging.get() || !is_tab_dragging() {
                clear_content_drop_zone(&overlay);
                return gtk::gdk::DragAction::empty();
            }
            let Some((width, height)) = effective_drop_target_dimensions(
                overlay.width(),
                overlay.height(),
                content_stack.allocation().width(),
                content_stack.allocation().height(),
            ) else {
                clear_content_drop_zone(&overlay);
                return gtk::gdk::DragAction::empty();
            };
            let Some(zone) = classify_content_drop_zone(width, height, x, y) else {
                clear_content_drop_zone(&overlay);
                return gtk::gdk::DragAction::empty();
            };
            highlight_content_drop_zone(&overlay, zone);
            gtk::gdk::DragAction::MOVE
        });
    }
    {
        let overlay = internals.content_drop_overlay.clone();
        drop_target.connect_leave(move |_| {
            clear_content_drop_zone(&overlay);
        });
    }
    {
        let target = internals.clone();
        let overlay = internals.content_drop_overlay.clone();
        let content_stack = internals.content_stack.clone();
        drop_target.connect_drop(move |_, value, x, y| {
            clear_content_drop_zone(&overlay);
            let Ok(raw) = value.get::<String>() else {
                return false;
            };
            let Some(payload) = TabDragPayload::decode(&raw) else {
                return false;
            };
            let Some((width, height)) = effective_drop_target_dimensions(
                overlay.width(),
                overlay.height(),
                content_stack.allocation().width(),
                content_stack.allocation().height(),
            ) else {
                return false;
            };
            let Some(zone) = classify_content_drop_zone(width, height, x, y) else {
                return false;
            };
            match zone {
                ContentDropZone::Center => {
                    if payload.pane_id == target.pane_id {
                        return false;
                    }
                    let Some(source) = lookup_pane_internals(payload.pane_id) else {
                        return false;
                    };
                    let insert_idx = target.tab_state.borrow().tabs.len();
                    transfer_tab_between_panes(&source, &target, &payload.tab_id, insert_idx)
                }
                ContentDropZone::Left
                | ContentDropZone::Top
                | ContentDropZone::Right
                | ContentDropZone::Bottom => {
                    let Some(source_widget) = find_pane_widget_by_id(payload.pane_id) else {
                        return false;
                    };
                    let target_widget: gtk::Widget = target.pane_outer.clone().upcast();
                    let (orientation, new_pane_first) = match zone {
                        ContentDropZone::Left => (gtk::Orientation::Horizontal, true),
                        ContentDropZone::Right => (gtk::Orientation::Horizontal, false),
                        ContentDropZone::Top => (gtk::Orientation::Vertical, true),
                        ContentDropZone::Bottom => (gtk::Orientation::Vertical, false),
                        ContentDropZone::Center => unreachable!(),
                    };
                    (target.callbacks.on_split_with_tab)(
                        &source_widget,
                        &target_widget,
                        orientation,
                        payload.tab_id.clone(),
                        new_pane_first,
                    );
                    true
                }
            }
        });
    }
    internals.content_stack.add_controller(drop_target);

    let overlay = internals.content_drop_overlay.clone();
    let content_stack = internals.content_stack.clone();
    let workspace_dragging = internals.workspace_dragging.clone();
    let listener_id = on_tab_drag_change(move |dragging| {
        let visible = dragging && !workspace_dragging.get();
        overlay.set_visible(visible);
        if !visible {
            clear_content_drop_zone(&overlay);
        }
        set_browser_targeting_enabled(&content_stack, !dragging);
    });
    internals.pane_outer.connect_destroy(move |_| {
        remove_tab_drag_listener(listener_id);
    });
}

fn activate_tab(
    _tab_strip: &gtk::Box,
    content_stack: &gtk::Stack,
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
) {
    // Drop tab_state borrow before set_visible_child_name — it fires sync signals
    // (e.g. uri-notify) whose handlers re-enter tab_state, causing RefCell panic→SIGABRT.
    let focus_target = {
        let mut ts = tab_state.borrow_mut();
        ts.active_tab = Some(tab_id.to_string());

        for entry in &ts.tabs {
            if entry.id == tab_id {
                entry.tab_button.add_css_class("limux-tab-active");
            } else {
                entry.tab_button.remove_css_class("limux-tab-active");
            }
        }

        ts.tabs
            .iter()
            .find(|entry| entry.id == tab_id)
            .map(TabFocusTarget::from_entry)
    };

    if content_stack.child_by_name(tab_id).is_some() {
        content_stack.set_visible_child_name(tab_id);
    }

    if let Some(target) = focus_target {
        // Defer focus to next idle — sync refocus loses to mouse-click target.
        glib::idle_add_local_once(move || {
            target.focus();
        });
    }
}

fn remove_tab(
    tab_strip: &gtk::Box,
    content_stack: &gtk::Stack,
    tab_state: &Rc<RefCell<TabState>>,
    tab_id: &str,
    callbacks: &Rc<PaneCallbacks>,
    pane_outer: &gtk::Box,
    empty_reason: PaneEmptyReason,
) {
    let mut ts = tab_state.borrow_mut();
    let Some(idx) = ts.tabs.iter().position(|e| e.id == tab_id) else {
        return;
    };
    let entry = ts.tabs.remove(idx);

    // Browser tabs: stop the WebView and navigate to about:blank before
    // dropping. WebKit keeps `<video>` / `<audio>` elements playing in
    // the background otherwise, even after the parent GtkBox is removed.
    if let TabKind::Browser { state } = &entry.kind {
        state.handles.teardown();
    }

    // Terminal/agent tabs: free the ghostty surface + pty eagerly. GTK
    // reference cycles keep the overlay's connect_destroy from ever firing on
    // a single-tab close, so without this the surface leaks and the agent
    // child process is never SIGHUP'd. See `TerminalHandle::teardown`.
    if let TabKind::Terminal { state } = &entry.kind {
        state.handle.teardown();
    }

    tab_strip.remove(&entry.tab_button);
    content_stack.remove(&entry.content);
    unregister_session_bar(tab_id);
    unregister_tab_title_label(tab_id);

    if ts.tabs.is_empty() {
        drop(ts);
        (callbacks.on_empty)(&pane_outer.clone().upcast(), empty_reason);
        return;
    }

    let new_idx = idx.min(ts.tabs.len() - 1);
    let new_id = ts.tabs[new_idx].id.clone();
    let was_active = ts.active_tab.as_deref() == Some(tab_id);
    drop(ts);

    if was_active {
        activate_tab(tab_strip, content_stack, tab_state, &new_id);
    }
    (callbacks.on_state_changed)();
}

#[cfg(feature = "webkit")]
#[derive(Clone)]
struct BrowserHandles {
    webview: webkit6::WebView,
    url_entry: gtk::Entry,
    search_bar: gtk::SearchBar,
    search_entry: gtk::SearchEntry,
    find_controller: webkit6::FindController,
    dom_editable: Rc<Cell<bool>>,
}

#[cfg(not(feature = "webkit"))]
#[derive(Clone)]
struct BrowserHandles;

impl BrowserShortcutTarget {
    pub fn current_uri(&self) -> Option<String> {
        self.uri.borrow().clone()
    }

    pub fn focus_location(&self) -> bool {
        self.handles.focus_location()
    }

    pub fn go_back(&self) -> bool {
        self.handles.go_back()
    }

    pub fn go_forward(&self) -> bool {
        self.handles.go_forward()
    }

    pub fn reload(&self) -> bool {
        self.handles.reload()
    }

    pub fn show_inspector(&self) -> bool {
        self.handles.show_inspector()
    }

    pub fn show_console(&self) -> bool {
        self.handles.show_console()
    }

    pub fn show_find(&self) -> bool {
        self.handles.show_find()
    }

    pub fn find_next(&self) -> bool {
        self.handles.find_next()
    }

    pub fn find_previous(&self) -> bool {
        self.handles.find_previous()
    }

    pub fn hide_find(&self) -> bool {
        self.handles.hide_find()
    }

    pub fn use_selection_for_find(&self) -> bool {
        self.handles.use_selection_for_find()
    }

    pub fn is_find_active(&self) -> bool {
        self.handles.is_find_active()
    }

    pub fn is_page_editable(&self) -> bool {
        self.handles.is_page_editable()
    }
}

#[cfg(feature = "webkit")]
impl BrowserHandles {
    /// Stop any in-flight load and replace the document with about:blank.
    /// Called when a browser tab is being removed — otherwise WebKit
    /// happily keeps a `<video>` / `<audio>` element playing in the
    /// background even after the GtkBox parent is dropped.
    fn teardown(&self) {
        self.webview.stop_loading();
        self.webview.load_uri("about:blank");
    }

    fn is_find_active(&self) -> bool {
        self.search_bar.is_search_mode()
    }

    fn focus_content(&self) -> bool {
        if self.is_find_active() {
            self.search_entry.grab_focus();
            self.search_entry.select_region(0, -1);
        } else {
            self.webview.grab_focus();
        }
        true
    }

    fn is_page_editable(&self) -> bool {
        self.dom_editable.get()
    }

    fn focus_location(&self) -> bool {
        self.url_entry.grab_focus();
        self.url_entry.select_region(0, -1);
        true
    }

    fn go_back(&self) -> bool {
        self.webview.go_back();
        true
    }

    fn go_forward(&self) -> bool {
        self.webview.go_forward();
        true
    }

    fn reload(&self) -> bool {
        self.webview.reload();
        true
    }

    fn show_inspector(&self) -> bool {
        if let Some(inspector) = self.webview.inspector() {
            inspector.show();
            return true;
        }
        false
    }

    fn show_console(&self) -> bool {
        self.show_inspector()
    }

    fn show_find(&self) -> bool {
        self.search_bar.set_search_mode(true);
        self.search_entry.grab_focus();
        self.search_entry.select_region(0, -1);
        if !self.search_entry.text().is_empty() {
            self.search_for_entry_text();
        }
        true
    }

    fn find_next(&self) -> bool {
        if self.is_find_active() {
            self.find_controller.search_next();
            return true;
        }
        false
    }

    fn find_previous(&self) -> bool {
        if self.is_find_active() {
            self.find_controller.search_previous();
            return true;
        }
        false
    }

    fn hide_find(&self) -> bool {
        if !self.is_find_active() {
            return false;
        }
        self.find_controller.search_finish();
        self.search_bar.set_search_mode(false);
        self.webview.grab_focus();
        true
    }

    fn use_selection_for_find(&self) -> bool {
        let search_entry = self.search_entry.clone();
        let search_bar = self.search_bar.clone();
        let find_controller = self.find_controller.clone();
        let webview = self.webview.clone();
        self.webview.evaluate_javascript(
            "window.getSelection ? window.getSelection().toString() : '';",
            None,
            None,
            None::<&gtk::gio::Cancellable>,
            move |result| {
                let Ok(value) = result else {
                    return;
                };
                let selection = value.to_str();
                if selection.is_empty() {
                    return;
                }
                search_bar.set_search_mode(true);
                search_entry.set_text(selection.as_str());
                find_controller.search(
                    selection.as_str(),
                    webkit6::FindOptions::CASE_INSENSITIVE.bits()
                        | webkit6::FindOptions::WRAP_AROUND.bits(),
                    u32::MAX,
                );
                search_entry.grab_focus();
                search_entry.select_region(0, -1);
                webview.queue_draw();
            },
        );
        true
    }

    fn search_for_entry_text(&self) {
        let query = self.search_entry.text();
        if query.is_empty() {
            self.find_controller.search_finish();
            return;
        }
        self.find_controller.search(
            query.as_str(),
            webkit6::FindOptions::CASE_INSENSITIVE.bits()
                | webkit6::FindOptions::WRAP_AROUND.bits(),
            u32::MAX,
        );
    }
}

#[cfg(not(feature = "webkit"))]
impl BrowserHandles {
    fn teardown(&self) {}

    fn is_find_active(&self) -> bool {
        false
    }

    fn focus_content(&self) -> bool {
        false
    }

    fn is_page_editable(&self) -> bool {
        false
    }

    fn focus_location(&self) -> bool {
        false
    }

    fn go_back(&self) -> bool {
        false
    }

    fn go_forward(&self) -> bool {
        false
    }

    fn reload(&self) -> bool {
        false
    }

    fn show_inspector(&self) -> bool {
        false
    }

    fn show_console(&self) -> bool {
        false
    }

    fn show_find(&self) -> bool {
        false
    }

    fn find_next(&self) -> bool {
        false
    }

    fn find_previous(&self) -> bool {
        false
    }

    fn hide_find(&self) -> bool {
        false
    }

    fn use_selection_for_find(&self) -> bool {
        false
    }
}

// Upstream `7605026` + `065ba88`: KDE Plasma on Wayland corrupts the
// WebKit GL renderer in certain configurations — flipping the
// hardware-acceleration policy to Never works around it. Detect by env
// (XDG_CURRENT_DESKTOP / WAYLAND_DISPLAY / KDE_FULL_SESSION). The
// `set_enable_2d_canvas_acceleration` call was dropped upstream because
// it's missing from older WebKitGTK; we omit it from the start.
#[cfg(feature = "webkit")]
fn env_value_contains_token(value: &str, token: &str) -> bool {
    value
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|part| part.eq_ignore_ascii_case(token))
}

#[cfg(feature = "webkit")]
fn is_kde_wayland_session_from_env<'a>(
    values: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> bool {
    let mut is_wayland = false;
    let mut is_kde = false;

    for (key, value) in values {
        match key {
            "WAYLAND_DISPLAY" if !value.trim().is_empty() => is_wayland = true,
            "XDG_SESSION_TYPE" if value.eq_ignore_ascii_case("wayland") => is_wayland = true,
            "XDG_CURRENT_DESKTOP" | "XDG_SESSION_DESKTOP" | "DESKTOP_SESSION" => {
                is_kde |= env_value_contains_token(value, "kde")
                    || env_value_contains_token(value, "plasma");
            }
            "KDE_FULL_SESSION" if value.eq_ignore_ascii_case("true") || value == "1" => {
                is_kde = true;
            }
            _ => {}
        }
    }

    is_wayland && is_kde
}

#[cfg(feature = "webkit")]
fn is_kde_wayland_session() -> bool {
    let keys = [
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_DESKTOP",
        "DESKTOP_SESSION",
        "KDE_FULL_SESSION",
    ];
    let values = keys
        .into_iter()
        .filter_map(|key| std::env::var(key).ok().map(|value| (key, value)))
        .collect::<Vec<_>>();

    is_kde_wayland_session_from_env(values.iter().map(|(key, value)| (*key, value.as_str())))
}

#[cfg(feature = "webkit")]
fn configure_browser_settings(settings: &webkit6::Settings) {
    settings.set_enable_developer_extras(true);
    settings.set_javascript_can_open_windows_automatically(true);

    if is_kde_wayland_session() {
        settings.set_hardware_acceleration_policy(webkit6::HardwareAccelerationPolicy::Never);
    }
}

#[cfg(feature = "webkit")]
const LIMUX_BROWSER_EDITABLE_STATE_HANDLER: &str = "limuxEditableState";

#[cfg(feature = "webkit")]
const LIMUX_BROWSER_EDITABLE_STATE_SCRIPT: &str = r#"
(() => {
  const handler = globalThis.webkit?.messageHandlers?.limuxEditableState;
  if (!handler || typeof handler.postMessage !== 'function') {
    return;
  }

  const nonTextInputTypes = new Set([
    'button',
    'checkbox',
    'color',
    'file',
    'hidden',
    'image',
    'radio',
    'range',
    'reset',
    'submit'
  ]);

  const isEditableElement = (element) => {
    if (!element) {
      return false;
    }
    if (element.isContentEditable) {
      return true;
    }

    const tagName = (element.tagName || '').toUpperCase();
    if (tagName === 'TEXTAREA') {
      return !element.readOnly && !element.disabled;
    }
    if (tagName === 'SELECT') {
      return !element.disabled;
    }
    if (tagName !== 'INPUT') {
      return false;
    }

    const type = (element.type || '').toLowerCase();
    return !nonTextInputTypes.has(type) && !element.readOnly && !element.disabled;
  };

  const publish = () => {
    handler.postMessage(Boolean(isEditableElement(document.activeElement)));
  };

  publish();
  document.addEventListener('focusin', publish, true);
  document.addEventListener('focusout', () => queueMicrotask(publish), true);
  window.addEventListener('pageshow', publish, true);
})();
"#;

#[cfg(feature = "webkit")]
fn create_browser_widget(
    initial_uri: Option<&str>,
    saved_uri: Rc<RefCell<Option<String>>>,
    callbacks: Rc<PaneCallbacks>,
) -> (gtk::Widget, String, BrowserHandles) {
    use webkit6::prelude::*;

    let network_session = webkit6::NetworkSession::default();
    let web_context = webkit6::WebContext::default();
    let user_content_manager = webkit6::UserContentManager::new();
    let dom_editable = Rc::new(Cell::new(false));
    let _ = user_content_manager
        .register_script_message_handler(LIMUX_BROWSER_EDITABLE_STATE_HANDLER, None);
    user_content_manager.add_script(&webkit6::UserScript::new(
        LIMUX_BROWSER_EDITABLE_STATE_SCRIPT,
        webkit6::UserContentInjectedFrames::AllFrames,
        webkit6::UserScriptInjectionTime::Start,
        &[],
        &[],
    ));
    {
        let dom_editable = dom_editable.clone();
        user_content_manager.connect_script_message_received(
            Some(LIMUX_BROWSER_EDITABLE_STATE_HANDLER),
            move |_, value| {
                dom_editable.set(if value.is_boolean() {
                    value.to_boolean()
                } else {
                    value.to_str().as_str() == "true"
                });
            },
        );
    }

    let webview = webkit6::WebView::builder()
        .user_content_manager(&user_content_manager)
        .hexpand(true)
        .vexpand(true)
        .build();
    webview.add_css_class(BROWSER_WEB_VIEW_CSS_CLASS);
    webview.set_halign(gtk::Align::Fill);
    webview.set_valign(gtk::Align::Fill);
    webview.set_overflow(gtk::Overflow::Hidden);

    if let Some(settings) = webkit6::prelude::WebViewExt::settings(&webview) {
        configure_browser_settings(&settings);
    }

    let url_entry = gtk::Entry::builder()
        .placeholder_text("Enter URL...")
        .hexpand(true)
        .build();
    for css_class in BROWSER_URL_ENTRY_CSS_CLASSES {
        url_entry.add_css_class(css_class);
    }

    let back_btn = icon_button("go-previous-symbolic", "Back");
    let fwd_btn = icon_button("go-next-symbolic", "Forward");
    let reload_btn = icon_button("view-refresh-symbolic", "Reload");

    let nav_bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    nav_bar.add_css_class("limux-pane-header");
    nav_bar.append(&back_btn);
    nav_bar.append(&fwd_btn);
    nav_bar.append(&reload_btn);
    nav_bar.append(&url_entry);

    {
        let wv = webview.clone();
        back_btn.connect_clicked(move |_| {
            wv.go_back();
        });
    }
    {
        let wv = webview.clone();
        fwd_btn.connect_clicked(move |_| {
            wv.go_forward();
        });
    }
    {
        let wv = webview.clone();
        reload_btn.connect_clicked(move |_| {
            wv.reload();
        });
    }
    {
        let wv = webview.clone();
        url_entry.connect_activate(move |entry| {
            let url = normalize_browser_entry_input(&entry.text());
            wv.load_uri(&url);
        });
    }
    {
        let entry = url_entry.clone();
        let saved_uri = saved_uri.clone();
        let callbacks = callbacks.clone();
        let restoring = Rc::new(std::cell::Cell::new(initial_uri.is_some()));
        let restoring_flag = restoring.clone();
        webview.connect_uri_notify(move |wv| {
            if let Some(uri) = wv.uri() {
                let uri_str: String = uri.into();
                entry.set_text(&uri_str);
                if restoring_flag.get() && (uri_str.is_empty() || uri_str == "about:blank") {
                    return;
                }
                restoring_flag.set(false);
                *saved_uri.borrow_mut() = Some(uri_str);
                (callbacks.on_state_changed)();
            }
        });
    }

    let find_controller = webview
        .find_controller()
        .expect("webkit webview should expose a find controller");
    let search_entry = gtk::SearchEntry::builder()
        .hexpand(true)
        .placeholder_text("Find in page")
        .build();
    for css_class in BROWSER_SEARCH_ENTRY_CSS_CLASSES {
        search_entry.add_css_class(css_class);
    }
    let search_bar = gtk::SearchBar::new();
    search_bar.set_show_close_button(true);
    search_bar.connect_entry(&search_entry);
    search_bar.set_child(Some(&search_entry));
    {
        let search_bar = search_bar.clone();
        let find_controller = find_controller.clone();
        let webview = webview.clone();
        search_entry.connect_stop_search(move |_| {
            find_controller.search_finish();
            search_bar.set_search_mode(false);
            webview.grab_focus();
        });
    }
    {
        let dom_editable = dom_editable.clone();
        webview.connect_load_changed(move |_, _| {
            dom_editable.set(false);
        });
    }

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    vbox.append(&nav_bar);
    vbox.append(&search_bar);
    vbox.append(&webview.clone());
    vbox.set_hexpand(true);
    vbox.set_vexpand(true);
    vbox.set_halign(gtk::Align::Fill);
    vbox.set_valign(gtk::Align::Fill);
    vbox.set_overflow(gtk::Overflow::Hidden);
    vbox.add_css_class("limux-browser");

    let browser_handles = BrowserHandles {
        webview: webview.clone(),
        url_entry: url_entry.clone(),
        search_bar: search_bar.clone(),
        search_entry: search_entry.clone(),
        find_controller: find_controller.clone(),
        dom_editable,
    };

    {
        let browser_handles = browser_handles.clone();
        search_entry.connect_search_changed(move |_| {
            browser_handles.search_for_entry_text();
        });
    }

    // Load default URL only on first map — WebView preserves page/history across split reparenting.
    {
        let wv = webview.clone();
        let loaded = std::cell::Cell::new(false);
        let initial_uri = initial_uri.map(|value| value.to_string());
        vbox.connect_map(move |_| {
            if !loaded.get() {
                loaded.set(true);
                if let Some(uri) = &initial_uri {
                    wv.load_uri(uri);
                } else {
                    wv.load_uri("https://google.com");
                }
            }
        });
    }

    let _ = network_session;
    let _ = web_context;

    (vbox.upcast(), "Browser".to_string(), browser_handles)
}

fn normalize_browser_entry_input(input: &str) -> String {
    if input.starts_with("http://") || input.starts_with("https://") {
        return input.to_string();
    }

    if is_localhost_input(input) {
        format!("http://{input}")
    } else if input.contains('.') {
        format!("https://{input}")
    } else {
        format!(
            "https://www.google.com/search?q={}",
            input.replace(' ', "+")
        )
    }
}

fn is_localhost_input(input: &str) -> bool {
    input == "localhost"
        || input
            .strip_prefix("localhost")
            .and_then(|rest| rest.chars().next())
            .is_some_and(|ch| matches!(ch, ':' | '/' | '?' | '#'))
}

#[cfg(not(feature = "webkit"))]
fn create_browser_widget(
    initial_uri: Option<&str>,
    saved_uri: Rc<RefCell<Option<String>>>,
    _callbacks: Rc<PaneCallbacks>,
) -> (gtk::Widget, String, BrowserHandles) {
    *saved_uri.borrow_mut() = initial_uri.map(|value| value.to_string());
    let placeholder = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .spacing(12)
        .build();

    let msg = gtk::Label::builder()
        .label("Browser requires webkit6")
        .build();
    msg.set_css_classes(&["dim-label"]);

    let hint = gtk::Label::builder()
        .label("sudo apt install libwebkitgtk-6.0-dev\ncargo build --features webkit")
        .justify(gtk::Justification::Center)
        .build();
    hint.set_css_classes(&["dim-label"]);

    placeholder.append(&msg);
    placeholder.append(&hint);
    placeholder.set_hexpand(true);
    placeholder.set_vexpand(true);

    let handles = BrowserHandles;

    (placeholder.upcast(), "Browser".to_string(), handles)
}

#[cfg(test)]
mod tests {
    use super::{
        classify_content_drop_zone, content_drop_preview_rect, effective_drop_target_dimensions,
        is_localhost_input, next_active_after_tab_removal, normalize_browser_entry_input,
        normalize_reorder_insert_index, pane_action_tooltip, ContentDropZone, TabDragPayload,
        BROWSER_SEARCH_ENTRY_CSS_CLASS, BROWSER_SEARCH_ENTRY_CSS_CLASSES,
        BROWSER_URL_ENTRY_CSS_CLASS, BROWSER_URL_ENTRY_CSS_CLASSES, HOST_ENTRY_CSS_CLASS, PANE_CSS,
        TAB_RENAME_ENTRY_CSS_CLASS, TAB_RENAME_ENTRY_CSS_CLASSES,
    };
    use crate::shortcut_config::{default_shortcuts, resolve_shortcuts_from_str, ShortcutId};

    #[test]
    fn pane_action_tooltip_reflects_remaps_and_unbinds() {
        let defaults = default_shortcuts();
        assert_eq!(
            pane_action_tooltip(&defaults, "New terminal tab", Some(ShortcutId::NewTerminal)),
            "New terminal tab (Ctrl+T)"
        );
        assert_eq!(
            pane_action_tooltip(&defaults, "New browser tab", None),
            "New browser tab"
        );

        let remapped = resolve_shortcuts_from_str(
            r#"{
                "shortcuts": {
                    "split_right": "<Ctrl><Alt>d"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            pane_action_tooltip(&remapped, "Split right", Some(ShortcutId::SplitRight)),
            "Split right (Ctrl+Alt+D)"
        );

        let unbound = resolve_shortcuts_from_str(
            r#"{
                "shortcuts": {
                    "close_focused_pane": null
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            pane_action_tooltip(&unbound, "Close pane", Some(ShortcutId::CloseFocusedPane)),
            "Close pane"
        );
    }

    #[test]
    fn pane_css_keeps_entry_layout_classes_separate_from_shared_theme() {
        assert!(PANE_CSS.contains(".limux-tab-rename-entry"));
        assert!(PANE_CSS.contains(".limux-browser-url-entry"));
        assert!(PANE_CSS.contains(".limux-browser-search-entry"));
        assert!(!PANE_CSS.contains("border: 1px solid rgba(0, 145, 255, 0.5);"));
    }

    #[test]
    fn pane_entries_use_shared_host_entry_class() {
        assert_eq!(
            TAB_RENAME_ENTRY_CSS_CLASSES,
            [HOST_ENTRY_CSS_CLASS, TAB_RENAME_ENTRY_CSS_CLASS]
        );
        assert_eq!(
            BROWSER_URL_ENTRY_CSS_CLASSES,
            [HOST_ENTRY_CSS_CLASS, BROWSER_URL_ENTRY_CSS_CLASS]
        );
        assert_eq!(
            BROWSER_SEARCH_ENTRY_CSS_CLASSES,
            [HOST_ENTRY_CSS_CLASS, BROWSER_SEARCH_ENTRY_CSS_CLASS]
        );
    }

    #[test]
    fn tab_drag_payload_round_trips() {
        let payload = TabDragPayload::new(17, "tab-123");
        let encoded = payload.encode();
        assert_eq!(encoded, "17:tab-123");
        assert_eq!(TabDragPayload::decode(&encoded), Some(payload));
    }

    #[test]
    fn tab_drag_payload_rejects_invalid_values() {
        assert_eq!(TabDragPayload::decode(""), None);
        assert_eq!(TabDragPayload::decode("17"), None);
        assert_eq!(TabDragPayload::decode("abc:tab"), None);
        assert_eq!(TabDragPayload::decode("17:"), None);
    }

    #[test]
    fn normalize_reorder_insert_index_adjusts_forward_moves() {
        assert_eq!(normalize_reorder_insert_index(1, 4), Some(3));
        assert_eq!(normalize_reorder_insert_index(4, 1), Some(1));
        assert_eq!(normalize_reorder_insert_index(2, 2), None);
        assert_eq!(normalize_reorder_insert_index(2, 3), None);
    }

    #[test]
    fn next_active_after_tab_removal_prefers_neighbor_when_active_removed() {
        assert_eq!(
            next_active_after_tab_removal(&["a", "b", "c"], Some("b"), 1),
            Some("c".to_string())
        );
        assert_eq!(
            next_active_after_tab_removal(&["a", "b", "c"], Some("a"), 0),
            Some("b".to_string())
        );
        assert_eq!(
            next_active_after_tab_removal(&["a", "b", "c"], Some("a"), 2),
            Some("a".to_string())
        );
        assert_eq!(
            next_active_after_tab_removal(&["only"], Some("only"), 0),
            None
        );
    }

    #[test]
    fn classify_content_drop_zone_prefers_edges_before_center() {
        assert_eq!(
            classify_content_drop_zone(100.0, 80.0, 10.0, 40.0),
            Some(ContentDropZone::Left)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 80.0, 90.0, 40.0),
            Some(ContentDropZone::Right)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 80.0, 50.0, 5.0),
            Some(ContentDropZone::Top)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 80.0, 50.0, 75.0),
            Some(ContentDropZone::Bottom)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 80.0, 50.0, 40.0),
            Some(ContentDropZone::Center)
        );
        assert_eq!(classify_content_drop_zone(0.0, 80.0, 50.0, 40.0), None);
    }

    #[test]
    fn classify_content_drop_zone_uses_quarter_bands_not_thirds() {
        assert_eq!(
            classify_content_drop_zone(100.0, 100.0, 24.0, 50.0),
            Some(ContentDropZone::Left)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 100.0, 26.0, 50.0),
            Some(ContentDropZone::Center)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 100.0, 50.0, 24.0),
            Some(ContentDropZone::Top)
        );
        assert_eq!(
            classify_content_drop_zone(100.0, 100.0, 50.0, 26.0),
            Some(ContentDropZone::Center)
        );
    }

    #[test]
    fn content_drop_preview_rect_uses_even_halves() {
        assert_eq!(
            content_drop_preview_rect(ContentDropZone::Left),
            (0.0, 0.0, 0.5, 1.0)
        );
        assert_eq!(
            content_drop_preview_rect(ContentDropZone::Right),
            (0.5, 0.0, 0.5, 1.0)
        );
        assert_eq!(
            content_drop_preview_rect(ContentDropZone::Top),
            (0.0, 0.0, 1.0, 0.5)
        );
        assert_eq!(
            content_drop_preview_rect(ContentDropZone::Bottom),
            (0.0, 0.5, 1.0, 0.5)
        );
        assert_eq!(
            content_drop_preview_rect(ContentDropZone::Center),
            (0.25, 0.25, 0.5, 0.5)
        );
    }

    #[test]
    fn effective_drop_target_dimensions_fall_back_to_content_area() {
        assert_eq!(
            effective_drop_target_dimensions(0, 0, 320, 180),
            Some((320.0, 180.0))
        );
        assert_eq!(
            effective_drop_target_dimensions(120, 60, 320, 180),
            Some((320.0, 180.0))
        );
        assert_eq!(effective_drop_target_dimensions(0, 0, 0, 180), None);
    }

    #[test]
    fn localhost_inputs_only_match_real_localhost_hosts() {
        for input in [
            "localhost",
            "localhost:3000",
            "localhost/path",
            "localhost?q=1",
        ] {
            assert!(is_localhost_input(input), "{input} should be localhost");
        }

        for input in [
            "localhost.run",
            "localhost.example.com",
            "localhost docs",
            "mylocalhost:3000",
        ] {
            assert!(
                !is_localhost_input(input),
                "{input} should not be treated as localhost"
            );
        }
    }

    #[test]
    fn normalize_browser_entry_input_preserves_search_and_domain_behavior() {
        let cases = [
            ("https://example.com", "https://example.com"),
            ("localhost", "http://localhost"),
            ("localhost:3000", "http://localhost:3000"),
            ("localhost/path", "http://localhost/path"),
            ("localhost.run", "https://localhost.run"),
            ("localhost.example.com", "https://localhost.example.com"),
            (
                "localhost docs",
                "https://www.google.com/search?q=localhost+docs",
            ),
            ("example.com", "https://example.com"),
            (
                "example search",
                "https://www.google.com/search?q=example+search",
            ),
        ];

        for (input, expected) in cases {
            assert_eq!(normalize_browser_entry_input(input), expected, "{input}");
        }
    }
}
