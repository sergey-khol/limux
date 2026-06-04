use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use shell_quote::Bash;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::os::unix::ffi::OsStringExt;
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use limux_ghostty_sys::*;

struct GhosttyState {
    app: ghostty_app_t,
    background_opacity: f64,
}

// Safety: ghostty_app_t is thread-safe for the operations we perform.
unsafe impl Send for GhosttyState {}
unsafe impl Sync for GhosttyState {}

static GHOSTTY: OnceLock<GhosttyState> = OnceLock::new();
static CURRENT_COLOR_SCHEME: AtomicI32 = AtomicI32::new(GHOSTTY_COLOR_SCHEME_LIGHT);
static WAKEUP_IDLE_QUEUED: AtomicBool = AtomicBool::new(false);
/// Stand-in pointer when a clipboard read produces no text — keeps the
/// ghostty completion callback from dereferencing a null and crashing
/// (upstream `e02d721` / PR #69).
static EMPTY_CLIPBOARD_TEXT: [u8; 1] = [0];

type TitleChangedCallback = dyn Fn(&str);
type PwdChangedCallback = dyn Fn(&str);
/// `(title, body, source_focused)` — `source_focused` is true when the
/// originating surface has keyboard focus; lets the host suppress OS
/// notifications that would interrupt the user's current attention.
/// Upstream `f7c9418`.
type DesktopNotificationCallback = dyn Fn(&str, &str, bool);
type BellCallback = dyn Fn(bool);
type VoidCallback = dyn Fn();
type WidgetCallback = dyn Fn(&gtk::Widget);

struct SurfaceEntry {
    gl_area: gtk::GLArea,
    toast_overlay: gtk::Overlay,
    on_title_changed: Option<Box<TitleChangedCallback>>,
    on_pwd_changed: Option<Box<PwdChangedCallback>>,
    on_desktop_notification: Option<Box<DesktopNotificationCallback>>,
    on_bell: Option<Box<BellCallback>>,
    on_close: Option<Box<VoidCallback>>,
    on_command_finished: Option<Box<VoidCallback>>,
    /// See `TerminalOptions::close_on_child_exit`.
    auto_close_on_child_exit: bool,
    clipboard_context: *mut ClipboardContext,
}

