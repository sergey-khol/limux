# Upstream cherry-pick TODO

Tracking work to cherry-pick from [am-will/limux](https://github.com/am-will/limux)
since our v0.1.13 import (`1bb906a`, 2026-04-12). Listed in suggested order;
**stop after each phase for manual testing** before starting the next.

This is a **local-only** fork — no upstream remote — so each commit is
manually inspected and applied as a fresh local commit, not via `git
cherry-pick` against a real ref. For each item:
1. `gh api repos/am-will/limux/commits/<sha> --jq '.files[].patch'` to read the patch.
2. Re-apply by hand, adjusting for our local divergence.
3. `cargo build --release`, run, verify the specific behavior.
4. Commit with subject `upstream(<sha[:7]>): <subject>` so the lineage is grep-able.

---

## Phase 1 — independent small bug fixes

Six surgical fixes, ~300 LOC total. None touch session-restore logic or
sidebar layout, so conflict risk is low.

- [x] **`e02d721`** `fix(host): guard ghostty clipboard completion`
  Applied 2026-05-28. Added `EMPTY_CLIPBOARD_TEXT` static + `complete_clipboard_request`
  helper; routed `ghostty_confirm_read_clipboard_cb` through it. Skipped
  upstream's new unit tests (we don't run the test bin locally; existing
  tests pass except two pre-existing keybind divergences unrelated to this).

- [~] **`72b6f60`** `fix(host): restore focus after mouse tab switch`
  Already present in our tree (was part of v0.1.13 or applied earlier);
  `activate_tab` in `pane.rs` already uses `glib::idle_add_local_once`
  with `TabFocusTarget`. No action needed.

- [~] **`f51907d`** `Focus new panes after split`
  Already present in our tree; `split_tree.rs` already calls
  `pane::focus_active_tab_in_pane` on the last-focused widget. No action.

- [x] **`7408293`** `fix: preserve TUI colors in spawned terminals`
  Applied 2026-05-28. Added `sanitize_terminal_child_env()` to `main.rs`
  to strip `NO_COLOR` from the inherited launcher env before any shell
  spawns.

→ **STOP for testing.** Build, relaunch, verify: clipboard paste works,
clicking tab refocuses terminal, split places focus on new pane, claude
session colors look right after resume.

---

## Phase 2 — split-pane stability

Two commits, both touching split rendering. **Verify they do not touch
`layout_state.rs`** — if they do, treat as Phase 3.

- [~] **`3e28333`** `fix: preserve split pane ratios on workspace switch`
  Already present in our tree (in `paned.rs`, not `window.rs` — the
  refactor moved `apply_split_ratio_after_layout` out of window.rs).
  `applying` flag, `ratio_cell.borrow()`-on-map, `position_notify` skip —
  all already implemented.

