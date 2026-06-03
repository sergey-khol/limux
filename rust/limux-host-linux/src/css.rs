use libadwaita as adw;

pub(crate) const HOST_ENTRY_CSS_CLASS: &str = "limux-host-entry";
pub(crate) const WORKSPACE_RENAME_ENTRY_CSS_CLASS: &str = "limux-ws-rename-entry";
pub(crate) const WORKSPACE_RENAME_ENTRY_CSS_CLASSES: [&str; 2] =
    [HOST_ENTRY_CSS_CLASS, WORKSPACE_RENAME_ENTRY_CSS_CLASS];

pub(crate) const ATTENTION_CSS_CLASS: &str = "limux-ws-attention";
pub(crate) const WORKING_CSS_CLASS: &str = "limux-ws-working";
pub(crate) const WAITING_CSS_CLASS: &str = "limux-ws-waiting";

pub(crate) const CONTENT_BACKGROUND_RGB: (u8, u8, u8) = (23, 23, 23);

pub(crate) const SIDEBAR_WIDTH: i32 = 220;

/// 16-color palette mirroring cmux's workspace accent colors; reused for tab
/// accents via `pane::show_tab_color_picker`.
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

pub(crate) const BASE_CSS: &str = r#"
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
/* Hide vertical scrollbars in the sidebar containers (visual only — scroll
 * still works). */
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
/* padding-right + margin-right cleared so the per-workspace sessions block
 * (the only child without compensating margin below) extends all the way to
 * the row's right edge; top-row/path/notify hold their position via their own
 * margin-right. */
.limux-sidebar-row-box {
    padding: 8px 0px 8px 3px;
    border-radius: 0;
    margin: 2px 0px 2px 1px;
}
/* The default ListBoxRow theme padding stays — that's what makes the
 * selected-row background look like a framed card rather than a solid
 * full-width block. Compensating margin on top-strip / path / notify is
 * smaller to match (only `.limux-sidebar-row-box`'s padding-right was zeroed). */
.limux-ws-top-row,
.limux-ws-path,
.limux-notify-msg,
.limux-notify-msg-unread {
    margin-right: 4px;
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
/* Workspace accent color: 4px-wide vertical stripe on the left, inset ~3px
 * from the row's top and bottom edges. Painted via background-image (a
 * solid-color gradient) so we can shrink it vertically — `border-left` would
 * have to span the row's full height. The transparent `border-left` is kept
 * purely to reserve the 4px of layout space the stripe occupies. Color is
 * injected per-row by inline CssProvider setting `background-image`. */
.limux-ws-row-colored {
    border-left: 4px solid transparent;
    border-radius: 0;
    padding-left: 0px;
    background-origin: border-box;
    background-clip: border-box;
    background-repeat: no-repeat;
    background-position: 0 3px;
    background-size: 4px calc(100% - 6px);
}
.limux-sidebar row,
.limux-recent-section row {
    border-radius: 0;
}
/* Soften the selected-workspace row. libadwaita's default fills it with the
 * solid accent color (bright blue), which reads as too loud next to the
 * subtle tints used elsewhere in the sidebar. Replace it with a low-alpha
 * neutral fill so "selected" still reads as state without shouting. */
.limux-sidebar row:selected {
    background-color: alpha(@window_fg_color, 0.07);
    color: @window_fg_color;
}
.limux-ws-color-swatch {
    min-width: 0;
    min-height: 0;
    padding: 0;
    border-radius: 4px;
    border: 1px solid alpha(@window_fg_color, 0.15);
}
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
    margin-left: 4px;
    margin-right: 6px;
}
/* Working & waiting dots pulse via a SINGLE shared Rust driver (see the pulse
 * driver in window.rs), not per-widget CSS animations — so every dot breathes
 * in unison and new dots join the current phase. These classes set only the
 * color; the opacity breathe is applied centrally via set_opacity. */