struct ClipboardContext {
    surface: Cell<ghostty_surface_t>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ImeKeyEventPhase {
    #[default]
    Idle,
    NotComposing,
    Composing,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct TerminalImeState {
    composing: bool,
    key_event_phase: ImeKeyEventPhase,
    pending_key_text: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ImeCommitOutcome {
    BufferForKeyEvent,
    CommitDirectly(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ImeFilterOutcome {
    ForwardToGhostty,
    ConsumeForIme,
}

impl TerminalImeState {
    fn begin_key_event(&mut self) {
        self.key_event_phase = if self.composing {
            ImeKeyEventPhase::Composing
        } else {
            ImeKeyEventPhase::NotComposing
        };
        self.pending_key_text = None;
    }

    fn finish_key_event(&mut self) {
        self.key_event_phase = ImeKeyEventPhase::Idle;
        self.pending_key_text = None;
    }

    fn preedit_changed(&mut self) {
        self.composing = true;
    }

    fn preedit_ended(&mut self) {
        self.composing = false;
    }

    fn commit_text(&mut self, text: &str) -> ImeCommitOutcome {
        match self.key_event_phase {
            ImeKeyEventPhase::Idle | ImeKeyEventPhase::Composing => {
                self.composing = false;
                ImeCommitOutcome::CommitDirectly(text.to_string())
            }
            ImeKeyEventPhase::NotComposing => {
                self.pending_key_text = Some(text.to_string());
                ImeCommitOutcome::BufferForKeyEvent
            }
        }
    }

    fn filter_outcome(&self, im_handled: bool) -> ImeFilterOutcome {
        if !im_handled {
            return ImeFilterOutcome::ForwardToGhostty;
        }

        if self.composing
            || self.key_event_phase == ImeKeyEventPhase::Composing
            || self.pending_key_text.is_none()
        {
            ImeFilterOutcome::ConsumeForIme
        } else {
            ImeFilterOutcome::ForwardToGhostty
        }
    }

    fn take_event_text(&mut self, fallback: Option<CString>) -> Option<CString> {
        match self.pending_key_text.take() {
            Some(text) => CString::new(text).ok(),
            None => fallback,
        }
    }
}

thread_local! {
    static SURFACE_MAP: RefCell<HashMap<usize, SurfaceEntry>> = RefCell::new(HashMap::new());
}

/// Queued for `pinned-with-command` tabs that haven't had their surface created
/// yet (e.g. a workspace-restored tab the user never activated). Drained inside
/// `connect_realize` once the ghostty surface exists.
#[derive(Clone)]
enum PendingSurfaceAction {
    RunShellCommand(String),
    Interrupt,
}

#[derive(Clone)]
pub struct TerminalHandle {
    surface_cell: Rc<RefCell<Option<ghostty_surface_t>>>,
    gl_area: gtk::GLArea,
    search_bar: gtk::SearchBar,
    search_entry: gtk::SearchEntry,
    callbacks: Rc<RefCell<TerminalCallbacks>>,
    pending_actions: Rc<RefCell<Vec<PendingSurfaceAction>>>,
}

impl TerminalHandle {
    pub fn replace_callbacks(&self, callbacks: TerminalCallbacks) {
        *self.callbacks.borrow_mut() = callbacks;
    }

    pub fn focus_surface(&self) -> bool {
        self.refresh_display();
        self.gl_area.grab_focus();
        true
    }

    /// Eagerly free the ghostty surface (terminal grid, scrollback, GPU
    /// buffers) and its pty. Call when the owning tab is removed.
    ///
    /// We can't rely on the overlay's `connect_destroy` to do this on a
    /// single-tab close: `SURFACE_MAP` holds a strong ref to the overlay and
    /// that entry is removed only *inside* `connect_destroy`, so the overlay
    /// can never reach refcount 0 (several GLArea signal closures pile on more
    /// strong-ref cycles). Without this the surface — and the pty keeping the
    /// agent child alive — would leak until the whole window is disposed.
    ///
    /// Mirrors `connect_unrealize` (drop GL state with the context current)
    /// then the overlay's `connect_destroy` (free the surface + map entry).
    /// Taking `surface_cell` makes both of those handlers no-op afterwards, so
    /// there's no double-free; the lingering GLArea closures also all guard on
    /// `surface_cell` and become no-ops.
    pub fn teardown(&self) {
        let Some(surface) = self.surface_cell.borrow_mut().take() else {
            return;
        };
        if self.gl_area.is_realized() {
            self.gl_area.make_current();
            unsafe { ghostty_surface_display_unrealized(surface) };
        }
        let surface_key = surface as usize;
        SURFACE_MAP.with(|map| {
            if let Some(entry) = map.borrow_mut().remove(&surface_key) {
                unsafe {
                    drop(Box::from_raw(entry.clipboard_context));
                }
            }
        });
        unsafe { ghostty_surface_free(surface) };
    }

    /// Reapply the surface size + scale and queue a redraw. Run after a
    /// reparenting event so the next frame paints at the right size
    /// (`00d485a`).
    pub fn refresh_display(&self) {
        let Some(surface) = *self.surface_cell.borrow() else {
            self.gl_area.queue_render();
            return;
        };
        refresh_realized_surface_display(surface, &self.gl_area);
    }

    pub fn perform_binding_action(&self, action: &str) -> bool {
        let surface = *self.surface_cell.borrow();
        surface_action(surface, action);
        surface.is_some()
    }

    /// Ghostty treats this as pasted text (bracketed paste applies).
    pub fn send_text(&self, text: &str) {
        if let Some(surface) = *self.surface_cell.borrow() {
            unsafe {
                ghostty_surface_text(surface, text.as_ptr() as *const c_char, text.len());
            }
        }
    }

    /// Paste body via text path then send synthetic Enter — bracketed paste
    /// would otherwise swallow the line break.
    ///
    /// If the ghostty surface hasn't been created yet (tab restored but never
    /// activated → GLArea unrealized), the command is queued and replayed once
    /// `connect_realize` finishes wiring the surface. The caller is responsible
    /// for triggering realization (e.g. by activating the tab) so the queue
    /// actually drains.
    pub fn run_shell_command(&self, command: &str) {
        if self.surface_cell.borrow().is_some() {
            self.send_text(command);
            self.press_enter();
        } else {
            self.pending_actions
                .borrow_mut()
                .push(PendingSurfaceAction::RunShellCommand(command.to_string()));
        }
    }

    pub fn is_surface_ready(&self) -> bool {
        self.surface_cell.borrow().is_some()
    }

    /// `keycode` must be the platform-native xkb keycode (36=Enter), not a
    /// `GHOSTTY_KEY_*` enum — those are indices and Ghostty treats them as
    /// unidentified, dropping the keystroke.
    fn press_enter(&self) {
        let Some(surface) = *self.surface_cell.borrow() else {
            return;
        };
        send_enter(surface);
    }

    /// Synthetic Ctrl+C → SIGINT. Same xkb-native-keycode caveat as
    /// `press_enter` (54 = `c` on Linux).
    pub fn interrupt_foreground(&self) {
        let Some(surface) = *self.surface_cell.borrow() else {
            // Surface not created yet ⇒ no child process to interrupt. Queue
            // a Ctrl+C anyway so a queued Run that drains before this Stop
            // doesn't leave a runaway command — they replay in submission
            // order.
            self.pending_actions
                .borrow_mut()
                .push(PendingSurfaceAction::Interrupt);
            return;
        };
        send_interrupt(surface);
    }

    /// If clipboard holds an image, send raw Ctrl+V (0x16) so a CLI agent
    /// (claude/codex) can read image bytes via wl-paste/xclip. Otherwise use
    /// Ghostty's paste action (bracketed paste).
    pub fn paste_clipboard_smart(&self) -> bool {
        if clipboard_has_image_now() {
            if let Some(surface) = *self.surface_cell.borrow() {
                send_synthetic_ctrl_v(surface);
                return true;
            }
            return false;
        }
        self.perform_binding_action("paste_from_clipboard")
    }

    pub fn show_find(&self) -> bool {
        self.search_bar.set_search_mode(true);
        self.search_entry.grab_focus();
        self.search_entry.select_region(0, -1);
        if !self.search_entry.text().is_empty() {
            self.apply_search_query(self.search_entry.text().as_str());
        }
        true
    }

    pub fn find_next(&self) -> bool {
        if !self.search_bar.is_search_mode() || self.search_entry.text().is_empty() {
            return false;
        }
        self.perform_binding_action("navigate_search:next")
    }

    pub fn find_previous(&self) -> bool {
        if !self.search_bar.is_search_mode() || self.search_entry.text().is_empty() {
            return false;
        }
        self.perform_binding_action("navigate_search:previous")
    }

    pub fn hide_find(&self) -> bool {
        if !self.search_bar.is_search_mode() {
            return false;
        }
        self.perform_binding_action("end_search");
        self.search_bar.set_search_mode(false);
        self.gl_area.grab_focus();
        true
    }

    pub fn use_selection_for_find(&self) -> bool {
        let selection = self.read_selection_text();
        if selection.is_empty() {
            return false;
        }

        self.search_bar.set_search_mode(true);
        self.search_entry.set_text(&selection);
        self.search_entry.grab_focus();
        self.search_entry.select_region(0, -1);
        self.apply_search_query(&selection);
        true
    }

    fn apply_search_query(&self, query: &str) -> bool {
        let surface = *self.surface_cell.borrow();
        surface_action(surface, &terminal_search_action(query));
        surface.is_some()
    }

    fn read_selection_text(&self) -> String {
        let Some(surface) = *self.surface_cell.borrow() else {
            return String::new();
        };

        let mut text = ghostty_text_s {
            tl_px_x: 0.0,
            tl_px_y: 0.0,
            offset_start: 0,
            offset_len: 0,
            text: ptr::null(),
            text_len: 0,
        };

        let has_selection = unsafe { ghostty_surface_read_selection(surface, &mut text) };
        if !has_selection || text.text.is_null() || text.text_len == 0 {
            return String::new();
        }

        let bytes = unsafe { std::slice::from_raw_parts(text.text as *const u8, text.text_len) };
        let selection = String::from_utf8_lossy(bytes).into_owned();
        unsafe { ghostty_surface_free_text(surface, &mut text) };
        selection
    }
}

pub struct TerminalWidget {
    pub overlay: gtk::Overlay,
    pub handle: TerminalHandle,
}

fn terminal_search_action(query: &str) -> String {
    format!("search:{query}")
}

fn send_enter(surface: ghostty_surface_t) {
    let cr = CString::new("\r").unwrap();
    let event = ghostty_input_key_s {
        action: GHOSTTY_ACTION_PRESS,
        mods: GHOSTTY_MODS_NONE,
        consumed_mods: GHOSTTY_MODS_NONE,
        keycode: 36,
        text: cr.as_ptr(),
        unshifted_codepoint: '\r' as u32,
        composing: false,
    };
    unsafe {
        ghostty_surface_key(surface, event);
    }
    drop(cr);
}

fn send_interrupt(surface: ghostty_surface_t) {
    let event = ghostty_input_key_s {
        action: GHOSTTY_ACTION_PRESS,
        mods: GHOSTTY_MODS_CTRL,
        consumed_mods: GHOSTTY_MODS_CTRL,
        keycode: 54,
        text: ptr::null(),
        unshifted_codepoint: 'c' as u32,
        composing: false,
    };
    unsafe {
        ghostty_surface_key(surface, event);
    }
}

fn drain_pending_surface_actions(
    surface: ghostty_surface_t,
    pending: &Rc<RefCell<Vec<PendingSurfaceAction>>>,
) {
    let actions: Vec<PendingSurfaceAction> = pending.borrow_mut().drain(..).collect();
    for action in actions {
        match action {
            PendingSurfaceAction::RunShellCommand(cmd) => {
                unsafe {
                    ghostty_surface_text(surface, cmd.as_ptr() as *const c_char, cmd.len());
                }
                send_enter(surface);
            }
            PendingSurfaceAction::Interrupt => {
                send_interrupt(surface);
            }
        }
    }
}

fn request_terminal_focus(gl_area: &gtk::GLArea, had_focus: &Cell<bool>) {
    had_focus.set(true);
    gl_area.grab_focus();
}

/// Push the GLArea's current allocation + scale back into ghostty and
/// queue a render. Cheap; safe to call repeatedly. Used after split
/// rebuilds, on map, and on resize (upstream `00d485a`).
fn refresh_surface_display(surface: ghostty_surface_t, gl_area: &gtk::GLArea) {
    let alloc = gl_area.allocation();
    let w = alloc.width() as u32;
    let h = alloc.height() as u32;
    if w > 0 && h > 0 {
        let scale = gl_area.scale_factor() as f64;
        unsafe {
            ghostty_surface_set_content_scale(surface, scale, scale);
            ghostty_surface_set_size(surface, w, h);
        }
    }
    unsafe { ghostty_surface_refresh(surface) };
    gl_area.queue_render();
}

/// Like `refresh_surface_display` but first re-binds ghostty to the
/// current GL context if the area is realized. Use after a re-parent.
fn refresh_realized_surface_display(surface: ghostty_surface_t, gl_area: &gtk::GLArea) {
    if gl_area.is_realized() {
        gl_area.make_current();
        if gl_area.error().is_none() {
            unsafe { ghostty_surface_display_realized(surface) };
        }
    }
    refresh_surface_display(surface, gl_area);
}

fn clear_ghostty_preedit(surface: ghostty_surface_t) {
    unsafe { ghostty_surface_preedit(surface, ptr::null(), 0) };
}

fn update_ime_cursor_location(surface: ghostty_surface_t, im_context: &gtk::IMMulticontext) {
    let mut x = 0.0;
    let mut y = 0.0;
    let mut width = 1.0;
    let mut height = 1.0;
    unsafe {
        ghostty_surface_ime_point(surface, &mut x, &mut y, &mut width, &mut height);
    }
    im_context.set_cursor_location(&gtk::gdk::Rectangle::new(
        x.round() as i32,
        y.round() as i32,
        width.max(1.0).round() as i32,
        height.max(1.0).round() as i32,
    ));
}

fn update_ghostty_preedit(
    surface_cell: &Rc<RefCell<Option<ghostty_surface_t>>>,
    im_context: &gtk::IMMulticontext,
) {
    let Some(surface) = *surface_cell.borrow() else {
        return;
    };

    let (preedit, _, cursor_pos) = im_context.preedit_string();
    if preedit.is_empty() {
        clear_ghostty_preedit(surface);
        return;
    }

    if let Ok(text) = CString::new(preedit.as_str()) {
        unsafe {
            ghostty_surface_preedit(surface, text.as_ptr(), cursor_pos.max(0) as usize);
        }
    }
}

fn send_committed_text(surface: ghostty_surface_t, text: &str) {
    let Ok(c_text) = CString::new(text) else {
        return;
    };

    let event = ghostty_input_key_s {
        action: GHOSTTY_ACTION_PRESS,
        mods: GHOSTTY_MODS_NONE,
        consumed_mods: GHOSTTY_MODS_NONE,
        keycode: 0,
        text: c_text.as_ptr(),
        unshifted_codepoint: 0,
        composing: false,
    };

    unsafe {
        ghostty_surface_key(surface, event);
    }
}

fn load_ghostty_config() -> ghostty_config_t {
    unsafe {
        let config = ghostty_config_new();
        ghostty_config_load_default_files(config);
        ghostty_config_load_recursive_files(config);
        ghostty_config_finalize(config);
        config
    }
}

/// Must be called once before creating surfaces.
pub fn init_ghostty() {
    GHOSTTY.get_or_init(|| {
        unsafe {
            ghostty_init(0, ptr::null_mut());
        }

        let config = load_ghostty_config();
        let background_opacity = load_background_opacity(config);

        let runtime_config = ghostty_runtime_config_s {
            userdata: ptr::null_mut(),
            supports_selection_clipboard: true,
            wakeup_cb: ghostty_wakeup_cb,
            action_cb: ghostty_action_cb,
            clipboard_has_text_cb: ghostty_clipboard_has_text_cb,
            read_clipboard_cb: ghostty_read_clipboard_cb,
            confirm_read_clipboard_cb: ghostty_confirm_read_clipboard_cb,
            write_clipboard_cb: ghostty_write_clipboard_cb,
            close_surface_cb: ghostty_close_surface_cb,
        };

        let app = unsafe { ghostty_app_new(&runtime_config, config) };

        // High-frequency tick (~120Hz) drains the app mailbox: renderer
        // thread pushes redraw_surface messages without waking the app.
        glib::timeout_add_local(std::time::Duration::from_millis(8), move || {
            unsafe { ghostty_app_tick(app) };
            glib::ControlFlow::Continue
        });

        GhosttyState {
            app,
            background_opacity,
        }
    });
}

fn ghostty_app() -> ghostty_app_t {
    GHOSTTY.get().expect("ghostty not initialized").app
}

pub fn ghostty_background_opacity() -> f64 {
    init_ghostty();
    GHOSTTY
        .get()
        .map(|state| state.background_opacity)
        .unwrap_or(1.0)
}

fn load_background_opacity(config: ghostty_config_t) -> f64 {
    let mut opacity = 1.0_f64;
    let key = b"background-opacity";
    let loaded = unsafe {
        ghostty_config_get(
            config,
            (&mut opacity as *mut f64).cast::<c_void>(),
            key.as_ptr().cast::<c_char>(),
            key.len(),
        )
    };

    if loaded && opacity.is_finite() {
        opacity.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

fn ghostty_color_scheme_for_dark_mode(dark: bool) -> c_int {
    if dark {
        GHOSTTY_COLOR_SCHEME_DARK
    } else {
        GHOSTTY_COLOR_SCHEME_LIGHT
    }
}

fn current_ghostty_color_scheme() -> c_int {
    CURRENT_COLOR_SCHEME.load(Ordering::Relaxed)
}

pub fn sync_color_scheme(dark: bool) {
    let scheme = ghostty_color_scheme_for_dark_mode(dark);
    CURRENT_COLOR_SCHEME.store(scheme, Ordering::Relaxed);
    let app = ghostty_app();

    unsafe {
        ghostty_app_set_color_scheme(app, scheme);
    }

    SURFACE_MAP.with(|map| {
        for surface_key in map.borrow().keys() {
            let surface = *surface_key as ghostty_surface_t;
            unsafe {
                ghostty_surface_set_color_scheme(surface, scheme);
            }
        }
    });
}

fn claim_wakeup_idle_slot(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::AcqRel)
}

fn release_wakeup_idle_slot(flag: &AtomicBool) {
    flag.store(false, Ordering::Release);
}

unsafe extern "C" fn ghostty_wakeup_cb(_userdata: *mut c_void) {
    // Coalesce renderer wakeups to one pending idle so text floods don't
    // enqueue unbounded GTK callbacks on the main thread.
    if claim_wakeup_idle_slot(&WAKEUP_IDLE_QUEUED) {
        glib::idle_add_once(|| {
            release_wakeup_idle_slot(&WAKEUP_IDLE_QUEUED);
            let app = ghostty_app();
            unsafe { ghostty_app_tick(app) };
        });
    }
    glib::MainContext::default().wakeup();
}

unsafe extern "C" fn ghostty_action_cb(
    app: ghostty_app_t,
    target: ghostty_target_s,
    action: ghostty_action_s,
) -> bool {
    let tag = action.tag;

    match tag {
        GHOSTTY_ACTION_RENDER => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&surface_key) {
                        entry.gl_area.queue_render();
                    }
                });
            }
            true
        }
        GHOSTTY_ACTION_SET_TITLE => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let title_ptr = unsafe { action.action.set_title.title };
                if !title_ptr.is_null() {
                    let title = unsafe { std::ffi::CStr::from_ptr(title_ptr) }
                        .to_str()
                        .unwrap_or("")
                        .to_string();
                    SURFACE_MAP.with(|map| {
                        if let Some(entry) = map.borrow().get(&surface_key) {
                            if let Some(cb) = &entry.on_title_changed {
                                cb(&title);
                            }
                        }
                    });
                }
            }
            true
        }
        GHOSTTY_ACTION_DESKTOP_NOTIFICATION => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let title_ptr = unsafe { action.action.desktop_notification.title };
                let body_ptr = unsafe { action.action.desktop_notification.body };
                let title = if title_ptr.is_null() {
                    String::new()
                } else {
                    unsafe { std::ffi::CStr::from_ptr(title_ptr) }
                        .to_str()
                        .unwrap_or("")
                        .to_string()
                };
                let body = if body_ptr.is_null() {
                    String::new()
                } else {
                    unsafe { std::ffi::CStr::from_ptr(body_ptr) }
                        .to_str()
                        .unwrap_or("")
                        .to_string()
                };
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&surface_key) {
                        if let Some(cb) = &entry.on_desktop_notification {
                            cb(&title, &body, entry.gl_area.is_focus());
                        }
                    }
                });
            }
            true
        }
        GHOSTTY_ACTION_PWD => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let pwd_ptr = unsafe { action.action.pwd.pwd };
                if !pwd_ptr.is_null() {
                    let pwd = unsafe { std::ffi::CStr::from_ptr(pwd_ptr) }
                        .to_str()
                        .unwrap_or("")
                        .to_string();
                    SURFACE_MAP.with(|map| {
                        if let Some(entry) = map.borrow().get(&surface_key) {
                            if let Some(cb) = &entry.on_pwd_changed {
                                cb(&pwd);
                            }
                        }
                    });
                }
            }
            true
        }
        GHOSTTY_ACTION_RING_BELL => {
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow().get(&surface_key) {
                        if let Some(cb) = &entry.on_bell {
                            cb(entry.gl_area.is_focus());
                        }
                    }
                });
            }
            true
        }
        GHOSTTY_ACTION_SHOW_CHILD_EXITED => {
            // GOTCHA: fires unconditionally on child exit — NOT "close tab now".
            // Returning false lets Ghostty show its in-terminal "process
            // exited" message (with wait-after-command=true the surface stays
            // up until a keypress). Tab removal happens later via
            // close_surface_cb. Do NOT call on_close here for normal tabs — an
            // earlier version did and tabs vanished the instant any agent exited.
            //
            // EXCEPTION: surfaces flagged `auto_close_on_child_exit` (the
            // embedded diff viewer — lazygit) collapse their split the moment
            // their child quits, so pressing `q` in lazygit closes the diff
            // pane. We run `on_close` on idle (it frees this very surface) and
            // return true so ghostty skips the "process exited" message.
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                let auto_close = SURFACE_MAP.with(|map| {
                    map.borrow()
                        .get(&surface_key)
                        .map(|entry| entry.auto_close_on_child_exit)
                        .unwrap_or(false)
                });
                if auto_close {
                    glib::idle_add_local_once(move || {
                        SURFACE_MAP.with(|map| {
                            if let Some(entry) = map.borrow().get(&surface_key) {
                                if let Some(cb) = &entry.on_close {
                                    cb();
                                }
                            }
                        });
                    });
                    return true;
                }
            }
            false
        }
        GHOSTTY_ACTION_COMMAND_FINISHED => {
            // OSC 133;D — command finished (any exit code, incl. SIGINT).
            // Pin-command UI uses this to flip the icon back to "stopped".
            if target.tag == GHOSTTY_TARGET_SURFACE {
                let surface_key = unsafe { target.target.surface } as usize;
                glib::idle_add_local_once(move || {
                    SURFACE_MAP.with(|map| {
                        if let Some(entry) = map.borrow().get(&surface_key) {
                            if let Some(cb) = &entry.on_command_finished {
                                cb();
                            }
                        }
                    });
                });
            }
            true
        }
        GHOSTTY_ACTION_RELOAD_CONFIG => {
            let config = load_ghostty_config();
            match target.tag {
                GHOSTTY_TARGET_APP => unsafe {
                    ghostty_app_update_config(app, config);
                },
                GHOSTTY_TARGET_SURFACE => {
                    let surface = unsafe { target.target.surface };
                    unsafe {
                        ghostty_surface_update_config(surface, config);
                    }
                }
                _ => {}
            }
            unsafe {
                ghostty_config_free(config);
            }
            true
        }
        _ => false,
    }
}