- [x] **`00d485a`** `fix: stabilize pane split rendering`
  Applied 2026-05-28. Ported:
  - `pane.rs`: `MIN_PANE_WIDTH=260`, `MIN_PANE_HEIGHT=160`; sized `outer`
    via `set_size_request`; added `refresh_terminal_displays_in_root`
    walking the split tree.
  - `split_tree.rs`: `can_split()` probe; `split()` returns `bool` with
    room-check + tree-mutation guard; `do_rebuild` now reschedules if
    `tree_has_pane_parents` is still true (GTK4 unparent is async);
    paned now gets `set_shrink_*_child(false)` + `set_resize_*_child(true)`;
    `refresh_terminal_displays_after_rebuild` fires 3 ticks (idle, +16 ms,
    +80 ms) so the surface repaints at its new allocation; helper
    functions + tests at end of file.
  - `terminal.rs`: `TerminalHandle::refresh_display`; free fns
    `refresh_surface_display` + `refresh_realized_surface_display`;
    `connect_map` now refreshes the surface (not just queue_render);
    realize handler's reparent branch calls `refresh_realized_surface_display`
    then a deferred render; resize handler routed through
    `refresh_surface_display`.
  - `window.rs`: `split_pane` returns `Option<gtk::Widget>`; callers
    return early on `None` (the `split_with_tab` move-tab path) or
    propagate `.is_some()` (the `OpenBrowserInSplit` shortcut).

  **Skipped from upstream**: the `zoomed_pane` branch of `do_rebuild`
  (we don't have the zoom feature) and the new control-bridge
  `not enough room to split` error path (we don't expose split via the
  bridge yet).

→ **STOP for testing.** Resize splits, switch between workspaces with
splits, confirm ratios persist. Open splits with terminals and verify
rendering is stable on rapid map/unmap.

---

## Phase 3 — RISKY: workspace session restore

⚠️ **Carefully review before applying.** Our fork sits on top of upstream's
restore path (see `pane.rs::restore_tabs_from_state` and the agent-resume
sidecar plumbing in `limux_tab_sidecar.rs`). Upstream has diverged from
v0.1.13 here and so have we — conflict surface is large.

- [—] **`9ffc934`** `fix: stabilize restored workspace sessions`
  **Not applicable to our fork.** Reviewed 2026-05-28. The entire
  `layout_state.rs` portion modifies upstream's `RestorableAgentIndex` /
  `HookSessionFile` / `agent_for_surface` — none of which exist in our
  tree. Upstream's agent restore reads `~/.config/limux/codex-hook-sessions.json`
  through this index; ours reads `~/.config/limux-tabs/*.json` sidecars
  directly via `limux_tab_sidecar.rs`. Different architecture.

  The pane.rs hunk (`reserve_pane_id` + `pane_id_for_initial_state`) is
  also N/A: it preserves the persisted `pane_id` field on `PaneState` so
  upstream's surface key `"<pane_id>:<tab_id>"` survives a restart. Our
  `PaneState` has no `pane_id` field — we don't key restore by surface.

  Packaging / doc files skipped as planned.

- [—] **`d0348a9`** `fix: narrow sidebar resize hit area`
  **Skipping.** Real UX fix upstream, but it rebuilds the sidebar around
  a manual 3-px `sidebar_handle` widget, dropping `gtk::Paned` entirely.
  Our tree carries three paneds (`middle_paned`, `sidebar_paned`,
  `main_paned`) all coupled to our custom COMMANDS / Recent Sessions
  layout, plus the sidebar toggle animation calls `s.paned.position()`
  throughout. Conflict surface is too large to port semantically; safer
  to add our own narrow hit-area later if the click-grab annoyance gets
  bad enough.

→ **STOP for testing.** Restore from a session with multiple workspaces,
splits, agent tabs with sidecars. Confirm: agent tabs auto-resume,
custom tab names persist, pinned tabs stay pinned, split layouts come
back with correct ratios.

---

## Phase 4 — env-var auto-wiring refactor

- [x] **`1295d12`** `feat(env): auto-wire LIMUX_* env vars into every terminal`
  Applied 2026-05-28. Migrated our inline `LIMUX_TAB_ID` injection (which
  lived in `terminal.rs::connect_realize`) onto upstream's `extra_env:
  Vec<(String, String)>` plumbing on `TerminalOptions`. New vars stamped
  on every spawned shell:
  - `LIMUX_TAB_ID` — kept (sidecar hooks rely on this).
  - `LIMUX_WORKSPACE_ID` — resolved via new `PaneCallbacks.workspace_for_pane`.
  - `LIMUX_PANE_ID` — from `PaneInternals.pane_id`.
  - `LIMUX_SURFACE_ID` — `<pane_id>:<tab_id>` to match the CLI `--surface` format.
  - `LIMUX_SOCKET` — from `limux_control::socket_path::resolve_socket_path(None, Runtime)`.

  Files: `pane.rs` (new callback type, env build in `add_terminal_tab_inner`,
  `use limux_control` import), `terminal.rs` (TerminalOptions: dropped
  `tab_id`, added `extra_env`; rewrote the env_keepalive builder to walk
  extra_env instead of building from a single tab_id), `window.rs`
  (`create_pane_for_workspace` supplies `workspace_for_pane`).

  **FFI lifetime preserved**: `env_keepalive` (CStrings) and `env_ffi`
  (ghostty_env_var_s array) still live in the same scope as the
  `ghostty_surface_new` call, dropped right after — matching the
  CLAUDE.md note that env_vars only need to survive that one call.
  Adds `TerminalOptions::extra_env: Vec<(String, String)>` and stamps
  `LIMUX_WORKSPACE_ID` / `LIMUX_PANE_ID` / `LIMUX_SURFACE_ID` /
  `LIMUX_TAB_ID` / `LIMUX_SOCKET` onto every spawned ghostty surface.

  **Direct overlap with our work** — we currently inject `LIMUX_TAB_ID`
  inline in `terminal.rs`. Migration: replace our inline `env_vars`
  building with the new `extra_env` plumbing, then add the other vars
  upstream provides. Net code is *cleaner* in our tree, not bigger.

  Touches: `pane.rs` (+30/-0), `terminal.rs` (+43/-0), `window.rs` (+2/-0).
  Also adds `docs/cmux-parity-plan.md` — skip the doc.

  **Be careful with our FFI lifetime comments in `terminal.rs`** (the
  `config.env_vars` / `config.command` notes in CLAUDE.md). The
  `extra_env` Vec lives on the stack of the spawn closure — confirm it
  survives `ghostty_surface_new` as the comments require. Upstream's
  commit message says it does (ghostty `dupeZ`s keys/values), matching
  what we already know.

→ **STOP for testing.** Confirm `LIMUX_TAB_ID` still reaches the
spawned shell (`echo $LIMUX_TAB_ID` in a fresh terminal), our
`limux-capture.sh` hook still creates sidecars, and the new vars are
populated too.

---

## Phase 5 — desktop notifications (biggest)

Two commits, ~700 LOC. **Depends on Phase 4** (the notify CLI uses
`LIMUX_WORKSPACE_ID` for auto-targeting). Complements our sidebar
attention badges with OS-level toasts when limux is backgrounded.

- [x] **`c45d7de`** `feat(notify): add limux notify CLI + notification.create bridge route`
  Applied 2026-05-28. Server side only — `limux notify ...` posts into the
  sidebar / toast pipeline. Touched:
  - `limux-cli/src/main.rs` — `run_notify` + `notify` dispatch arm.
  - `control_bridge.rs` — new `ControlCommand::CreateNotification` variant,
    `"notification.create" | "notify"` route. Reused existing
    `optional_string` + `parse_optional_workspace_target` helpers.
  - `window.rs::handle_control_command` — new arm resolves workspace
    via `workspace_index_for_target`, builds combined "subtitle — body"
    text, dispatches to existing `mark_workspace_unread_with_message`.
  Doc churn skipped.

- [x] **`f7c9418`** `feat(host): add desktop notifications`
  Applied 2026-05-28. Full DBus integration ported. Files touched:
  - `main.rs` — `APP_ID` promoted to `pub(crate)`.
  - `app_config.rs` — new `NotificationSound` enum (Default/Message/Bell/
    Complete/Alert/None) with freedesktop sound-name mapping; new
    `NotificationConfig { enabled, sound }` block in `AppConfig`; round-
    trips through parse/save; default config file gets sane defaults.
  - `terminal.rs` — `BellCallback = Fn(bool)` and
    `DesktopNotificationCallback = Fn(&str, &str, bool)` (bool is
    `source_focused`); ghostty action handlers thread `gl_area.is_focus()`.
  - `pane.rs` — `PaneCallbacks::on_bell` now `Fn(bool, u32, &str)`,
    `on_desktop_notification` now `Fn(&str, &str, bool, u32, &str)`;
    `make_terminal_callbacks` forwards source_focused + pane_id + tab_id;
    new public `activate_tab_in_pane(pane, tab_id)` for click-routing.
  - `settings_editor.rs` — new "Notifications" page (switch + sound dropdown).
  - `window.rs` — new types `DesktopNotificationTarget` / `Route` /
    `Request`; new AppState fields (`desktop_notification_routes: HashMap`
    + 3 SignalSubscription cells); `connect_desktop_notification_watch_async`
    subscribes to `org.freedesktop.Notifications` `ActionInvoked` /
    `NotificationClosed` / `ActivationToken`; `show_desktop_notification`
    posts via DBus `Notify`; `mark_workspace_unread` /
    `mark_workspace_unread_with_message` now return
    `Option<DesktopNotificationRequest>` (suppressed when focus is
    already on source); 3 call sites updated.

  Skipped from upstream: the unit tests in app_config.rs and the
  `desktop_notification_*` re-exports in the window.rs test mod
  (we don't run that test bin locally).
  After studying the patch: ~1100 patch lines across 6 files, not just
  ~700. Adds:
  - `app_config::NotificationSound` enum + `NotificationConfig` block
    (188 LOC, full serde / defaults / tests).
  - Settings page in `settings_editor.rs` (~80 LOC).
  - **Signature changes** on `PaneCallbacks::on_bell` (now
    `Fn(bool, u32, &str)`) and `on_desktop_notification` (now
    `Fn(&str, &str, bool, u32, &str)`) plus matching changes in
    `terminal.rs` (BellCallback / DesktopNotificationCallback). Every
    wire-up site needs an update.
  - DBus state machine in `window.rs` (~280 LOC): subscribes to
    `org.freedesktop.Notifications` `ActionInvoked` / `NotificationClosed`
    / activation-token signals, maintains a route map (notification id →
    workspace+pane+tab), focuses the originating tab on click.
  - New AppState fields: `desktop_notification_routes: HashMap<u32, ...>`
    plus 3 signal subscription cells.

  **Open question for the user**: do we want full DBus-routed OS
  notifications with click-back-to-tab, or is `notify-send "..."` from
  the existing `~/.claude/hooks/limux-attention.sh` sufficient? The
  latter is one bash line, zero fork code, and covers the "Claude done"
  case while limux is backgrounded. Trade-off: no click-back-to-tab.

→ **STOP for testing.** `limux notify "test"` from a terminal should
toast. Settings panel should expose sound + on/off. Clicking a
notification should switch to the originating workspace/tab.

---

## Explicitly skipped

- **`fc23ac2`** terminal scrollbar — not wanted.
- **`114c6ae`** focused pane zoom — not wanted.
- **`14c9976`** live surface introspection — not wanted.
- **`aae3265`** upstream's agent-session-restore — we already have our
  own (sidecar JSON files written by `~/.claude/hooks/limux-capture.sh`).
  Upstream uses a `claude-hook` CLI talking to limux via the IPC socket
  — different architecture. Don't merge; revisit only if we ever do a
  full upstream re-base.
- All `fix(ci)` / RPM / AppImage / AUR / glibc / `chore: bump version`
  packaging commits — we run from local `cargo build --release`, none
  of that ships from our tree.