.limux-notify-dot-working {
    color: #e5a50a;
    font-size: 10px;
    margin-left: 4px;
    margin-right: 6px;
}
.limux-notify-dot-waiting {
    color: #e01b24;
    font-size: 10px;
    margin-left: 4px;
    margin-right: 6px;
}
.limux-notify-dot-hidden {
    color: transparent;
    font-size: 10px;
    margin-left: 4px;
    margin-right: 6px;
}
/* Inline status bullet prepended to a session-row title (Recent Sessions +
 * per-workspace rows). Same hues as the sidebar notify dot, but a tighter,
 * smaller bullet with no left margin so it sits flush on the title line rather
 * than forming its own column. Working/waiting are pulsed by the shared driver
 * (window.rs); unread is a static blue. */
.limux-recent-dot-unread {
    color: @accent_bg_color;
    font-size: 9px;
    margin-right: 5px;
}
.limux-recent-dot-working {
    color: #e5a50a;
    font-size: 9px;
    margin-right: 5px;
}
.limux-recent-dot-waiting {
    color: #e01b24;
    font-size: 9px;
    margin-right: 5px;
}
.limux-notify-msg {
    color: alpha(@window_fg_color, 0.35);
    font-size: 11px;
}
.limux-notify-msg-unread {
    color: alpha(@accent_bg_color, 0.9);
    font-size: 11px;
}
/* Unread workspace: the blue notify-dot signals it on the row itself; no
 * BG fill or left border on the workspace pane. The per-session rows
 * (Recent Sessions list + expanded children) carry the soft tint via
 * `.limux-recent-row.limux-ws-attention`. Workspace name stays bold so
 * the row is still distinguishable in dense sidebars. */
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
.limux-recent-section {
    padding-top: 2px;
}
.limux-recent-title-row {
    margin: 4px 8px 4px 12px;
}
.limux-recent-title {
    color: alpha(@window_fg_color, 0.55);
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 1px;
}
.limux-recent-search {
    min-height: 22px;
    font-size: 11px;
    padding: 0 4px;
}
.limux-recent-search > text {
    min-height: 22px;
}
.limux-recent-search image {
    -gtk-icon-size: 12px;
}
.limux-recent-row {
    background: transparent;
    border: none;
    border-radius: 0;
    margin: 1px 2px 1px 4px;
    padding: 4px 4px 4px 6px;
    min-height: 0;
}
.limux-recent-row:hover {
    background-color: alpha(@window_fg_color, 0.10);
}
/* Session-row accent stripes: 2px vertical widgets prepended to the row;
 * color injected per stripe by inline CssProvider. Sit inside the button's
 * padding box so the rounded corners don't clip them. */
.limux-recent-row-stripe {
    min-width: 2px;
    border-radius: 0;
}
.limux-recent-delimiter {
    color: alpha(@window_fg_color, 0.45);
    font-size: 10px;
    font-weight: 600;
    letter-spacing: 1px;
    margin: 6px 12px 2px 12px;
}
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
.limux-recent-row-response {
    color: alpha(@window_fg_color, 0.4);
    font-size: 11px;
    font-style: italic;
}
.limux-recent-row-icon {
    color: alpha(@window_fg_color, 0.6);
}
/* Recent Sessions row + per-workspace expanded session rows: soft tint for
 * attention (blue) or working (orange). Working wins via source order when
 * both apply.
 *
 * The workspace top-row is intentionally left untinted for both states —
 * the notify-dot (blue for attention/unread, yellow for working) signals
 * state there without a BG fill. */
.limux-recent-row.limux-ws-attention {
    background-color: rgba(53, 132, 228, 0.16);
    border-radius: 0;
}
.limux-recent-row.limux-ws-working {
    background-color: rgba(229, 165, 10, 0.18);
    border-radius: 0;
}
/* Waiting (red) outranks working and attention — declared last so source order
 * wins when a row carries more than one class. Stronger alpha than the others
 * because "blocked, needs you" should be the loudest of the three. */