unsafe fn clipboard_surface_from_userdata(userdata: *mut c_void) -> Option<ghostty_surface_t> {
    if userdata.is_null() {
        return None;
    }
    let context = unsafe { &*(userdata as *const ClipboardContext) };
    let surface = context.surface.get();
    if surface.is_null() {
        None
    } else {
        Some(surface)
    }
}

/// Always returns a NUL-terminated CString — None / read failure → empty.
/// Interior NULs are stripped (CString rejects them outright).
fn clipboard_read_text_cstring(text: Option<&str>) -> CString {
    CString::new(text.unwrap_or_default().replace('\0', ""))
        .expect("clipboard text should not contain NUL bytes after replace")
}

/// `ghostty_surface_complete_clipboard_request` dereferences `text` to copy
/// it into the surface — a null pointer would crash. Substitute a static
/// empty-string pointer when needed.
fn clipboard_completion_text_ptr(text: *const c_char) -> *const c_char {
    if text.is_null() {
        EMPTY_CLIPBOARD_TEXT.as_ptr().cast()
    } else {
        text
    }
}

fn surface_is_registered(surface: ghostty_surface_t) -> bool {
    SURFACE_MAP.with(|map| map.borrow().contains_key(&(surface as usize)))
}

/// All clipboard-completion call sites funnel through here. Skips the FFI
/// call if the surface has already been freed (async clipboard reads can
/// outlive their tab) and substitutes an empty pointer for null text.
unsafe fn complete_clipboard_request(
    surface: ghostty_surface_t,
    text: *const c_char,
    state: *mut c_void,
    confirmed: bool,
) {
    if !surface_is_registered(surface) {
        return;
    }

    unsafe {
        ghostty_surface_complete_clipboard_request(
            surface,
            clipboard_completion_text_ptr(text),
            state,
            confirmed,
        );
    }
}

unsafe extern "C" fn ghostty_read_clipboard_cb(
    userdata: *mut c_void,
    clipboard_type: c_int,
    state: *mut c_void,
) {
    let surface_ptr = match unsafe { clipboard_surface_from_userdata(userdata) } {
        Some(surface) => surface,
        None => return,
    };

    let display = match gtk::gdk::Display::default() {
        Some(d) => d,
        None => {
            // Still complete the request — leaving it open would hang ghostty.
            unsafe {
                complete_clipboard_request(surface_ptr, ptr::null(), state, true);
            }
            return;
        }
    };
    let clipboard = clipboard_from_type(&display, clipboard_type);

    clipboard.read_text_async(gtk::gio::Cancellable::NONE, move |result| {
        let text = result.ok().flatten().map(|s| s.to_string());
        let cstr = clipboard_read_text_cstring(text.as_deref());
        unsafe {
            complete_clipboard_request(surface_ptr, cstr.as_ptr(), state, true);
        }
    });
}

