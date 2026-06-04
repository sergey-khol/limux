# CLAUDE.md — limux (local build)

Local fork of [am-will/limux](https://github.com/am-will/limux), a GTK4/libadwaita / GPU-accelerated terminal workspace manager for Linux built on Ghostty. Active development with extensions on top of upstream — Claude/Codex session auto-resume per tab, "Pin with command" + per-tab Run/Stop, workspace power toggle, sidebar accent colors, etc.

Source tree of upstream v0.1.13. Originally a tarball checkout — now tracked in a **local-only git repo** (no remote). The upstream tag at the time of import was `v0.1.13` and the pinned `ghostty` submodule commit is `81ab8ffa90185221782baf785e85387321e16f8d` from `https://github.com/am-will/ghostty.git`.

## Git workflow

This is a **local-only** git repo (no `origin`, no push). Use it as a feature-by-feature changelog of our local extensions on top of upstream v0.1.13.

- **After every feature, fix, or non-trivial change is verified working, create a commit.** Don't batch unrelated changes into one commit. Don't wait to be reminded — committing is part of "done".
- `ghostty/.zig-cache/` and `ghostty/zig-out/` are gitignored (build artifacts, ~650 MB). The `ghostty/` source tree itself is committed.
- Never `git push` (there is no remote and we don't want one). Never force-push or rewrite history without an explicit ask.
- Commit message style: short imperative subject (≤70 chars), then a body explaining *why* if non-obvious. Reference the relevant subsystem in the subject when it helps (e.g. `terminal: …`, `pane: …`, `sidebar: …`).

Desktop launcher binding: `Ctrl+Shift+Alt+T`.

## System assumptions

This file assumes you are on **Fedora 43** with all build deps already installed:

- `rustc` + `cargo` (stable)
- `zig` (0.15+)
- `gtk4-devel`, `libadwaita-devel`, `webkitgtk6.0-devel`, `libepoxy-devel`, `pkg-config`, `gcc`

Do **not** reinstall these. Verify with `pkg-config --modversion gtk4 libadwaita-1 webkitgtk-6.0 libepoxy` if anything fails to link; only then install the missing one.

The README's Ubuntu deps list is incomplete for Fedora — it omits `libepoxy-devel`. That's the one that bit us during the first build.

## Build

Two stages — Ghostty (Zig) first, then limux (Cargo). The `ghostty/zig-out/lib/libghostty.so` artifact already exists from the initial build, so skip stage 1 unless `ghostty/` source changed.

```bash
cd /home/serg/dev/workstation/tool/limux

# Stage 1 — only if libghostty.so is missing or ghostty source changed (~5 min)
(cd ghostty && zig build -Dapp-runtime=none -Doptimize=ReleaseFast)

# Stage 2 — limux workspace
cargo build --release
```

Output binaries land in `target/release/`:

| Binary | Purpose |
|---|---|
| `limux` | GTK4 GUI (the app) |
| `limux-cli` | CLI client that talks to the running app over a Unix socket |
| `limux-control-server` | Standalone IPC server |

**Always run `cargo build --release` after any code change here, not just `cargo check`.** The user runs the freshly built binary from `./target/release/limux` to verify behavior — `cargo check` only validates types and won't produce a runnable binary, so any "rebuild and try" handoff must end with a successful `cargo build --release`. Asset changes under `icons/` and other non-Rust resources are picked up by the running app on relaunch (no rebuild needed for those alone), but if you also edited Rust, do the release build.

## Run

The `limux` binary's rpath points at `/usr/local/lib/limux` (and the system has a copy at `/usr/lib/limux/libghostty.so` from the installed `.rpm`). To run the freshly built binary against the freshly built `libghostty.so`, set `LD_LIBRARY_PATH`:

```bash
cd /home/serg/dev/workstation/tool/limux
LD_LIBRARY_PATH=./ghostty/zig-out/lib ./target/release/limux
```

## Conflicts with installed limux

A system limux (`.rpm`/`.deb`) may already be running and holding `/run/user/1000/limux/limux.sock`. If a fresh `./target/release/limux` exits immediately with `control socket bind failed`, the existing instance is the cause. Stop it first (close the running app) before launching the rebuild.

## Packaging

`./scripts/package.sh` produces a tarball with `libghostty.so`, icons, and an install script bundled. It rebuilds Ghostty with `-Dcpu=baseline`, so allow ~5 min on top of a clean Cargo build.

## Local feature: Claude Code / Codex session resume per tab

This tree carries a feature not in upstream limux v0.1.13: terminal tabs that were running a Claude Code or Codex CLI session are auto-resumed on workspace restore. Both agents share one sidecar dir.

**How it works**
1. limux exports `LIMUX_TAB_ID=<tab.id>` into every terminal's environment via Ghostty's `env_vars` FFI (terminal.rs). The tab UUID already round-trips through `session.json`.
2. Global `SessionStart` hooks for both agents write `~/.config/limux-tabs/<tab_id>.json` with `{tool, session_id, transcript_path, cwd, started_at, graceful_exit}` whenever the agent starts inside a limux tab. The `tool` field is `"claude"` or `"codex"`.
   - Claude: `~/.claude/hooks/limux-capture.sh`, wired in `~/.claude/settings.json`.
   - Codex: `~/.codex/hooks/limux-capture.sh`, wired in `~/.codex/config.toml` under `[[hooks.SessionStart]]` (with `features.codex_hooks = true`).
3. Claude has a `SessionEnd` hook (`~/.claude/hooks/limux-end.sh`) that sets `graceful_exit=true` when the user runs `/exit`. Codex has no SessionEnd event, so codex tabs always auto-resume on next limux start — close the tab to end the lineage.
4. On workspace restore, `pane.rs::restore_tabs_from_state` consults `limux_tab_sidecar::lookup_resume(tab_id)`. If the sidecar exists, the JSONL still exists, and `graceful_exit` is false → the tab spawns:
   - `claude --resume <session_id>` for `tool: "claude"`
   - `codex resume <session_id>` for `tool: "codex"`
   …with cwd from the sidecar, instead of the default shell.

**No persistence schema change** — `TabContentState::Terminal` is unchanged. The sidecar is the single source of truth for "this tab should resume an agent," and the `command` field on `TerminalTabOptions` is computed at restore time only.

**Sidebar buttons** — Each workspace row in the sidebar has two icons before the favorite star:
- A Claude sparkle (`limux-claude-symbolic.svg`) — switches to that workspace and opens a fresh `claude` tab.
- A Codex chevron (`limux-codex-symbolic.svg`) — same flow with `codex`.
Both spawn *new* sessions; the Session A mechanism above handles resume across limux restarts.

**GC** — `limux_tab_sidecar::gc_stale_sidecars()` runs once at startup (window.rs near `apply_loaded_session`) and deletes sidecars older than 14 days, using `started_at` if present and the file mtime otherwise. Stale sidecars are harmless (limux only consults sidecars for tab IDs that exist in `session.json`); GC just keeps the dir tidy.

**Files involved**
- `rust/limux-host-linux/src/limux_tab_sidecar.rs` — sidecar reader, dispatcher, GC.
- `rust/limux-host-linux/src/terminal.rs` — `TerminalOptions { tab_id, command }`, FFI env-var + command injection.
- `rust/limux-host-linux/src/pane.rs` — passes `tab_id` to every terminal; consults sidecar in the restore path; `add_terminal_tab_to_pane_with_command` for the sidebar buttons.
- `rust/limux-host-linux/src/window.rs` — sidebar Claude/Codex buttons + `spawn_command_in_workspace`.

**FFI lifetimes — read this before changing terminal.rs**:

- **`config.env_vars`** is safe to drop after `ghostty_surface_new` returns. Ghostty copies the keys/values into its arena via `alloc.dupeZ` (see `embedded.zig:580`). Confirmed empirically — the keys reach the spawned shell.
- **`config.command` is NOT safe to drop.** Ghostty stores it as a *shallow slice* into your buffer (`embedded.zig:567`: `config.command = .{ .shell = cmd }` — no copy) and doesn't actually use it until the io thread spawns the child process, which happens *after* `ghostty_surface_new` returns. Dropping the `CString` early causes use-after-free that surfaces as ghostty trying to exec random bytes (`/bin/sh -c $'\020'`, `/bin/sh -c 0;V`, etc — whatever happened to land in the freed allocation). The current code `Box::leak`s the `CString` so it lives forever; a few bytes per spawned tab, never freed.

**Tab auto-close gotcha (terminal.rs `GHOSTTY_ACTION_SHOW_CHILD_EXITED`)** — Ghostty fires this action *unconditionally* on child exit to show a "process exited" overlay; it does NOT mean "close the tab now". An earlier version of this code mapped the action to `on_close`, which removed the tab the instant any agent process exited, before the user could see why. The handler now returns `false` so Ghostty falls through to its in-terminal "press any key" message; tab removal happens later via `close_surface_cb`. Don't re-add the on_close call from this handler.

**SessionEnd `graceful_exit` — only on `reason == "exit"`** — Claude's `SessionEnd` hook fires on *any* termination (including SIGHUP from closing limux), not just user-typed `/exit`. The payload's `reason` field distinguishes them: `"exit"` = user quit explicitly (don't auto-resume), `"other"` = killed / `--print` exit / etc (do auto-resume). `~/.claude/hooks/limux-end.sh` now reads the field and only sets `graceful_exit=true` when reason is `"exit"`.

**Testing the hooks in isolation** (no limux needed):
```bash
rm -rf ~/.config/limux-tabs
LIMUX_TAB_ID=t-claude-1 claude --print "ok"
LIMUX_TAB_ID=t-codex-1  codex exec "echo READY"
ls ~/.config/limux-tabs/
```

**Codex caveats** — Codex CLI v0.124.0 has a known config-loading bug for the legacy `[[hooks]]` form (issue #19199, fixed by switching to `[[hooks.SessionStart]]` array-of-tables, which is what we use). If you upgrade codex and hooks stop working, re-check the TOML schema against `developers.openai.com/codex/hooks`.

## Local feature: Agent state indicator in the sidebar

On top of the resume sidecar, each `~/.config/limux-tabs/<tab_id>.json` carries two orthogonal signals that drive a sidebar tint:

- `attention: bool` — agent finished a turn in a tab whose workspace isn't currently focused. Blue tint. Cleared the moment the user focuses that workspace (`clear_attention` in `limux_tab_sidecar.rs`).
- `state: "working" | "idle"` — agent is mid-prompt. Orange tint. Set by `UserPromptSubmit` hook, cleared (to `"idle"`) by `Stop` / `SessionEnd` / `SessionStart`. Not cleared on focus — the tint stays until the agent's Stop fires.

Both signals tint the same three surfaces uniformly, fed from a single `read_attention_entries()` call partitioned into `unread` + `working` `HashSet`s:

- Workspace row in the main sidebar (top horizontal strip only — not the path label / notify label / expanded session list).
- Recent Sessions row in the bottom sidebar section.
- Per-workspace expanded session rows (chevron-revealed).

**Working wins when both apply.** CSS source order: `row.limux-ws-working` declared after `row.limux-ws-attention`, equal specificity, so the orange "active right now" beats the blue "missed earlier".

**Why background tint, not `color:`** — the `limux-claude-color` / `limux-codex-color` icons are PNG-style SVGs with hardcoded `fill="#D97757"` paths, not symbolic icons. GTK's `color:` property doesn't recolor them. For years the sidebar's blue attention rule (`color: #3584e4`) was effectively invisible — only the icon `filter:none / opacity:1` change was doing anything. Background-color on the containing widget is the only thing GTK CSS can paint on these buttons.

**Why the top-strip selector** — class lives on the `ListBoxRow` (`row.limux-ws-working`) but CSS targets `.limux-ws-top-row` inside it via descendant selector. Painting the row's own background would also tint behind the path label, the notify label, and the expanded per-workspace sessions revealer — visually too loud.

**Hook wiring** (Claude, all in `~/.claude/settings.json` + scripts under `~/.claude/hooks/`):

- `SessionStart` → `limux-capture.sh` writes sidecar with `state: "idle"`.
- `UserPromptSubmit` → `limux-prompt.sh` sets `state: "working"`, also writes `last_prompt`.
- `Stop` → `limux-attention.sh` sets `attention: true`, bumps `attention_at`, sets `state: "idle"`.
- `SessionEnd` → `limux-end.sh` sets `graceful_exit` (or not, depending on `reason`), sets `state: "idle"`.

Codex only gets the `attention` half today (its `notify` script flips `attention: true` on turn-complete). Adding `state: "working"` for Codex requires a `[[hooks.UserPromptSubmit]]` entry in `~/.codex/config.toml` *plus* a matching `trusted_hash` entry under `[hooks.state]` — Codex hashes every hook script and rejects untrusted ones, so each edit needs re-trusting via the Codex CLI. Not done; current Codex tabs show no working tint.

**Files involved**

- `rust/limux-host-linux/src/limux_tab_sidecar.rs` — `Sidecar.state`, `AttentionEntry { attention, state }`, `read_attention_entries` filter (returns sidecars with `attention=true` OR `state=="working"`).
- `rust/limux-host-linux/src/window.rs` — `reconcile_attention_highlight` applies `limux-ws-attention` / `limux-ws-working` classes to `ws.sidebar_row`. `build_recent_session_row` applies them to the Recent row button. `refresh_recent_sessions_section` / `refresh_workspace_sessions` build matching `unread` + `working` sets. CSS at `row.limux-ws-…` + `.limux-recent-row.limux-ws-…`.

## Local feature: Embedded diff split (diffnav) on the agent session bar

Clicking the **branch / +/- diff-stats** text in an agent tab's session bar opens an
**embedded diff viewer split** to the right of the agent terminal — inside the *same
tab*, not a new tab. It runs **`diffnav`** ([dlvhdr/diffnav](https://github.com/dlvhdr/diffnav)),
a read-only, GitHub-style diff pager: a changed-file tree on the left, the diff on
the right, and nothing else. Diffs render through `delta`, so it inherits the
Catppuccin Mocha theme from `~/.gitconfig`. Clicking the stats again toggles it closed.

**Why diffnav, not lazygit** — lazygit was the original choice but it hardcodes a
**staged/unstaged split** in the main view for any partially-staged file (no config
toggle; upstream feature requests [#4915](https://github.com/jesseduffield/lazygit/issues/4915),
[#4202](https://github.com/jesseduffield/lazygit/discussions/4202)). For *reviewing*
an agent's changes that split is noise — you want one unified diff per file. diffnav
shows exactly that (working tree vs HEAD, staged + unstaged combined) and only a
file-tree + diff, which is what we wanted. Tradeoff: diffnav is read-only (no staging
/ committing) — fine for a review pane; stage from the agent's own shell if needed.

**Launch command — one-shot, NOT `--watch`** — `$HOME/.config/diffnav/limux-diff.sh | diffnav`.
We deliberately do **not** use `diffnav --watch`. diffnav isolates the diff to the
selected node (file → `SetFilePatch`; folder → `SetDirPatch` over that subtree's
files; see its `pkg/ui/tui.go` `setNodeDiff`), but its `--watch` refresh path
(`fileTreeMsg` → `SetDirPatch("/", GetCurrNodeDesendantDiffs())`) rebuilds the tree
and re-applies a root/current-node patch on every tick — clobbering the per-selection
isolation so a selected folder/file intermittently shows files from other packages.
One-shot avoids it; the cost is no live auto-refresh (toggle the diff-stats closed/open
to re-pull). diffnav still reads the diff from **stdin** (the piped script).

The script emits **one standard, globally path-sorted `git diff`** that includes
untracked files inline, so diffnav's tree order matches the diff stream. To pull
untracked files into a normal `git diff` (instead of a separate `git diff --no-index`
block with non-standard `a/dev/null` headers), the script runs `git add -N`
(intent-to-add) on a **temporary copy of the index** — the real index and `git status`
are left untouched (verified by hash before/after). It's a script, not inline, because
the command threads through the ghostty `.shell` → diffnav layers and inline quoting
breaks.

**Why a GtkPaned wrap, not a new tab** — each terminal tab's content is
`Box[ session_bar, GtkPaned[ start = agent terminal.overlay ] ]`. The agent's
GLArea is the paned's **start child from creation**, so opening/closing the diff
split only adds/removes the *end* child and never reparents the live GLArea —
reparenting a realized GLArea is the fragile op limux otherwise rebuilds the whole
split tree to avoid (see `split_tree.rs`). The split is **transient**: never
persisted, so a restored tab comes back as just the agent terminal (no
`session.json` / `TabContentState` schema change).

**Close = `q`** — the diffnav surface is created with `TerminalOptions.close_on_child_exit = true`.
That flag rides into `SurfaceEntry.auto_close_on_child_exit`; the
`GHOSTTY_ACTION_SHOW_CHILD_EXITED` handler in `terminal.rs` checks it and, for that
one surface only, runs `on_close` (collapse the split + refocus the agent) and
returns `true` so ghostty skips its "process exited" overlay. **Normal agent/terminal
tabs leave the flag false** — do not flip the global return value of that handler
back to anything other than `false` for them (tabs would vanish on any child exit;
see the older gotcha in the session-resume section).

**External dependencies (outside this repo, on the dev machine):**
- `delta` (git-delta, via Homebrew) + git config: `core.pager = delta`,
  `interactive.diffFilter = delta --color-only`, `delta.navigate/line-numbers/dark/hyperlinks`,
  `merge.conflictStyle = zdiff3`. Powers both the embedded view and plain `git diff`.
- `diffnav` (via Homebrew: `brew install dlvhdr/formulae/diffnav`) + two files under
  `~/.config/diffnav/`:
  - `config.yml` — `ui.sideBySide: false` (unified), `ui.icons: nerd-fonts-filetype`
    (rich filetype glyphs; needs the installed JetBrains Mono Nerd Font), `showFileTree`,
    `fileTreeWidth`, etc. diffnav renders diffs through `delta`, so the Catppuccin theme
    in `~/.gitconfig` carries over automatically.
  - `limux-diff.sh` — the `--watch-cmd` helper (executable). See the launch-command note
    above for why it's a script and not inline.
- `lazygit` (via Homebrew) is **no longer used by the embedded split** (replaced by
  diffnav). `~/.config/lazygit/config.yml` is still present and themed (Catppuccin via
  delta, file-tree icons, custom unified-diff commands `<c-d>`/`<c-a>`) for standalone
  `lazygit` use, but limux doesn't launch it anymore.
- The Catppuccin Mocha delta theme lives in `~/.gitconfig` under `[delta]
  features = catppuccin-mocha` + a `[delta "catppuccin-mocha"]` block. **Every value
  containing `#` is double-quoted** — git treats an unquoted `#` as a comment and
  silently truncates the value (empty `blame-palette` → delta aborts with "must not be
  empty", which blanks the diff pane).

**Files involved**
- `rust/limux-host-linux/src/pane.rs` — `toggle_delta_split` / `close_delta_split` /
  `make_delta_callbacks`; the `GtkPaned` wrap + `on_diff` closure in `add_terminal_tab_inner`;
  the clickable `status_label` (class `limux-session-bar-diff`) in `build_session_bar`.
- `rust/limux-host-linux/src/terminal.rs` — `TerminalOptions.close_on_child_exit`,
  `SurfaceEntry.auto_close_on_child_exit`, the `SHOW_CHILD_EXITED` auto-close branch.
- `rust/limux-host-linux/src/css.rs` — `.limux-session-bar-diff:hover`.

## Don't

- Don't re-run `sudo dnf install` for build deps without first confirming a missing package via `pkg-config` — they are all already installed.
- Don't `git submodule update` — this is not a git checkout. The `ghostty/` directory is a plain copy of the pinned submodule contents.
- Don't change the rpath (`/usr/local/lib/limux`) — it's set by `limux-ghostty-sys/build.rs` and matters for the packaged install. Use `LD_LIBRARY_PATH` for local runs instead.