.limux-recent-row.limux-ws-waiting {
    background-color: rgba(224, 27, 36, 0.20);
    border-radius: 0;
}
row.limux-ws-attention .limux-ws-claude-btn image,
row.limux-ws-attention .limux-ws-codex-btn image,
row.limux-ws-working .limux-ws-claude-btn image,
row.limux-ws-working .limux-ws-codex-btn image,
row.limux-ws-waiting .limux-ws-claude-btn image,
row.limux-ws-waiting .limux-ws-codex-btn image,
.limux-recent-row.limux-ws-attention .limux-recent-row-icon,
.limux-recent-row.limux-ws-working .limux-recent-row-icon,
.limux-recent-row.limux-ws-waiting .limux-recent-row-icon {
    filter: none;
    opacity: 1;
}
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
/* The currently-active tab within its pane — highlighted so the user can tell
 * which session their keyboard focus / terminal output is going into when
 * multiple sessions sit under one workspace. Brighter than hover so it reads
 * as state, not transient pointer feedback. */
.limux-recent-row.limux-recent-row-active {
    background-color: alpha(@window_fg_color, 0.07);
}
.limux-recent-row.limux-recent-row-active .limux-recent-row-title {
    color: @window_fg_color;
}
/* Bottom strip on agent (Claude/Codex) tabs. Hidden on plain shells.
 * Sits under the terminal surface; visually a thin status line. */
.limux-session-bar {
    /* Asymmetric vertical padding (3px top / 1px bottom) nudges every child —
     * buttons and status text alike — 1px toward the bottom edge. */
    padding: 3px 8px 1px 8px;
    background-color: alpha(@window_fg_color, 0.05);
    border-bottom: 1px solid alpha(@window_fg_color, 0.10);
}
.limux-session-bar-time {
    color: alpha(@window_fg_color, 0.55);
    font-size: 12px;
}
.limux-session-bar-button {
    min-height: 0;
    min-width: 0;
    padding: 1px 8px;
    font-size: 12px;
    color: alpha(@window_fg_color, 0.7);
}
.limux-session-bar-button:hover {
    color: @window_fg_color;
    background-color: alpha(@window_fg_color, 0.12);
}
.limux-session-bar-cwd {
    margin-left: 6px;
    margin-right: 6px;
}
.limux-session-bar-cwd:hover {
    color: @window_fg_color;
    text-decoration: underline;
}
/* Branch + diff-stats label — clickable: toggles the embedded delta view. */
.limux-session-bar-diff:hover {
    text-decoration: underline;
}
"#;

pub(crate) fn build_window_css(background_opacity: f64) -> String {
    let background_opacity = sanitize_background_opacity(background_opacity);
    let (r, g, b) = CONTENT_BACKGROUND_RGB;
    format!(
        "{BASE_CSS}\n.limux-content {{\n    background-color: rgba({r}, {g}, {b}, {background_opacity:.3});\n}}\n"
    )
}

pub(crate) fn sanitize_background_opacity(background_opacity: f64) -> f64 {
    if background_opacity.is_finite() {
        background_opacity.clamp(0.0, 1.0)
    } else {
        1.0
    }
}

pub(crate) fn use_opaque_window_background(background_opacity: f64) -> bool {
    sanitize_background_opacity(background_opacity) >= 1.0
}

pub(crate) fn apply_window_background_class(
    window: &adw::ApplicationWindow,
    background_opacity: f64,
) {
    use adw::prelude::*;
    if use_opaque_window_background(background_opacity) {
        window.add_css_class("background");
    } else {
        window.remove_css_class("background");
    }
}

pub(crate) fn apply_row_class<W: gtk4::prelude::WidgetExt>(widget: &W, class: &str, on: bool) {
    let has = widget.has_css_class(class);
    if on && !has {
        widget.add_css_class(class);
    } else if !on && has {
        widget.remove_css_class(class);
    }
}

/// Allow only `#RRGGBB` / `#RGB` strings through to CSS; everything else
/// collapses to transparent (defensive against malformed session.json).
pub(crate) fn sanitize_css_color(raw: &str) -> String {
    let s = raw.trim();
    let ok = (s.len() == 4 || s.len() == 7)
        && s.starts_with('#')
        && s[1..].chars().all(|c| c.is_ascii_hexdigit());
    if ok { s.to_string() } else { "transparent".to_string() }
}