fn clipboard_from_type(display: &gtk::gdk::Display, clipboard_type: c_int) -> gtk::gdk::Clipboard {
    if clipboard_type == GHOSTTY_CLIPBOARD_SELECTION {
        display.primary_clipboard()
    } else {
        display.clipboard()
    }
}

fn clipboard_has_text(clipboard: &gtk::gdk::Clipboard) -> bool {
    let formats = clipboard.formats();
    let mime_types = formats.mime_types();
    if clipboard_formats_include_image(mime_types.iter().map(|mime| mime.as_str())) {
        return false;
    }

    clipboard_formats_include_text(
        formats.contains_type(String::static_type()),
        mime_types.iter().map(|mime| mime.as_str()),
    )
}

fn clipboard_formats_include_image<'a>(mime_types: impl IntoIterator<Item = &'a str>) -> bool {
    mime_types
        .into_iter()
        .any(|mime| mime.starts_with("image/"))
}

fn clipboard_has_image_now() -> bool {
    let Some(display) = gtk::gdk::Display::default() else {
        return false;
    };
    let formats = display.clipboard().formats();
    let mime_types = formats.mime_types();
    clipboard_formats_include_image(mime_types.iter().map(|m| m.as_str()))
}

/// Write raw 0x16 to the PTY via the `text:` binding action. Can't use
/// `ghostty_surface_key` — a user `keybind = ctrl+v=paste_from_clipboard`
/// would re-match and the paste no-ops on image clipboards. `text:` bypasses
/// the keybind matcher and skips bracketed-paste wrapping.
fn send_synthetic_ctrl_v(surface: ghostty_surface_t) {
    surface_action(Some(surface), "text:\\x16");
}

fn clipboard_formats_include_text<'a>(
    has_string_type: bool,
    mime_types: impl IntoIterator<Item = &'a str>,
) -> bool {
    if !has_string_type {
        return false;
    }

    mime_types.into_iter().any(|mime| {
        mime.eq_ignore_ascii_case("text/plain")
            || mime.eq_ignore_ascii_case("text/plain;charset=utf-8")
    })
}

unsafe extern "C" fn ghostty_clipboard_has_text_cb(
    _userdata: *mut c_void,
    clipboard_type: c_int,
) -> bool {
    let Some(display) = gtk::gdk::Display::default() else {
        return false;
    };
    let clipboard = clipboard_from_type(&display, clipboard_type);
    clipboard_has_text(&clipboard)
}

unsafe extern "C" fn ghostty_confirm_read_clipboard_cb(
    userdata: *mut c_void,
    text: *const c_char,
    state: *mut c_void,
    _request_type: c_int,
) {
    let surface_ptr = match unsafe { clipboard_surface_from_userdata(userdata) } {
        Some(surface) => surface,
        None => return,
    };
    unsafe {
        complete_clipboard_request(surface_ptr, text, state, true);
    }
}

unsafe extern "C" fn ghostty_write_clipboard_cb(
    userdata: *mut c_void,
    clipboard_type: c_int,
    contents: *const ghostty_clipboard_content_s,
    count: usize,
    _confirm: bool,
) {
    if count == 0 || contents.is_null() {
        return;
    }

    let content = unsafe { &*contents };
    if content.data.is_null() {
        return;
    }
    let text = unsafe { std::ffi::CStr::from_ptr(content.data) }
        .to_str()
        .unwrap_or("")
        .to_string();

    let display = match gtk::gdk::Display::default() {
        Some(d) => d,
        None => return,
    };

    let clipboard = if clipboard_type == GHOSTTY_CLIPBOARD_SELECTION {
        display.primary_clipboard()
    } else {
        display.clipboard()
    };
    clipboard.set_text(&text);

    // Mirror to the other clipboard for convenience.
    if clipboard_type == GHOSTTY_CLIPBOARD_SELECTION {
        display.clipboard().set_text(&text);
    } else {
        display.primary_clipboard().set_text(&text);
    }

    let surface_key = match unsafe { clipboard_surface_from_userdata(userdata) } {
        Some(surface) => surface as usize,
        None => return,
    };
    SURFACE_MAP.with(|map| {
        if let Some(entry) = map.borrow().get(&surface_key) {
            show_clipboard_toast(&entry.toast_overlay);
        }
    });
}

unsafe extern "C" fn ghostty_close_surface_cb(userdata: *mut c_void, _process_alive: bool) {
    let Some(surface_key) =
        (unsafe { clipboard_surface_from_userdata(userdata) }).map(|surface| surface as usize)
    else {
        return;
    };
    glib::idle_add_local_once(move || {
        SURFACE_MAP.with(|map| {
            if let Some(entry) = map.borrow().get(&surface_key) {
                if let Some(cb) = &entry.on_close {
                    cb();
                }
            }
        });
    });
}

pub struct TerminalCallbacks {
    pub on_title_changed: Box<TitleChangedCallback>,
    pub on_pwd_changed: Box<PwdChangedCallback>,
    pub on_desktop_notification: Box<DesktopNotificationCallback>,
    pub on_bell: Box<BellCallback>,
    pub on_close: Box<VoidCallback>,
    /// OSC 133;D — pin-command UI flips icon back to stopped.
    pub on_command_finished: Box<VoidCallback>,
    /// Plain Enter (no mods). Paired optimistically with `on_command_finished`:
    /// any Enter flips pin-command icon green, finish flips it back. Empty
    /// Enter at a prompt skips OSC 133;D in bash, so icon may stay green
    /// until next real command — acceptable.
    pub on_user_enter: Box<VoidCallback>,
    pub on_open_browser_here: Box<VoidCallback>,
    pub on_split_right: Box<VoidCallback>,
    pub on_split_down: Box<VoidCallback>,
    pub on_open_keybinds: Box<WidgetCallback>,
}

pub struct TerminalOptions {
    pub hover_focus: Rc<dyn Fn() -> bool>,
    pub saved_font_size: Option<f32>,
    /// Identity env vars to expose to the spawned shell — `LIMUX_TAB_ID`,
    /// `LIMUX_WORKSPACE_ID`, `LIMUX_SURFACE_ID`, `LIMUX_PANE_ID`,
    /// `LIMUX_SOCKET`. Built per-tab in `pane::add_terminal_tab_inner`.
    /// Upstream `1295d12`.
    pub extra_env: Vec<(String, String)>,
    pub command: Option<String>,
    /// When true, the surface collapses itself the instant its child process
    /// exits (via `on_close`) instead of showing ghostty's "process exited"
    /// message. Used by the embedded diff viewer (lazygit) so quitting it (`q`)
    /// closes the split. Normal terminal/agent tabs leave this false.
    pub close_on_child_exit: bool,
}

pub(crate) fn default_font_size() -> f32 {
    use std::sync::OnceLock;
    static SIZE: OnceLock<f32> = OnceLock::new();
    *SIZE.get_or_init(crate::ghostty_config::read_font_size)
}

/// Returns an Overlay (GLArea + toast layer) for embedding in the pane.
pub fn create_terminal(
    working_directory: Option<&str>,
    options: TerminalOptions,
    callbacks: TerminalCallbacks,
) -> TerminalWidget {
    let gl_area = gtk::GLArea::new();
    gl_area.set_hexpand(true);
    gl_area.set_vexpand(true);
    // auto_render=true forces GTK to keep the GLArea's FBO sized to the
    // current allocation; with false the FBO can stay at the initial size.
    gl_area.set_auto_render(true);
    gl_area.set_focusable(true);
    gl_area.set_can_focus(true);
    // The surface-aware connect_map below replaces a former unconditional
    // queue_render: after a split rebuild the surface needs its size /
    // scale re-applied, not just a render.

    let wd = working_directory.map(|s| s.to_string());
    let saved_font_size = options.saved_font_size;
    let hover_focus = options.hover_focus;
    let extra_env = options.extra_env.clone();
    let resume_command = options.command.clone();
    let close_on_child_exit = options.close_on_child_exit;
    let callbacks = Rc::new(RefCell::new(callbacks));
    let surface_cell: Rc<RefCell<Option<ghostty_surface_t>>> = Rc::new(RefCell::new(None));
    let pending_actions: Rc<RefCell<Vec<PendingSurfaceAction>>> = Rc::new(RefCell::new(Vec::new()));
    let had_focus = Rc::new(Cell::new(false));
    let clipboard_context_cell: Rc<Cell<*mut ClipboardContext>> =
        Rc::new(Cell::new(ptr::null_mut()));

    // Overlay created early so closures can capture it for toasts.
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&gl_area));
    overlay.set_hexpand(true);
    overlay.set_vexpand(true);

    let search_entry = gtk::SearchEntry::builder()
        .hexpand(true)
        .placeholder_text("Find in terminal")
        .build();
    let search_bar = gtk::SearchBar::new();
    search_bar.set_show_close_button(true);
    search_bar.connect_entry(&search_entry);
    search_bar.set_child(Some(&search_entry));
    search_bar.set_valign(gtk::Align::Start);
    search_bar.set_halign(gtk::Align::Fill);
    search_bar.set_margin_top(8);
    search_bar.set_margin_start(8);
    search_bar.set_margin_end(8);
    overlay.add_overlay(&search_bar);

    let im_context = gtk::IMMulticontext::new();
    im_context.set_client_widget(Some(&gl_area));
    im_context.set_use_preedit(true);
    let ime_state = Rc::new(RefCell::new(TerminalImeState::default()));

    let handle = TerminalHandle {
        surface_cell: surface_cell.clone(),
        gl_area: gl_area.clone(),
        search_bar: search_bar.clone(),
        search_entry: search_entry.clone(),
        callbacks: callbacks.clone(),
        pending_actions: pending_actions.clone(),
    };

    {
        let surface_cell = surface_cell.clone();
        gl_area.connect_map(move |gl_area| {
            if let Some(surface) = *surface_cell.borrow() {
                refresh_realized_surface_display(surface, gl_area);
            } else {
                gl_area.queue_render();
            }
        });
    }

    {
        let handle = handle.clone();
        search_entry.connect_search_changed(move |entry| {
            handle.apply_search_query(entry.text().as_str());
        });
    }
    {
        let handle = handle.clone();
        search_entry.connect_stop_search(move |_| {
            handle.hide_find();
        });
    }
    {
        let surface_cell = surface_cell.clone();
        let im_context = im_context.clone();
        let im_context_for_signal = im_context.clone();
        let ime_state = ime_state.clone();
        im_context_for_signal.connect_preedit_changed(move |_| {
            ime_state.borrow_mut().preedit_changed();
            update_ghostty_preedit(&surface_cell, &im_context);
        });
    }
    {
        let surface_cell = surface_cell.clone();
        let ime_state = ime_state.clone();
        im_context.connect_preedit_end(move |_| {
            ime_state.borrow_mut().preedit_ended();
            let Some(surface) = *surface_cell.borrow() else {
                return;
            };
            clear_ghostty_preedit(surface);
        });
    }
    {
        let surface_cell = surface_cell.clone();
        let ime_state = ime_state.clone();
        im_context.connect_commit(move |_, text| {
            let Some(surface) = *surface_cell.borrow() else {
                return;
            };

            match ime_state.borrow_mut().commit_text(text) {
                ImeCommitOutcome::BufferForKeyEvent => {}
                ImeCommitOutcome::CommitDirectly(text) => {
                    clear_ghostty_preedit(surface);
                    send_committed_text(surface, &text);
                }
            }
        });
    }

    {
        let gl = gl_area.clone();
        let overlay_for_map = overlay.clone();
        let surface_cell = surface_cell.clone();
        let callbacks = callbacks.clone();
        let had_focus = had_focus.clone();
        let clipboard_context_cell = clipboard_context_cell.clone();
        let extra_env = extra_env.clone();
        let resume_command = resume_command.clone();
        let pending_actions_for_realize = pending_actions.clone();
        gl_area.connect_realize(move |gl_area| {
            gl_area.make_current();
            if let Some(err) = gl_area.error() {
                eprintln!("limux: GLArea error after make_current: {err}");
                return;
            }

            // Surface already exists → reparenting from a split. Rebind GL
            // renderer to the new context, preserve terminal/pty state.
            if let Some(surface) = *surface_cell.borrow() {
                refresh_realized_surface_display(surface, gl_area);
                // Defer one more render — the size/scale may settle on
                // the next idle tick once GTK finishes mapping the new
                // parent (upstream `00d485a`).
                let gl_area = gl_area.clone();
                glib::idle_add_local_once(move || {
                    gl_area.queue_render();
                });
                return;
            }

            let app = ghostty_app();
            let mut config = unsafe { ghostty_surface_config_new() };
            let clipboard_context = Box::into_raw(Box::new(ClipboardContext {
                surface: Cell::new(ptr::null_mut()),
            }));
            config.platform_tag = GHOSTTY_PLATFORM_LINUX;
            config.platform = ghostty_platform_u {
                linux: ghostty_platform_linux_s {
                    reserved: ptr::null_mut(),
                },
            };
            config.userdata = clipboard_context.cast();

            let scale = gl_area.scale_factor() as f64;
            config.scale_factor = scale;
            config.context = GHOSTTY_SURFACE_CONTEXT_WINDOW;

            let c_wd = wd.as_ref().and_then(|s| CString::new(s.as_str()).ok());
            if let Some(ref cwd) = c_wd {
                config.working_directory = cwd.as_ptr();
            }

            // FFI lifetime: `config.command` is stored as a shallow slice and
            // used later by the io thread when it spawns the child — long
            // after `ghostty_surface_new` returns. Dropping the CString early
            // = use-after-free (ghostty execs random bytes). Leak it; cost is
            // a few bytes per tab. (`config.env_vars` IS copied — see below.)
            if let Some(ref cmd_str) = resume_command {
                if let Ok(c_command) = CString::new(cmd_str.as_str()) {
                    let leaked: &'static CStr = Box::leak(c_command.into_boxed_c_str());
                    config.command = leaked.as_ptr();
                }
            }

            // Stamp identity env vars (LIMUX_TAB_ID, LIMUX_WORKSPACE_ID,
            // LIMUX_SURFACE_ID, LIMUX_PANE_ID, LIMUX_SOCKET) onto the
            // spawned shell. Built per-tab in pane.rs and passed through
            // `extra_env`. Safe to drop after `ghostty_surface_new`:
            // Ghostty dupeZ-copies keys/values into its arena
            // (embedded.zig:580), unlike `config.command` above.
            let env_keepalive: Vec<(CString, CString)> = extra_env
                .iter()
                .filter_map(|(k, v)| {
                    match (CString::new(k.as_str()), CString::new(v.as_str())) {
                        (Ok(k_c), Ok(v_c)) => Some((k_c, v_c)),
                        _ => None,
                    }
                })
                .collect();
            let mut env_ffi: Vec<ghostty_env_var_s> = env_keepalive
                .iter()
                .map(|(k, v)| ghostty_env_var_s {
                    key: k.as_ptr(),
                    value: v.as_ptr(),
                })
                .collect();
            if !env_ffi.is_empty() {
                config.env_vars = env_ffi.as_mut_ptr();
                config.env_var_count = env_ffi.len();
            }

            let surface = unsafe { ghostty_surface_new(app, &config) };
            drop(env_ffi);
            drop(env_keepalive);
            if surface.is_null() {
                unsafe {
                    drop(Box::from_raw(clipboard_context));
                }
                eprintln!("limux: failed to create ghostty surface");
                return;
            }
            unsafe {
                (*clipboard_context).surface.set(surface);
                ghostty_surface_set_color_scheme(surface, current_ghostty_color_scheme());
            }
            clipboard_context_cell.set(clipboard_context);

            if let Some(size) = saved_font_size {
                let action = format!("set_font_size:{size}");
                unsafe {
                    ghostty_surface_binding_action(
                        surface,
                        action.as_ptr() as *const c_char,
                        action.len(),
                    );
                }
            }

            // GLArea gives unscaled CSS pixels; Ghostty scales via content_scale.
            let alloc = gl_area.allocation();
            let w = alloc.width() as u32;
            let h = alloc.height() as u32;
            if w > 0 && h > 0 {
                refresh_surface_display(surface, gl_area);
            }

            let surface_key = surface as usize;
            SURFACE_MAP.with(|map| {
                map.borrow_mut().insert(
                    surface_key,
                    SurfaceEntry {
                        gl_area: gl.clone(),
                        toast_overlay: overlay_for_map.clone(),
                        on_title_changed: Some(Box::new({
                            let cb = callbacks.clone();
                            move |title| {
                                let callbacks = cb.borrow();
                                (callbacks.on_title_changed)(title);
                            }
                        })),
                        on_pwd_changed: Some(Box::new({
                            let cb = callbacks.clone();
                            move |pwd| {
                                let callbacks = cb.borrow();
                                (callbacks.on_pwd_changed)(pwd);
                            }
                        })),
                        on_desktop_notification: Some(Box::new({
                            let cb = callbacks.clone();
                            move |title, body, source_focused| {
                                let callbacks = cb.borrow();
                                (callbacks.on_desktop_notification)(
                                    title,
                                    body,
                                    source_focused,
                                );
                            }
                        })),
                        on_bell: Some(Box::new({
                            let cb = callbacks.clone();
                            move |source_focused| {
                                let callbacks = cb.borrow();
                                (callbacks.on_bell)(source_focused);
                            }
                        })),
                        on_close: Some(Box::new({
                            let cb = callbacks.clone();
                            move || {
                                let callbacks = cb.borrow();
                                (callbacks.on_close)();
                            }
                        })),
                        on_command_finished: Some(Box::new({
                            let cb = callbacks.clone();
                            move || {
                                let callbacks = cb.borrow();
                                (callbacks.on_command_finished)();
                            }
                        })),
                        auto_close_on_child_exit: close_on_child_exit,
                        clipboard_context,
                    },
                );
            });

            *surface_cell.borrow_mut() = Some(surface);

            unsafe {
                ghostty_surface_set_focus(surface, true);
            }

            // Replay anything that was queued before the surface existed —
            // pinned-with-command tabs restored from session.json get hit by
            // workspace Run-pinned or middle-click Run/Stop while the GLArea
            // is still unrealized. The handle's run_shell_command /
            // interrupt_foreground push into this queue when surface_cell is
            // empty; we drain it here once the surface is live.
            drain_pending_surface_actions(surface, &pending_actions_for_realize);

            request_terminal_focus(gl_area, &had_focus);
        });
    }

    {
        let surface_cell = surface_cell.clone();
        gl_area.connect_render(move |_gl_area, _context| {
            if let Some(surface) = *surface_cell.borrow() {
                unsafe { ghostty_surface_draw(surface) };
            }
            glib::Propagation::Stop
        });
    }

    // queue_render only: drawing here would use the stale GL viewport
    // (GTK sets the new one when the render signal fires).
    {
        let surface_cell = surface_cell.clone();
        let gl_for_resize = gl_area.clone();
        let had_focus = had_focus.clone();
        gl_area.connect_resize(move |gl_area, width, height| {
            if let Some(surface) = *surface_cell.borrow() {
                let w = width as u32;
                let h = height as u32;
                if w > 0 && h > 0 {
                    refresh_surface_display(surface, gl_area);
                }
            }

            if had_focus.get() {
                let gl_for_focus = gl_for_resize.clone();
                glib::idle_add_local_once(move || {
                    gl_for_focus.grab_focus();
                });
            }
        });
    }

    // Key events: Ghostty uses `text` for character input and `keycode` for
    // bindings. Do NOT use ghostty_surface_text() for regular typing — that
    // path is treated as paste and triggers "pasting..." UI in apps.
    {
        let sc_press = surface_cell.clone();
        let sc_release = surface_cell.clone();
        let im_context_press = im_context.clone();
        let im_context_release = im_context.clone();
        let ime_state_press = ime_state.clone();
        let ime_state_release = ime_state.clone();
        let callbacks_for_press = callbacks.clone();
        let key_controller = gtk::EventControllerKey::new();
        key_controller.connect_key_pressed(move |ctrl, keyval, keycode, modifier| {
            if let Some(surface) = *sc_press.borrow() {
                let current_event = ctrl
                    .current_event()
                    .and_then(|event| event.downcast::<gtk::gdk::KeyEvent>().ok());
                let widget = ctrl.widget();
                let fallback_text = key_event_text(keyval);

                if let Some(current_event) = current_event.as_ref() {
                    {
                        let mut ime_state = ime_state_press.borrow_mut();
                        ime_state.begin_key_event();
                    }

                    update_ime_cursor_location(surface, &im_context_press);
                    let im_handled = im_context_press.filter_keypress(current_event);
                    let filter_outcome = {
                        let ime_state = ime_state_press.borrow();
                        ime_state.filter_outcome(im_handled)
                    };
                    if filter_outcome == ImeFilterOutcome::ConsumeForIme {
                        ime_state_press.borrow_mut().finish_key_event();
                        return glib::Propagation::Stop;
                    }
                }

                let mut event = translate_key_event(
                    GHOSTTY_ACTION_PRESS,
                    widget.as_ref(),
                    current_event.as_ref(),
                    keyval,
                    keycode,
                    modifier,
                );
                let c_text = ime_state_press.borrow_mut().take_event_text(fallback_text);
                if let Some(ref ct) = c_text {
                    event.text = ct.as_ptr();
                }

                let consumed = unsafe { ghostty_surface_key(surface, event) };
                if consumed && ime_state_press.borrow().composing {
                    im_context_press.reset();
                    clear_ghostty_preedit(surface);
                }
                ime_state_press.borrow_mut().finish_key_event();
                // Plain (or shift+) Enter only — Ctrl/Alt/Meta+Enter chords
                // are app shortcuts and shouldn't flip the pin-command icon.
                let is_enter = matches!(
                    keyval,
                    gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter
                );
                let only_shift_or_none = (modifier
                    & !gtk::gdk::ModifierType::SHIFT_MASK)
                    .is_empty();
                if is_enter && only_shift_or_none {
                    let callbacks = callbacks_for_press.borrow();
                    (callbacks.on_user_enter)();
                }
                if consumed {
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });

        key_controller.connect_key_released(move |ctrl, keyval, keycode, modifier| {
            if let Some(surface) = *sc_release.borrow() {
                let current_event = ctrl
                    .current_event()
                    .and_then(|event| event.downcast::<gtk::gdk::KeyEvent>().ok());
                let widget = ctrl.widget();

                if let Some(current_event) = current_event.as_ref() {
                    {
                        let mut ime_state = ime_state_release.borrow_mut();
                        ime_state.begin_key_event();
                    }

                    update_ime_cursor_location(surface, &im_context_release);
                    let im_handled = im_context_release.filter_keypress(current_event);
                    let filter_outcome = {
                        let ime_state = ime_state_release.borrow();
                        ime_state.filter_outcome(im_handled)
                    };
                    if filter_outcome == ImeFilterOutcome::ConsumeForIme {
                        ime_state_release.borrow_mut().finish_key_event();
                        return;
                    }
                }

                let event = translate_key_event(
                    GHOSTTY_ACTION_RELEASE,
                    widget.as_ref(),
                    current_event.as_ref(),
                    keyval,
                    keycode,
                    modifier,
                );
                unsafe { ghostty_surface_key(surface, event) };
                ime_state_release.borrow_mut().finish_key_event();
            }
        });

        gl_area.add_controller(key_controller);
    }

    // Mouse buttons + click-to-focus. Right-click is handled separately.
    {
        let surface_cell = surface_cell.clone();
        let click = gtk::GestureClick::new();
        click.set_button(0); // all buttons
        let sc = surface_cell.clone();
        let gl_for_focus = gl_area.clone();
        let had_focus = had_focus.clone();
        click.connect_pressed(move |gesture, _n, x, y| {
            let btn = gesture.current_button();
            request_terminal_focus(&gl_for_focus, &had_focus);
            if btn == 3 {
                return;
            }
            if let Some(surface) = *sc.borrow() {
                let button = match btn {
                    1 => GHOSTTY_MOUSE_LEFT,
                    2 => GHOSTTY_MOUSE_MIDDLE,
                    _ => GHOSTTY_MOUSE_UNKNOWN,
                };
                let mods = translate_mouse_mods(gesture.current_event_state());
                unsafe {
                    ghostty_surface_mouse_pos(surface, x, y, mods);
                    ghostty_surface_mouse_button(surface, GHOSTTY_MOUSE_PRESS, button, mods);
                }
            }
        });
        let sc2 = surface_cell.clone();
        click.connect_released(move |gesture, _n, x, y| {
            let btn = gesture.current_button();
            if btn == 3 {
                return;
            }
            if let Some(surface) = *sc2.borrow() {
                let button = match btn {
                    1 => GHOSTTY_MOUSE_LEFT,
                    2 => GHOSTTY_MOUSE_MIDDLE,
                    _ => GHOSTTY_MOUSE_UNKNOWN,
                };
                let mods = translate_mouse_mods(gesture.current_event_state());
                unsafe {
                    ghostty_surface_mouse_pos(surface, x, y, mods);
                    ghostty_surface_mouse_button(surface, GHOSTTY_MOUSE_RELEASE, button, mods);
                }
            }
        });
        gl_area.add_controller(click);
    }

    {
        let sc = surface_cell.clone();
        let callbacks = callbacks.clone();
        let gl = gl_area.clone();
        let right_click = gtk::GestureClick::new();
        right_click.set_button(3);
        right_click.connect_pressed(move |gesture, _n, x, y| {
            let surface = *sc.borrow();
            show_terminal_context_menu(&gl, surface, &callbacks, x, y);
            gesture.set_state(gtk::EventSequenceState::Claimed);
        });
        gl_area.add_controller(right_click);
    }

    {
        let surface_cell = surface_cell.clone();
        let surface_cell_for_enter = surface_cell.clone();
        let gl_for_focus = gl_area.clone();
        let had_focus = had_focus.clone();
        let motion = gtk::EventControllerMotion::new();
        motion.connect_enter(move |ctrl, x, y| {
            if (hover_focus)() {
                // Focus-follows-mouse (Hyprland/Omarchy style).
                request_terminal_focus(&gl_for_focus, &had_focus);
            }

            if let Some(surface) = *surface_cell_for_enter.borrow() {
                let mods = translate_mouse_mods(ctrl.current_event_state());
                unsafe { ghostty_surface_mouse_pos(surface, x, y, mods) };
            }
        });
        let surface_cell = surface_cell.clone();
        motion.connect_motion(move |ctrl, x, y| {
            if let Some(surface) = *surface_cell.borrow() {
                let mods = translate_mouse_mods(ctrl.current_event_state());
                unsafe { ghostty_surface_mouse_pos(surface, x, y, mods) };
            }
        });
        gl_area.add_controller(motion);
    }

    {
        let surface_cell = surface_cell.clone();
        let scroll = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::BOTH_AXES | gtk::EventControllerScrollFlags::DISCRETE,
        );
        scroll.connect_scroll(move |ctrl, dx, dy| {
            if let Some(surface) = *surface_cell.borrow() {
                let mods = translate_mouse_mods(ctrl.current_event_state());
                // GTK and Ghostty use opposite scroll conventions.
                unsafe { ghostty_surface_mouse_scroll(surface, -dx, -dy, mods) };
            }
            glib::Propagation::Stop
        });
        gl_area.add_controller(scroll);
    }

    {
        let surface_cell = surface_cell.clone();
        let had_focus_enter = had_focus.clone();
        let had_focus_leave = had_focus.clone();
        let im_context_enter = im_context.clone();
        let im_context_leave = im_context.clone();
        let focus_ctrl = gtk::EventControllerFocus::new();
        let sc = surface_cell.clone();
        focus_ctrl.connect_enter(move |_| {
            had_focus_enter.set(true);
            im_context_enter.focus_in();
            if let Some(surface) = *sc.borrow() {
                unsafe { ghostty_surface_set_focus(surface, true) };
            }
        });
        focus_ctrl.connect_leave(move |_| {
            had_focus_leave.set(false);
            im_context_leave.focus_out();
            if let Some(surface) = *surface_cell.borrow() {
                unsafe { ghostty_surface_set_focus(surface, false) };
            }
        });
        gl_area.add_controller(focus_ctrl);
    }

    // File drop: paste shell-escaped paths from a file manager.
    {
        let surface_cell = surface_cell.clone();
        let drop_target = gtk::DropTarget::new(
            gtk::gdk::FileList::static_type(),
            gtk::gdk::DragAction::COPY,
        );
        drop_target.connect_drop(move |_target, value, _x, _y| {
            let Some(surface) = *surface_cell.borrow() else {
                return false;
            };
            let Ok(file_list) = value.get::<gtk::gdk::FileList>() else {
                return false;
            };
            let Some(text) = dropped_file_text(&file_list) else {
                return false;
            };

            unsafe {
                ghostty_surface_text(surface, text.as_ptr(), text.as_bytes().len());
            }
            true
        });
        gl_area.add_controller(drop_target);
    }

    // Unrealize: drop GL resources but keep the surface (and pty) alive —
    // GTK unrealizes during split reparenting. realize recreates GL state.
    {
        let surface_cell = surface_cell.clone();
        gl_area.connect_unrealize(move |gl_area| {
            if let Some(surface) = *surface_cell.borrow() {
                gl_area.make_current();
                unsafe { ghostty_surface_display_unrealized(surface) };
            }
        });
    }

    // Final cleanup — only fires when the widget is actually destroyed.
    {
        let surface_cell = surface_cell.clone();
        let clipboard_context_cell = clipboard_context_cell.clone();
        let im_context = im_context.clone();
        overlay.connect_destroy(move |_| {
            im_context.set_client_widget(gtk::Widget::NONE);
            if let Some(surface) = surface_cell.borrow_mut().take() {
                let surface_key = surface as usize;
                SURFACE_MAP.with(|map| {
                    if let Some(entry) = map.borrow_mut().remove(&surface_key) {
                        unsafe {
                            drop(Box::from_raw(entry.clipboard_context));
                        }
                    }
                });
                unsafe { ghostty_surface_free(surface) };
            } else {
                let clipboard_context = clipboard_context_cell.replace(ptr::null_mut());
                if !clipboard_context.is_null() {
                    unsafe {
                        drop(Box::from_raw(clipboard_context));
                    }
                }
            }
        });
    }

    TerminalWidget { overlay, handle }
}

/// Send a binding action to every live surface.
pub(crate) fn broadcast_binding_action(action: &str) {
    SURFACE_MAP.with(|map| {
        for &key in map.borrow().keys() {
            let surface = key as ghostty_surface_t;
            unsafe {
                ghostty_surface_binding_action(
                    surface,
                    action.as_ptr() as *const c_char,
                    action.len(),
                );
            }
        }
    });
}

fn surface_action(surface: Option<ghostty_surface_t>, action: &str) {
    if let Some(surface) = surface {
        unsafe {
            ghostty_surface_binding_action(surface, action.as_ptr() as *const c_char, action.len());
        }
    }
}

fn show_terminal_context_menu(
    gl_area: &gtk::GLArea,
    surface: Option<ghostty_surface_t>,
    callbacks: &Rc<RefCell<TerminalCallbacks>>,
    x: f64,
    y: f64,
) {
    let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    menu_box.set_margin_top(4);
    menu_box.set_margin_bottom(4);
    menu_box.set_margin_start(4);
    menu_box.set_margin_end(4);

    let has_selection = surface
        .map(|s| unsafe { ghostty_surface_has_selection(s) })
        .unwrap_or(false);

    let items: Vec<(&str, bool)> = vec![
        ("Copy", has_selection),
        ("Paste", true),
        ("---", false),
        ("Browser", true),
        ("Split Right", true),
        ("Split Down", true),
        ("Keybinds", true),
        ("---", false),
        ("Clear", true),
    ];

    for (label, enabled) in &items {
        if *label == "---" {
            let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
            sep.set_margin_top(4);
            sep.set_margin_bottom(4);
            menu_box.append(&sep);
            continue;
        }

        let btn = gtk::Button::with_label(label);
        btn.add_css_class("flat");
        btn.set_sensitive(*enabled);
        btn.set_halign(gtk::Align::Fill);
        if let Some(lbl) = btn.child().and_then(|c| c.downcast::<gtk::Label>().ok()) {
            lbl.set_xalign(0.0);
        }
        menu_box.append(&btn);
    }

    let popover = gtk::Popover::new();
    popover.set_child(Some(&menu_box));
    popover.set_parent(gl_area);
    popover.set_has_arrow(false);
    popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));

    let mut child = menu_box.first_child();
    while let Some(widget) = child {
        if let Some(btn) = widget.downcast_ref::<gtk::Button>() {
            let label = btn.label().unwrap_or_default().to_string();
            let pop = popover.clone();
            let cb = callbacks.clone();
            let gl_area = gl_area.clone();

            btn.connect_clicked(move |_| {
                pop.popdown();
                match label.as_str() {
                    "Copy" => surface_action(surface, "copy_to_clipboard"),
                    "Paste" => {
                        if clipboard_has_image_now() {
                            if let Some(s) = surface {
                                send_synthetic_ctrl_v(s);
                            }
                        } else {
                            surface_action(surface, "paste_from_clipboard");
                        }
                    }
                    "Browser" => {
                        let callbacks = cb.borrow();
                        (callbacks.on_open_browser_here)();
                    }
                    "Split Right" => {
                        let callbacks = cb.borrow();
                        (callbacks.on_split_right)();
                    }
                    "Split Down" => {
                        let callbacks = cb.borrow();
                        (callbacks.on_split_down)();
                    }
                    "Keybinds" => {
                        let anchor: gtk::Widget = gl_area.clone().upcast();
                        let cb = cb.clone();
                        glib::timeout_add_local_once(Duration::from_millis(80), move || {
                            let callbacks = cb.borrow();
                            (callbacks.on_open_keybinds)(&anchor);
                        });
                    }
                    "Clear" => surface_action(surface, "clear_screen"),
                    _ => {}
                }
            });
        }
        child = widget.next_sibling();
    }

    {
        popover.connect_closed(move |p| {
            p.unparent();
        });
    }

    popover.popup();
}

fn translate_key_event(
    action: c_int,
    widget: Option<&gtk::Widget>,
    key_event: Option<&gtk::gdk::KeyEvent>,
    keyval: gtk::gdk::Key,
    keycode: u32,
    modifier: gtk::gdk::ModifierType,
) -> ghostty_input_key_s {
    let mut mods: c_int = GHOSTTY_MODS_NONE;
    if modifier.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
        mods |= GHOSTTY_MODS_SHIFT;
    }
    if modifier.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
        mods |= GHOSTTY_MODS_CTRL;
    }
    if modifier.contains(gtk::gdk::ModifierType::ALT_MASK) {
        mods |= GHOSTTY_MODS_ALT;
    }
    if modifier.contains(gtk::gdk::ModifierType::SUPER_MASK) {
        mods |= GHOSTTY_MODS_SUPER;
    }

    let unshifted = widget
        .zip(key_event)
        .and_then(|(widget, key_event)| keyval_unicode_unshifted(widget, key_event, keycode))
        .unwrap_or_else(|| fallback_unshifted_codepoint(keyval));

    let consumed = key_event
        .map(translate_consumed_mods)
        .unwrap_or_else(|| fallback_consumed_mods(keyval, modifier));

    ghostty_input_key_s {
        action,
        mods,
        consumed_mods: consumed,
        keycode,
        text: ptr::null(),
        unshifted_codepoint: unshifted,
        composing: false,
    }
}

fn key_event_text(keyval: gtk::gdk::Key) -> Option<CString> {
    let ch = keyval.to_unicode()?;
    if ch.is_control() {
        return None;
    }

    let mut buf = [0u8; 4];
    let s = ch.encode_utf8(&mut buf);
    CString::new(s.as_bytes()).ok()
}

fn keyval_unicode_unshifted(
    widget: &gtk::Widget,
    key_event: &gtk::gdk::KeyEvent,
    keycode: u32,
) -> Option<u32> {
    widget
        .display()
        .map_keycode(keycode)
        .and_then(|entries| {
            entries
                .into_iter()
                .find(|(keymap_key, _)| {
                    keymap_key.group() == key_event.layout() as i32 && keymap_key.level() == 0
                })
                .and_then(|(_, key)| key.to_unicode())
        })
        .map(|ch| ch as u32)
        .filter(|codepoint| *codepoint != 0)
}

fn translate_consumed_mods(key_event: &gtk::gdk::KeyEvent) -> c_int {
    let consumed = key_event.consumed_modifiers() & gtk::gdk::MODIFIER_MASK;
    translate_mouse_mods(consumed)
}

fn fallback_consumed_mods(keyval: gtk::gdk::Key, modifier: gtk::gdk::ModifierType) -> c_int {
    let mut consumed: c_int = GHOSTTY_MODS_NONE;
    if modifier.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
        let shifted = keyval.to_unicode().map(|c| c as u32).unwrap_or(0);
        let unshifted = fallback_unshifted_codepoint(keyval);
        if shifted != 0 && shifted != unshifted {
            consumed |= GHOSTTY_MODS_SHIFT;
        }
    }
    consumed
}

fn fallback_unshifted_codepoint(keyval: gtk::gdk::Key) -> u32 {
    match keyval.to_unicode() {
        Some('!') => '1' as u32,
        Some('@') => '2' as u32,
        Some('#') => '3' as u32,
        Some('$') => '4' as u32,
        Some('%') => '5' as u32,
        Some('^') => '6' as u32,
        Some('&') => '7' as u32,
        Some('*') => '8' as u32,
        Some('(') => '9' as u32,
        Some(')') => '0' as u32,
        Some('_') => '-' as u32,
        Some('+') => '=' as u32,
        Some('{') => '[' as u32,
        Some('}') => ']' as u32,
        Some('|') => '\\' as u32,
        Some(':') => ';' as u32,
        Some('"') => '\'' as u32,
        Some('<') => ',' as u32,
        Some('>') => '.' as u32,
        Some('?') => '/' as u32,
        Some('~') => '`' as u32,
        Some(ch) => ch.to_lowercase().next().map(|c| c as u32).unwrap_or(0),
        None => 0,
    }
}

fn show_clipboard_toast(overlay: &gtk::Overlay) {
    let toast = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    toast.set_halign(gtk::Align::Center);
    toast.set_valign(gtk::Align::End);
    toast.set_margin_bottom(12);

    let provider = gtk::CssProvider::new();
    provider.load_from_data(
        "box.limux-toast { \
            background: rgba(45, 45, 45, 0.95); \
            color: white; \
            border-radius: 6px; \
            padding: 6px 14px; \
            font-size: 12px; \
        } \
        box.limux-toast label { color: white; } \
        box.limux-toast button { \
            color: rgba(255,255,255,0.5); \
            border: none; \
            background: none; \
            min-height: 0; min-width: 0; \
            padding: 0 2px; \
        } \
        box.limux-toast button:hover { color: white; }",
    );
    gtk::style_context_add_provider_for_display(
        &gtk::gdk::Display::default().expect("display"),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    toast.add_css_class("limux-toast");
    let label = gtk::Label::new(Some("Copied to clipboard"));
    let close_btn = gtk::Button::with_label("\u{00D7}");
    toast.append(&label);
    toast.append(&close_btn);
    toast.set_can_target(false);

    overlay.add_overlay(&toast);

    {
        let t = toast.clone();
        let o = overlay.clone();
        close_btn.set_can_target(true);
        close_btn.connect_clicked(move |_| {
            o.remove_overlay(&t);
        });
    }

    // Auto-dismiss after 2s.
    {
        let t = toast.clone();
        let o = overlay.clone();
        glib::timeout_add_local_once(std::time::Duration::from_secs(2), move || {
            if t.parent().is_some() {
                o.remove_overlay(&t);
            }
        });
    }
}

fn dropped_file_text(file_list: &gtk::gdk::FileList) -> Option<CString> {
    shell_escape_joined_bytes(
        file_list
            .files()
            .iter()
            .filter_map(|file| file.path())
            .map(|path| path.into_os_string().into_vec()),
    )
}

/// Bash-quote so paths can be pasted without sending raw control bytes.
fn shell_escape_bytes(s: &[u8]) -> Vec<u8> {
    Bash::quote_vec(s)
}

fn shell_escape_joined_bytes<I, B>(paths: I) -> Option<CString>
where
    I: IntoIterator<Item = B>,
    B: AsRef<[u8]>,
{
    let mut text = Vec::new();

    for path in paths {
        if !text.is_empty() {
            text.push(b' ');
        }
        text.extend(shell_escape_bytes(path.as_ref()));
    }

    if text.is_empty() {
        return None;
    }

    CString::new(text).ok()
}

fn translate_mouse_mods(state: gtk::gdk::ModifierType) -> c_int {
    let mut mods: c_int = GHOSTTY_MODS_NONE;
    if state.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
        mods |= GHOSTTY_MODS_SHIFT;
    }
    if state.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
        mods |= GHOSTTY_MODS_CTRL;
    }
    if state.contains(gtk::gdk::ModifierType::ALT_MASK) {
        mods |= GHOSTTY_MODS_ALT;
    }
    if state.contains(gtk::gdk::ModifierType::SUPER_MASK) {
        mods |= GHOSTTY_MODS_SUPER;
    }
    mods
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_dark_mode_to_ghostty_color_scheme() {
        assert_eq!(
            ghostty_color_scheme_for_dark_mode(true),
            GHOSTTY_COLOR_SCHEME_DARK
        );
        assert_eq!(
            ghostty_color_scheme_for_dark_mode(false),
            GHOSTTY_COLOR_SCHEME_LIGHT
        );
    }

    #[test]
    fn fallback_unshifted_codepoint_maps_shifted_symbols() {
        assert_eq!(
            fallback_unshifted_codepoint(gtk::gdk::Key::exclam),
            '1' as u32
        );
        assert_eq!(
            fallback_unshifted_codepoint(gtk::gdk::Key::plus),
            '=' as u32
        );
        assert_eq!(
            fallback_unshifted_codepoint(gtk::gdk::Key::underscore),
            '-' as u32
        );
        assert_eq!(fallback_unshifted_codepoint(gtk::gdk::Key::A), 'a' as u32);
    }

    #[test]
    fn terminal_search_action_formats_queries_for_ghostty() {
        assert_eq!(terminal_search_action(""), "search:");
        assert_eq!(terminal_search_action("needle"), "search:needle");
        assert_eq!(terminal_search_action("two words"), "search:two words");
    }

    #[test]
    fn key_event_text_preserves_printable_chords() {
        let ctrl_shift_h = key_event_text(gtk::gdk::Key::H).and_then(|s| s.into_string().ok());
        let alt_shift_gt =
            key_event_text(gtk::gdk::Key::greater).and_then(|s| s.into_string().ok());

        assert_eq!(ctrl_shift_h.as_deref(), Some("H"));
        assert_eq!(alt_shift_gt.as_deref(), Some(">"));
        assert!(key_event_text(gtk::gdk::Key::BackSpace).is_none());
    }

    #[test]
    fn ime_state_consumes_composing_key_events() {
        let mut state = TerminalImeState::default();
        state.preedit_changed();
        state.begin_key_event();

        assert_eq!(state.filter_outcome(true), ImeFilterOutcome::ConsumeForIme);

        state.finish_key_event();
        assert_eq!(state.key_event_phase, ImeKeyEventPhase::Idle);
    }

    #[test]
    fn ime_state_buffers_plain_commit_for_key_event_text() {
        let mut state = TerminalImeState::default();
        state.begin_key_event();

        assert_eq!(state.commit_text("a"), ImeCommitOutcome::BufferForKeyEvent);
        assert_eq!(
            state.filter_outcome(true),
            ImeFilterOutcome::ForwardToGhostty
        );

        let text = state
            .take_event_text(None)
            .and_then(|text| text.into_string().ok());
        assert_eq!(text.as_deref(), Some("a"));
    }

    #[test]
    fn ime_state_commits_composed_text_outside_key_event() {
        let mut state = TerminalImeState::default();
        state.preedit_changed();

        assert_eq!(
            state.commit_text("á"),
            ImeCommitOutcome::CommitDirectly("á".to_string())
        );
        assert!(!state.composing);
    }

    #[test]
    fn ime_state_consumes_handled_events_without_text() {
        let mut state = TerminalImeState::default();
        state.begin_key_event();

        assert_eq!(state.filter_outcome(true), ImeFilterOutcome::ConsumeForIme);
    }

    #[test]
    fn shell_escape_preserves_simple_paths() {
        assert_eq!(
            shell_escape_bytes(b"/home/user/file.txt"),
            b"/home/user/file.txt"
        );
        assert_eq!(shell_escape_bytes(b"/tmp/a-b_c.rs"), b"/tmp/a-b_c.rs");
    }

    #[test]
    fn shell_escape_quotes_paths_with_spaces() {
        assert_eq!(
            shell_escape_bytes(b"/home/user/my file.txt"),
            b"$'/home/user/my file.txt'"
        );
    }

    #[test]
    fn shell_escape_handles_single_quotes() {
        assert_eq!(
            shell_escape_bytes(b"/tmp/it's a file"),
            b"$'/tmp/it\\'s a file'"
        );
    }

    #[test]
    fn shell_escape_preserves_non_utf8_bytes() {
        let path = b"/home/user/\xff\xfefile.txt";
        assert_eq!(
            shell_escape_bytes(path),
            b"$'/home/user/\\xFF\\xFEfile.txt'"
        );
    }

    #[test]
    fn shell_escape_hex_escapes_terminal_control_bytes() {
        let path = b"/tmp/line\nbreak\tand\x03escape\x1b";
        assert_eq!(
            shell_escape_bytes(path),
            b"$'/tmp/line\\nbreak\\tand\\x03escape\\e'"
        );
    }

    #[test]
    fn clipboard_formats_include_text_rejects_image_clipboards() {
        assert!(clipboard_formats_include_text(
            true,
            ["text/plain", "text/plain;charset=utf-8"]
        ));
        assert!(clipboard_formats_include_image(["image/png", "text/plain"]));
    }

    #[test]
    fn shell_escape_joins_multiple_paths_for_terminal_drop() {
        let text = shell_escape_joined_bytes([
            b"/tmp/plain".as_slice(),
            b"/tmp/space name".as_slice(),
            b"/tmp/it's".as_slice(),
            b"/tmp/\xff\xfe".as_slice(),
            b"/tmp/line\nbreak".as_slice(),
        ])
        .expect("drop payload must be NUL-free");

        assert_eq!(
            text.as_bytes(),
            b"/tmp/plain $'/tmp/space name' $'/tmp/it\\'s' $'/tmp/\\xFF\\xFE' $'/tmp/line\\nbreak'"
        );
    }

    #[test]
    fn shell_escape_joined_bytes_rejects_empty_input() {
        assert!(shell_escape_joined_bytes(std::iter::empty::<&[u8]>()).is_none());
    }

    #[test]
    fn wakeup_idle_slot_coalesces_until_released() {
        let flag = AtomicBool::new(false);

        assert!(claim_wakeup_idle_slot(&flag));
        assert!(!claim_wakeup_idle_slot(&flag));

        release_wakeup_idle_slot(&flag);

        assert!(claim_wakeup_idle_slot(&flag));
    }
}
