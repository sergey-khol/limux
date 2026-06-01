//! Sidecar files at `~/.config/limux-tabs/<tab_id>.json` associate a limux
//! tab UUID with the most recent agent session run in it. Written by
//! Claude/Codex `SessionStart` hooks. Schema:
//!   { tab_id, tool: "claude"|"codex", session_id, transcript_path, cwd,
//!     started_at, graceful_exit (claude only), ended_at (if graceful) }
//! On tab restore, if the JSONL exists and `graceful_exit` is false, the tab
//! launches the resume command instead of the default shell.

use serde::Deserialize;
use std::path::{Path, PathBuf};

const SIDECAR_GC_AFTER_DAYS: u64 = 14;

#[derive(Debug, Deserialize)]
struct Sidecar {
    #[serde(default)]
    tool: String,
    session_id: String,
    transcript_path: String,
    cwd: String,
    #[serde(default)]
    graceful_exit: bool,
    #[serde(default)]
    started_at: String,
    #[serde(default)]
    attention: bool,
    /// Set by Stop/notify hooks on turn-complete. Never cleared by limux
    /// (only `attention` flips on read) — used as the recent-sessions
    /// "last activity" key so opening/resuming doesn't reorder rows.
    #[serde(default)]
    attention_at: Option<String>,
    /// Written by claude's `UserPromptSubmit` hook the instant the user hits
    /// enter — before claude appends to the JSONL — so the sidebar updates
    /// on submit instead of waiting for Stop. Truncated to ~500 chars.
    #[serde(default)]
    last_prompt: Option<String>,
    /// Timestamp captured by claude's `UserPromptSubmit` hook on prompt
    /// submit. Distinct from `attention_at` (which also bumps on Stop), so
    /// the per-tab session bar can show genuine "last prompt time" instead
    /// of "last activity". Codex has no UserPromptSubmit hook today —
    /// codex sidecars fall back to `attention_at` (notify hook).
    #[serde(default)]
    last_prompt_at: Option<String>,
    /// `"working"` | `"idle"` | absent (legacy). Drives the orange
    /// agent-running tint; orthogonal to `attention` (blue unread badge).
    #[serde(default)]
    state: Option<String>,
    /// Body of claude's last assistant reply, captured by the Stop hook
    /// alongside the desktop-notification dispatch. Rendered on the
    /// per-session row in the sidebar (in addition to `last_prompt`) so
    /// the user can see what the agent said without opening the tab.
    /// Truncated to ~500 chars by the hook.
    #[serde(default)]
    last_response: Option<String>,
    /// Last tab-strip label observed by limux while the tab was open. Written
    /// from limux (terminal title callback / tab rename / on close), preserved
    /// across SessionStart sub-events by the capture hooks. Used so a Recent
    /// Sessions row for a *closed* tab still shows the meaningful title instead
    /// of falling back to the cwd basename (workspace name).
    #[serde(default)]
    last_title: Option<String>,
    /// Pre-seeded by limux when "Fork Session" spawns a new tab, BEFORE the
    /// child agent process has produced its real session id. SessionStart
    /// for `claude --resume X --fork-session` fires with the parent's id
    /// (no second event when the fork commits), so without this placeholder
    /// the fork would dedupe with the parent in Recent Sessions and stay
    /// invisible until the first `UserPromptSubmit`. `parent_session_id`
    /// lets us still resume-as-fork across a limux restart in that window.
    #[serde(default)]
    pending_fork: bool,
    #[serde(default)]
    parent_session_id: Option<String>,
}

/// `session_id` placeholder prefix used while `pending_fork == true`. Stays
/// unique per-tab so dedup in [`recent_sessions`] doesn't collapse the
/// pending fork into its parent's row.
const PENDING_SESSION_PREFIX: &str = "pending:";

fn pending_session_id(tab_id: &str) -> String {
    format!("{PENDING_SESSION_PREFIX}{tab_id}")
}

fn is_pending_session_id(s: &str) -> bool {
    s.starts_with(PENDING_SESSION_PREFIX)
}

/// Per-tab agent state snapshot for sidebar highlighting. One entry per
/// sidecar with `attention=true` OR non-idle `state` (idle is the default).
#[derive(Debug, Clone)]
pub struct AttentionEntry {
    pub tab_id: String,
    pub attention: bool,
    pub state: Option<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct RecentSession {
    pub tab_id: String,
    pub tool: String,
    pub cwd: String,
    pub session_id: String,
    pub title: String,
    pub description: String,
    /// Claude's last assistant reply text (Stop hook captures it into the
    /// sidecar). Rendered as a secondary line under `description` on the
    /// session row when present.
    pub last_response: Option<String>,
    pub last_activity: std::time::SystemTime,
    /// Exposed so the search bar can scan the full transcript body, not just
    /// the cached description.
    pub transcript_path: String,
}

pub struct ResumePlan {
    pub command: String,
    pub cwd: String,
}

/// Snapshot for the per-tab session bar at the bottom of agent tabs.
/// `last_activity` falls back from `last_prompt_at` → `attention_at` →
/// `started_at`. Pending-fork sidecars (no real session yet) still get an
/// entry so the bar can render the fork's parent timestamp.
pub struct SessionBarInfo {
    pub tool: String,
    pub last_activity: Option<std::time::SystemTime>,
    pub fork_available: bool,
    /// Size of the session transcript on disk, in bytes. `None` when the tab
    /// has no transcript path yet or the file can't be stat'd (fork placeholder,
    /// just-started session). Drives the "size" readout on the session bar.
    pub transcript_bytes: Option<u64>,
}

/// `None` for terminals without an agent sidecar (plain shells), so the
/// session bar widget hides itself for non-agent tabs.
pub fn session_bar_info(tab_id: &str) -> Option<SessionBarInfo> {
    let sidecar = read_sidecar(tab_id)?;
    if sidecar.session_id.is_empty() {
        return None;
    }
    let tool = if sidecar.tool.is_empty() {
        "claude".to_string()
    } else {
        sidecar.tool.clone()
    };
    let last_activity = sidecar
        .last_prompt_at
        .as_deref()
        .and_then(parse_iso8601_z)
        .or_else(|| sidecar.attention_at.as_deref().and_then(parse_iso8601_z))
        .or_else(|| {
            if sidecar.started_at.is_empty() {
                None
            } else {
                parse_iso8601_z(&sidecar.started_at)
            }
        });
    let fork_available = !(sidecar.pending_fork && is_pending_session_id(&sidecar.session_id))
        && (sidecar.transcript_path.is_empty()
            || Path::new(&sidecar.transcript_path).exists())
        && matches!(tool.as_str(), "claude" | "codex");
    let transcript_bytes = if sidecar.transcript_path.is_empty() {
        None
    } else {
        std::fs::metadata(&sidecar.transcript_path)
            .ok()
            .map(|m| m.len())
    };
    Some(SessionBarInfo {
        tool,
        last_activity,
        fork_available,
        transcript_bytes,
    })
}

/// Like [`ResumePlan`] but also carries the parent session id + tool so the
/// caller can pre-seed a pending sidecar for the spawned fork tab.
pub struct ForkPlan {
    pub command: String,
    pub cwd: String,
    pub tool: String,
    pub parent_session_id: String,
}

fn sidecar_dir() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".config").join("limux-tabs"))
}

/// Exposed so the GUI can install a `gio::FileMonitor` on the directory.
pub fn sidecar_dir_path() -> Option<PathBuf> {
    sidecar_dir()
}

fn sidecar_path(tab_id: &str) -> Option<PathBuf> {
    Some(sidecar_dir()?.join(format!("{tab_id}.json")))
}

/// Format `now` as `YYYY-MM-DDTHH:MM:SSZ`. Matches the hook scripts'
/// `date -u +%Y-%m-%dT%H:%M:%SZ`, so values written from Rust and bash
/// compare/parse identically.
fn now_iso8601_z() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (year, month, day, hour, minute, second) = civil_from_secs(secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Inverse of [`days_from_civil`] + clock split, for [`now_iso8601_z`].
fn civil_from_secs(secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let day_count = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400) as u32;
    let hour = tod / 3600;
    let minute = (tod % 3600) / 60;
    let second = tod % 60;
    let z = day_count + 719468;
    let era = z.div_euclid(146097);
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i32 + (era as i32) * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, hour, minute, second)
}

/// Pre-seed the sidecar for a new fork tab — called from the "Fork Session"
/// menu BEFORE the child agent process starts. Lets the new row appear in
/// Recent Sessions immediately (otherwise SessionStart would write the
/// parent's session id and the row would dedupe away).
pub fn seed_pending_fork_sidecar(
    tab_id: &str,
    tool: &str,
    cwd: &str,
    parent_session_id: &str,
) {
    let Some(path) = sidecar_path(tab_id) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let now = now_iso8601_z();
    let body = serde_json::json!({
        "tab_id": tab_id,
        "tool": tool,
        "session_id": pending_session_id(tab_id),
        "transcript_path": "",
        "cwd": cwd,
        "started_at": now,
        "attention_at": now,
        "last_prompt": null,
        "state": "idle",
        "graceful_exit": false,
        "pending_fork": true,
        "parent_session_id": parent_session_id,
    });
    let Ok(serialized) = serde_json::to_vec_pretty(&body) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &serialized).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Resume plan for tab restore. None if sidecar missing/unparseable,
/// `graceful_exit=true` (user typed /exit — don't auto-resume), transcript
/// gone, or unknown `tool`.
pub fn lookup_resume(tab_id: &str) -> Option<ResumePlan> {
    let plan = resume_plan_for(tab_id)?;
    if read_sidecar(tab_id).map(|s| s.graceful_exit).unwrap_or(false) {
        return None;
    }
    Some(plan)
}

/// Resume plan ignoring `graceful_exit` (user explicitly clicked the
/// recent-sessions row). Still requires the transcript to exist.
pub fn resume_plan_for(tab_id: &str) -> Option<ResumePlan> {
    let sidecar = read_sidecar(tab_id)?;
    if sidecar.session_id.is_empty() {
        return None;
    }
    // Pending fork: the child agent never produced its real session id (e.g.
    // limux quit before the user submitted a prompt). Re-run the fork
    // command against the parent so closing/reopening preserves intent.
    if sidecar.pending_fork && is_pending_session_id(&sidecar.session_id) {
        let parent = sidecar.parent_session_id.as_deref()?;
        if parent.is_empty() {
            return None;
        }
        let command = match sidecar.tool.as_str() {
            "" | "claude" => format!("claude --resume {parent} --fork-session"),
            "codex" => format!("codex fork {parent}"),
            _ => return None,
        };
        return Some(ResumePlan {
            command,
            cwd: sidecar.cwd,
        });
    }
    if !sidecar.transcript_path.is_empty()
        && !Path::new(&sidecar.transcript_path).exists()
    {
        return None;
    }
    let command = match sidecar.tool.as_str() {
        // Empty = legacy sidecars predating the `tool` field.
        "" | "claude" => format!("claude --resume {}", sidecar.session_id),
        "codex" => format!("codex resume {}", sidecar.session_id),
        _ => return None,
    };
    Some(ResumePlan {
        command,
        cwd: sidecar.cwd,
    })
}

/// Fork plan for the "Fork Session" tab-menu action — branches the agent
/// session into a fresh thread, leaving the original transcript untouched.
/// - claude: `claude --resume <id> --fork-session`
/// - codex:  `codex fork <id>` (codex CLI ≥ ~0.x; see openai/codex#4514)
/// Returns None if the sidecar is missing, has no session_id, the transcript
/// is gone, or the tool is unknown.
pub fn fork_plan_for(tab_id: &str) -> Option<ForkPlan> {
    let sidecar = read_sidecar(tab_id)?;
    if sidecar.session_id.is_empty() {
        return None;
    }
    // Don't offer fork on a placeholder sidecar — there's no real session
    // to branch from yet.
    if sidecar.pending_fork && is_pending_session_id(&sidecar.session_id) {
        return None;
    }
    if !sidecar.transcript_path.is_empty()
        && !Path::new(&sidecar.transcript_path).exists()
    {
        return None;
    }
    let tool = if sidecar.tool.is_empty() {
        "claude".to_string()
    } else {
        sidecar.tool
    };
    let command = match tool.as_str() {
        "claude" => format!("claude --resume {} --fork-session", sidecar.session_id),
        "codex" => format!("codex fork {}", sidecar.session_id),
        _ => return None,
    };
    Some(ForkPlan {
        command,
        cwd: sidecar.cwd,
        tool,
        parent_session_id: sidecar.session_id,
    })
}

fn read_sidecar(tab_id: &str) -> Option<Sidecar> {
    let path = sidecar_path(tab_id)?;
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Maps a tab_id to its session_id so recent-sessions clicks can be
/// re-pointed at a live tab sharing the same session (avoiding stale tab_id
/// resolution in pane::tab_title and the click handler).
pub fn session_id_for_tab(tab_id: &str) -> Option<String> {
    let sidecar = read_sidecar(tab_id)?;
    if sidecar.session_id.is_empty()
        || (sidecar.pending_fork && is_pending_session_id(&sidecar.session_id))
    {
        None
    } else {
        Some(sidecar.session_id)
    }
}

/// `RecentSession` straight from the sidecar without requiring a transcript
/// on disk yet — used by per-workspace session expansion so fresh agent
/// sessions show up immediately, not only after the first response.
pub fn session_for_tab(tab_id: &str) -> Option<RecentSession> {
    let sidecar = read_sidecar(tab_id)?;
    if sidecar.session_id.is_empty() {
        return None;
    }
    let tool = if sidecar.tool.is_empty() {
        "claude".to_string()
    } else {
        sidecar.tool
    };
    let last_activity = sidecar_path(tab_id)
        .and_then(|p| std::fs::metadata(&p).ok())
        .and_then(|m| m.modified().ok())
        .unwrap_or_else(std::time::SystemTime::now);
    let is_pending =
        sidecar.pending_fork && is_pending_session_id(&sidecar.session_id);
    let title = if is_pending {
        title_for(&sidecar.cwd, sidecar.parent_session_id.as_deref().unwrap_or(""))
    } else {
        sidecar
            .last_title
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| title_for(&sidecar.cwd, &sidecar.session_id))
    };
    let description = if is_pending {
        pending_fork_description(sidecar.parent_session_id.as_deref())
    } else {
        sidecar
            .last_prompt
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if sidecar.transcript_path.is_empty()
                    || !Path::new(&sidecar.transcript_path).exists()
                {
                    String::new()
                } else {
                    session_description(&sidecar.transcript_path, &tool).unwrap_or_default()
                }
            })
    };
    Some(RecentSession {
        tab_id: tab_id.to_string(),
        tool,
        cwd: sidecar.cwd,
        session_id: sidecar.session_id,
        title,
        description,
        last_response: sidecar
            .last_response
            .filter(|s| !s.trim().is_empty()),
        last_activity,
        transcript_path: sidecar.transcript_path,
    })
}

/// One entry per tab needing a sidebar badge: `attention: true` (unread
/// turn-complete), `state == "working"` (mid-turn), or `state == "waiting"`
/// (mid-turn but blocked on a question / permission). Idle sidecars skipped.
pub fn read_attention_entries() -> Vec<AttentionEntry> {
    let Some(dir) = sidecar_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(sidecar) = serde_json::from_slice::<Sidecar>(&bytes) else {
            continue;
        };
        let is_active = matches!(sidecar.state.as_deref(), Some("working") | Some("waiting"));
        if !sidecar.attention && !is_active {
            continue;
        }
        out.push(AttentionEntry {
            tab_id: stem.to_string(),
            attention: sidecar.attention,
            state: sidecar.state,
        });
    }
    out
}

/// Atomically flip `attention` to false. No-op / silent on errors — runs
/// from the GTK main loop.
pub fn clear_attention(tab_id: &str) {
    let Some(path) = sidecar_path(tab_id) else {
        return;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    let Some(map) = value.as_object_mut() else {
        return;
    };
    let was_set = map.get("attention").and_then(|v| v.as_bool()).unwrap_or(false);
    if !was_set {
        return;
    }
    // Preserve `attention_at` — recent-sessions orders by it as monotonic
    // "last turn-complete" so reads don't reshuffle the list.
    map.insert("attention".to_string(), serde_json::Value::Bool(false));
    let Ok(serialized) = serde_json::to_vec_pretty(&value) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &serialized).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Atomically downgrade `state: "waiting"` (red, blocked on input) back to
/// `"working"` (yellow) — limux's "mark as read" for the waiting state, called
/// when the user focuses the tab. The agent is still mid-turn, so we drop to
/// `working` rather than `idle`. No-op unless the sidecar is currently
/// `"waiting"`, so it never disturbs working/idle nor races the agent's own
/// transitions. Silent on errors — runs from the GTK main loop.
pub fn clear_waiting(tab_id: &str) {
    let Some(path) = sidecar_path(tab_id) else {
        return;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    let Some(map) = value.as_object_mut() else {
        return;
    };
    if map.get("state").and_then(|v| v.as_str()) != Some("waiting") {
        return;
    }
    map.insert(
        "state".to_string(),
        serde_json::Value::String("working".to_string()),
    );
    let Ok(serialized) = serde_json::to_vec_pretty(&value) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &serialized).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// True if the Claude transcript's last *conversational* entry — ignoring
/// `file-history-snapshot` / `system` meta and `tool_result` echoes — is the
/// `[Request interrupted by user]` marker. That means the user pressed Esc and
/// hasn't resumed. Claude fires NO hook on interrupt (Stop only fires on a
/// natural turn end), so this is the only signal limux has that an agent stopped
/// working without completing. Scans only the file tail.
///
/// Precise by construction: during genuine work the trailing entry is always an
/// assistant message or a tool_use/tool_result — never the marker — so a long
/// single tool call never trips this.
fn transcript_ends_interrupted(transcript_path: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    if transcript_path.is_empty() {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(transcript_path) else {
        return false;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    // 256 KiB tail comfortably holds the last several JSONL entries even with
    // large tool payloads; we only need the trailing conversational turn.
    const TAIL: u64 = 256 * 1024;
    if file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).is_err() {
        return false;
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return false;
    }
    // The tail may slice the first line mid-record; from_utf8_lossy + a failed
    // parse on that partial line (skipped below) keeps us safe.
    let buf = String::from_utf8_lossy(&bytes);
    for line in buf.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue; // sliced partial first line, or non-JSON — skip
        };
        match v.get("type").and_then(|t| t.as_str()) {
            // Real assistant output after any earlier interrupt → still a live
            // turn (or a completed one); not an unresumed interrupt.
            Some("assistant") => return false,
            Some("user") => {
                let content = v.get("message").and_then(|m| m.get("content"));
                // tool_result entries are user-typed but not a turn boundary.
                let is_tool_result = content
                    .and_then(|c| c.as_array())
                    .map(|arr| {
                        arr.iter().any(|p| {
                            p.get("type").and_then(|t| t.as_str()) == Some("tool_result")
                        })
                    })
                    .unwrap_or(false);
                if is_tool_result {
                    continue;
                }
                let text = match content {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(serde_json::Value::Array(arr)) => arr
                        .iter()
                        .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"))
                        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                        .collect::<Vec<_>>()
                        .join(" "),
                    _ => String::new(),
                };
                return text.contains("Request interrupted by user");
            }
            // file-history-snapshot / system / summary — skip, keep walking up.
            _ => continue,
        }
    }
    false
}

/// Reset to `idle` any Claude sidecar stuck in `working`/`waiting` whose
/// transcript now ends in an interrupt marker. Returns true if any sidecar
/// changed, so the caller can refresh the sidebar tints. Called on the 1 s
/// heartbeat; cheap — only the handful of currently-active claude sidecars
/// trigger a transcript tail-read. Codex tracks interrupts via its own hooks
/// (different transcript format / location), so this is claude-only.
pub fn reconcile_interrupted_claude() -> bool {
    // Per-transcript mtime cache so we tail-read only when the file actually
    // changed since our last look. The interrupt marker always bumps mtime, so
    // an unchanged mtime guarantees an unchanged verdict — safe to skip. The big
    // win is a long single tool call: the working tab's transcript mtime is
    // frozen for its whole duration, so without this we'd re-read 256 KiB every
    // second to keep concluding "not interrupted". Runs only on the GTK main
    // thread, so thread_local is sound.
    thread_local! {
        static SEEN_MTIME: std::cell::RefCell<
            std::collections::HashMap<String, std::time::SystemTime>,
        > = std::cell::RefCell::new(std::collections::HashMap::new());
    }
    let Some(dir) = sidecar_dir() else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    let mut changed = false;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(sidecar) = serde_json::from_slice::<Sidecar>(&bytes) else {
            continue;
        };
        if sidecar.tool != "claude" {
            continue;
        }
        if !matches!(sidecar.state.as_deref(), Some("working") | Some("waiting")) {
            continue;
        }
        // Skip the tail-read when the transcript hasn't changed since last tick.
        // We record the mtime *before* reading, so a write landing between the
        // stat and the read just shows up as a fresh mtime next tick — never a
        // missed interrupt. (Empty/unstattable path → mtime None → never cached,
        // so transcript_ends_interrupted still runs and returns false cheaply.)
        let mtime = std::fs::metadata(&sidecar.transcript_path)
            .and_then(|m| m.modified())
            .ok();
        if let Some(m) = mtime {
            let unchanged =
                SEEN_MTIME.with(|c| c.borrow().get(&sidecar.transcript_path) == Some(&m));
            if unchanged {
                continue;
            }
            SEEN_MTIME.with(|c| {
                c.borrow_mut().insert(sidecar.transcript_path.clone(), m);
            });
        }
        if !transcript_ends_interrupted(&sidecar.transcript_path) {
            continue;
        }
        let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let Some(map) = value.as_object_mut() else {
            continue;
        };
        map.insert(
            "state".to_string(),
            serde_json::Value::String("idle".to_string()),
        );
        let Ok(serialized) = serde_json::to_vec_pretty(&value) else {
            continue;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &serialized).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
            changed = true;
        }
    }
    changed
}

/// Persist the tab's current tab-strip label into its sidecar so the Recent
/// Sessions row keeps that title after the tab is closed (instead of falling
/// back to the cwd basename). No-op if no sidecar exists yet (terminal has
/// no agent session) — we never create sidecars from this path, only update.
pub fn write_last_title(tab_id: &str, title: &str) {
    let trimmed = title.trim();
    let Some(path) = sidecar_path(tab_id) else {
        return;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    let Some(map) = value.as_object_mut() else {
        return;
    };
    let existing = map
        .get("last_title")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if existing == trimmed {
        return;
    }
    if trimmed.is_empty() {
        map.remove("last_title");
    } else {
        map.insert(
            "last_title".to_string(),
            serde_json::Value::String(trimmed.to_string()),
        );
    }
    let Ok(serialized) = serde_json::to_vec_pretty(&value) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &serialized).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// `(tab_id, sidecar_mtime)` snapshot — lets the UI detect listing changes
/// without parsing transcripts.
pub fn sidecar_snapshot() -> Vec<(String, std::time::SystemTime)> {
    let Some(dir) = sidecar_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let mtime = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        out.push((stem.to_string(), mtime));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Most-recent-N agent sessions for the sidebar. Best-effort: malformed
/// sidecars/transcripts are skipped.
pub fn recent_sessions(limit: usize) -> Vec<RecentSession> {
    let Some(dir) = sidecar_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };

    // Rank by activity before parsing transcripts so parse cost only hits
    // the top `limit` entries.
    struct Candidate {
        tab_id: String,
        tool: String,
        cwd: String,
        session_id: String,
        transcript_path: String,
        attention_at: Option<std::time::SystemTime>,
        started_at: Option<std::time::SystemTime>,
        transcript_mtime: Option<std::time::SystemTime>,
        last_activity: std::time::SystemTime,
        /// Dedupe tiebreaker: between a dead pre-resume sidecar and a live
        /// post-resume sidecar for the same session_id, the live one has the
        /// fresher mtime, so we keep it.
        sidecar_mtime: std::time::SystemTime,
        /// Wins over transcript-parsed description — UserPromptSubmit fires
        /// before claude writes the message to the JSONL.
        last_prompt: Option<String>,
        /// Forking-from-X placeholder row (no transcript yet). Skips the
        /// transcript-existence filter and uses parent's id for the
        /// description fallback.
        pending_fork: bool,
        parent_session_id: Option<String>,
        last_title: Option<String>,
        last_response: Option<String>,
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(sidecar) = serde_json::from_slice::<Sidecar>(&bytes) else {
            continue;
        };
        if sidecar.session_id.is_empty() {
            continue;
        }
        let is_pending = sidecar.pending_fork
            && is_pending_session_id(&sidecar.session_id);
        let tool = if sidecar.tool.is_empty() {
            "claude".to_string()
        } else {
            sidecar.tool
        };
        let sidecar_mtime = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        // Per-sidecar inputs; final `last_activity` is computed post-loop
        // via cross-sibling propagation by session_id.
        let attention_at_opt = sidecar.attention_at.as_deref().and_then(parse_iso8601_z);
        let started_at_opt = if sidecar.started_at.is_empty() {
            None
        } else {
            parse_iso8601_z(&sidecar.started_at)
        };
        let transcript_mtime_opt = if sidecar.transcript_path.is_empty() {
            None
        } else {
            std::fs::metadata(&sidecar.transcript_path)
                .and_then(|m| m.modified())
                .ok()
        };
        candidates.push(Candidate {
            tab_id: stem.to_string(),
            tool,
            cwd: sidecar.cwd,
            session_id: sidecar.session_id,
            transcript_path: sidecar.transcript_path,
            attention_at: attention_at_opt,
            started_at: started_at_opt,
            transcript_mtime: transcript_mtime_opt,
            last_activity: sidecar_mtime,
            sidecar_mtime,
            last_prompt: sidecar.last_prompt,
            pending_fork: is_pending,
            parent_session_id: sidecar.parent_session_id,
            last_title: sidecar.last_title,
            last_response: sidecar.last_response,
        });
    }

    // Propagate activity across sibling sidecars sharing a session_id:
    // clicking a recent-session row writes a fresh sidecar with new
    // started_at and no attention_at, which would push it to the top in
    // isolation. Per-session activity:
    //   1. max(attention_at) across siblings — real turn-complete bumps it.
    //   2. else min(started_at) — original creation, click-resume doesn't reorder.
    //   3. else min(transcript_mtime).
    //   4. else sidecar mtime.
    // INVARIANT (see memory: recent_sessions_ordering.md): SessionStart
    // capture hooks must preserve `attention_at`/`started_at` across
    // sub-events (compact/resume/clear), or this ordering collapses.
    use std::collections::HashMap;
    struct SessionActivity {
        attention_at: Option<std::time::SystemTime>,
        started_at: Option<std::time::SystemTime>,
        transcript_mtime: Option<std::time::SystemTime>,
    }
    let mut by_session: HashMap<String, SessionActivity> = HashMap::new();
    for c in &candidates {
        let entry = by_session
            .entry(c.session_id.clone())
            .or_insert(SessionActivity {
                attention_at: None,
                started_at: None,
                transcript_mtime: None,
            });
        if let Some(at) = c.attention_at {
            entry.attention_at = Some(entry.attention_at.map_or(at, |prev| prev.max(at)));
        }
        if let Some(at) = c.started_at {
            entry.started_at = Some(entry.started_at.map_or(at, |prev| prev.min(at)));
        }
        if let Some(at) = c.transcript_mtime {
            entry.transcript_mtime =
                Some(entry.transcript_mtime.map_or(at, |prev| prev.min(at)));
        }
    }
    for c in &mut candidates {
        if let Some(activity) = by_session.get(&c.session_id) {
            c.last_activity = activity
                .attention_at
                .or(activity.started_at)
                .or(activity.transcript_mtime)
                .unwrap_or(c.sidecar_mtime);
        }
    }
    // Deleted transcript = unresumable, would only produce dead clicks.
    // Pending forks have no transcript yet but are still valid placeholder
    // rows — keep them (clicking still produces a fresh fork command).
    candidates.retain(|c| {
        c.pending_fork
            || (!c.transcript_path.is_empty() && Path::new(&c.transcript_path).exists())
    });

    // Tiebreak on sidecar mtime so when siblings share a transcript, the
    // live tab's sidecar (most recently hook-written) beats orphan ones.
    candidates.sort_by(|a, b| {
        b.last_activity
            .cmp(&a.last_activity)
            .then_with(|| b.sidecar_mtime.cmp(&a.sidecar_mtime))
    });

    // Dedupe by session_id; survivor is the live tab's sidecar (per the
    // sort above) — what `navigate_to_tab` needs to avoid duplicates.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    candidates.retain(|c| seen.insert(c.session_id.clone()));

    candidates.truncate(limit);

    candidates
        .into_iter()
        .map(|c| {
            let title = if c.pending_fork {
                title_for(&c.cwd, c.parent_session_id.as_deref().unwrap_or(""))
            } else {
                // Prefer the persisted last tab-strip label so closed-tab rows
                // keep the meaningful title (rename / shell-set) instead of
                // collapsing to the cwd basename = workspace name.
                c.last_title
                    .as_deref()
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| title_for(&c.cwd, &c.session_id))
            };
            // `last_prompt` is fresher than the transcript: UserPromptSubmit
            // fires before claude appends the message to the JSONL.
            let description = if c.pending_fork {
                pending_fork_description(c.parent_session_id.as_deref())
            } else {
                c.last_prompt
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        session_description(&c.transcript_path, &c.tool).unwrap_or_default()
                    })
            };
            RecentSession {
                tab_id: c.tab_id,
                tool: c.tool,
                cwd: c.cwd,
                session_id: c.session_id,
                title,
                description,
                last_response: c.last_response.filter(|s| !s.trim().is_empty()),
                last_activity: c.last_activity,
                transcript_path: c.transcript_path,
            }
        })
        .collect()
}

fn pending_fork_description(parent_session_id: Option<&str>) -> String {
    match parent_session_id {
        Some(id) if id.len() >= 8 => format!("Forking from {}…", &id[..8]),
        Some(id) if !id.is_empty() => format!("Forking from {id}…"),
        _ => "Forking session…".to_string(),
    }
}

fn title_for(cwd: &str, session_id: &str) -> String {
    let home = dirs::home_dir().and_then(|p| p.to_str().map(|s| s.to_string()));
    if let Some(home) = home.as_deref() {
        if cwd == home {
            return "~".to_string();
        }
    }
    if let Some(name) = Path::new(cwd).file_name().and_then(|s| s.to_str()) {
        if !name.is_empty() {
            return name.to_string();
        }
    }
    if session_id.len() >= 8 {
        return session_id[..8].to_string();
    }
    session_id.to_string()
}

/// One-line session description from the transcript tail (last 256 KB).
/// Priority — claude: ai-title → last-prompt → latest user message.
/// Codex (no auto-title): event_msg user_message → response_item user.
fn session_description(path: &str, tool: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let bytes = read_tail(Path::new(path), 256 * 1024).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;

    // Walk forward; last occurrence wins (claude rewrites ai-title /
    // last-prompt periodically).
    let mut latest_ai_title: Option<String> = None;
    let mut latest_last_prompt: Option<String> = None;
    let mut latest_user_message: Option<String> = None;

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };

        match tool {
            "codex" => {
                if let Some(raw) = extract_codex_user_text(&value) {
                    if let Some(clean) = sanitize_prompt(&raw) {
                        latest_user_message = Some(clean);
                    }
                }
            }
            _ => {
                if let Some(t) = extract_claude_ai_title(&value) {
                    latest_ai_title = Some(truncate_chars(t.trim(), 140));
                }
                if let Some(p) = extract_claude_last_prompt(&value) {
                    if let Some(clean) = sanitize_prompt(&p) {
                        latest_last_prompt = Some(clean);
                    }
                }
                if let Some(raw) = extract_claude_user_text(&value) {
                    if let Some(clean) = sanitize_prompt(&raw) {
                        latest_user_message = Some(clean);
                    }
                }
            }
        }
    }

    latest_ai_title
        .or(latest_last_prompt)
        .or(latest_user_message)
}

/// Concatenated lowercased user prompts from the transcript tail (slash
/// commands / system reminders / env blobs stripped). Powers the Recent
/// Sessions full-body search. None if unreadable or no user prompts.
pub fn transcript_prompt_haystack(path: &str, tool: &str, max_bytes: usize) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let bytes = read_tail(Path::new(path), max_bytes).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;

    let skip_prefixes = [
        "<command-name>",
        "<local-command-caveat>",
        "<system-reminder>",
        "<environment_context>",
        "<command-stdout>",
    ];

    let mut out = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let extracted = match tool {
            "codex" => extract_codex_user_text(&value),
            _ => extract_claude_user_text(&value),
        };
        let Some(raw) = extracted else { continue };
        let raw_trim = raw.trim();
        if raw_trim.is_empty() {
            continue;
        }
        if skip_prefixes.iter().any(|p| raw_trim.starts_with(p)) {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(raw_trim);
    }
    if out.is_empty() {
        return None;
    }
    Some(out.to_lowercase())
}

/// Cache key for `transcript_prompt_haystack`.
pub fn transcript_mtime(path: &str) -> Option<std::time::SystemTime> {
    if path.is_empty() {
        return None;
    }
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Tail read that drops a leading partial line so callers always parse
/// whole JSONL records.
fn read_tail(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let take = (max_bytes as u64).min(len);
    let start = len - take;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; take as usize];
    f.read_exact(&mut buf)?;
    if start > 0 {
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            buf.drain(..=nl);
        }
    }
    Ok(buf)
}

/// `{"type":"ai-title","aiTitle":"...","sessionId":"..."}` — claude's
/// periodic auto-generated session title.
fn extract_claude_ai_title(value: &serde_json::Value) -> Option<String> {
    if value.get("type").and_then(|v| v.as_str()) != Some("ai-title") {
        return None;
    }
    let title = value.get("aiTitle").and_then(|v| v.as_str())?;
    if title.trim().is_empty() {
        None
    } else {
        Some(title.to_string())
    }
}

/// `{"type":"last-prompt","lastPrompt":"...","sessionId":"..."}` — claude's
/// per-prompt bookkeeping line with the most recent prompt text.
fn extract_claude_last_prompt(value: &serde_json::Value) -> Option<String> {
    if value.get("type").and_then(|v| v.as_str()) != Some("last-prompt") {
        return None;
    }
    value
        .get("lastPrompt")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Claude transcript user row:
///   { type:"user", isMeta:false, message:{ role:"user", content: "..."|[...] } }
/// None for meta/command/system rows.
fn extract_claude_user_text(value: &serde_json::Value) -> Option<String> {
    if value.get("type").and_then(|v| v.as_str()) != Some("user") {
        return None;
    }
    if value.get("isMeta").and_then(|v| v.as_bool()).unwrap_or(false) {
        return None;
    }
    let message = value.get("message")?;
    if message.get("role").and_then(|v| v.as_str()) != Some("user") {
        return None;
    }
    let content = message.get("content")?;
    let text = if let Some(s) = content.as_str() {
        s.to_string()
    } else if let Some(arr) = content.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(t);
            }
        }
        out
    } else {
        return None;
    };
    Some(text)
}

/// Codex user-message shapes:
///   1. TUI input: { type:"event_msg", payload:{ type:"user_message", message:"..." } }
///   2. API-fmt:   { type:"response_item", payload:{ type:"message", role:"user",
///                   content:[{ type:"input_text", text:"..." }] } }
fn extract_codex_user_text(value: &serde_json::Value) -> Option<String> {
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let payload = value.get("payload")?;

    if kind == "event_msg" && payload.get("type").and_then(|v| v.as_str()) == Some("user_message") {
        let msg = payload.get("message").and_then(|v| v.as_str())?;
        if msg.is_empty() {
            return None;
        }
        return Some(msg.to_string());
    }

    if kind != "response_item" {
        return None;
    }
    if payload.get("type").and_then(|v| v.as_str()) != Some("message") {
        return None;
    }
    if payload.get("role").and_then(|v| v.as_str()) != Some("user") {
        return None;
    }
    let arr = payload.get("content")?.as_array()?;
    let mut out = String::new();
    for item in arr {
        let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if kind != "input_text" && kind != "text" {
            continue;
        }
        if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(t);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Strip non-user "user" turns (slash commands, system reminders, env
/// blobs), squash whitespace, truncate. None if effectively empty.
fn sanitize_prompt(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let skip_prefixes = [
        "<command-name>",
        "<local-command-caveat>",
        "<system-reminder>",
        "<environment_context>",
        "<command-stdout>",
    ];
    if skip_prefixes.iter().any(|p| trimmed.starts_with(p)) {
        return None;
    }

    let mut collapsed = String::with_capacity(trimmed.len().min(160));
    let mut last_was_space = false;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                collapsed.push(' ');
                last_was_space = true;
            }
        } else {
            collapsed.push(ch);
            last_was_space = false;
        }
    }
    let collapsed = collapsed.trim().to_string();
    if collapsed.is_empty() {
        return None;
    }
    Some(truncate_chars(&collapsed, 140))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Delete sidecars older than [`SIDECAR_GC_AFTER_DAYS`] by `started_at`
/// (fallback: mtime). Best-effort — runs at startup, must never block
/// window creation.
pub fn gc_stale_sidecars() {
    let Some(dir) = sidecar_dir() else { return };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let cutoff = std::time::SystemTime::now()
        - std::time::Duration::from_secs(SIDECAR_GC_AFTER_DAYS * 24 * 60 * 60);

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let stale = file_started_before(&path, cutoff)
            .unwrap_or_else(|| file_mtime_before(&path, cutoff));
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn file_started_before(path: &Path, cutoff: std::time::SystemTime) -> Option<bool> {
    let bytes = std::fs::read(path).ok()?;
    let sidecar: Sidecar = serde_json::from_slice(&bytes).ok()?;
    if sidecar.started_at.is_empty() {
        return None;
    }
    let started = parse_iso8601_z(&sidecar.started_at)?;
    Some(started < cutoff)
}

fn file_mtime_before(path: &Path, cutoff: std::time::SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| t < cutoff)
        .unwrap_or(false)
}

/// Parse "YYYY-MM-DDTHH:MM:SSZ" into a SystemTime. None on any malformed input.
fn parse_iso8601_z(s: &str) -> Option<std::time::SystemTime> {
    if s.len() != 20 || !s.ends_with('Z') {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year: i32 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: u32 = s[11..13].parse().ok()?;
    let minute: u32 = s[14..16].parse().ok()?;
    let second: u32 = s[17..19].parse().ok()?;
    let secs = days_from_civil(year, month, day) * 86400
        + (hour as i64) * 3600
        + (minute as i64) * 60
        + second as i64;
    if secs < 0 {
        return None;
    }
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64))
}

/// Howard Hinnant's days_from_civil: (Y,M,D) → days since 1970-01-01.
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u32;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era as i64) * 146097 + doe as i64 - 719468
}

#[cfg(test)]
mod tests {
    use super::*;

    /// HOME override is process-wide; serialize against parallel tests.
    static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn parses_iso8601() {
        let t = parse_iso8601_z("2026-04-27T12:53:56Z").unwrap();
        let secs = t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        // 2026-04-27 12:53:56 UTC → 1777294436 (matches `date -u -d ... +%s`).
        assert_eq!(secs, 1777294436);
    }

    #[test]
    fn rejects_malformed() {
        assert!(parse_iso8601_z("nope").is_none());
        assert!(parse_iso8601_z("2026-04-27T12:53:56").is_none());
        assert!(parse_iso8601_z("2026-04-27 12:53:56Z").is_none());
    }

    #[test]
    fn extracts_claude_user_text_skips_meta_and_commands() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"user","isMeta":false,"message":{"role":"user","content":"hello world"}}"#,
        ).unwrap();
        assert_eq!(extract_claude_user_text(&v).as_deref(), Some("hello world"));

        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"<meta>"}}"#,
        ).unwrap();
        assert!(extract_claude_user_text(&v).is_none(), "isMeta filtered at extract");

        // Slash-commands extract raw but sanitize_prompt drops them.
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"user","message":{"role":"user","content":"<command-name>/clear</command-name>"}}"#,
        ).unwrap();
        let raw = extract_claude_user_text(&v).unwrap();
        assert!(sanitize_prompt(&raw).is_none());

        let v: serde_json::Value =
            serde_json::from_str(r#"{"type":"file-history-snapshot"}"#).unwrap();
        assert!(extract_claude_user_text(&v).is_none());
    }

    #[test]
    fn extracts_codex_user_text_from_response_item() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"refactor the parser"}]}}"#,
        ).unwrap();
        assert_eq!(
            extract_codex_user_text(&v).as_deref(),
            Some("refactor the parser")
        );

        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>cwd</environment_context>"}]}}"#,
        ).unwrap();
        let raw = extract_codex_user_text(&v).unwrap();
        assert!(sanitize_prompt(&raw).is_none());

        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}}"#,
        ).unwrap();
        assert!(extract_codex_user_text(&v).is_none());
    }

    #[test]
    fn extracts_codex_user_text_from_event_msg() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"fix the parser","images":[]}}"#,
        ).unwrap();
        assert_eq!(
            extract_codex_user_text(&v).as_deref(),
            Some("fix the parser")
        );

        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"hi"}}"#,
        ).unwrap();
        assert!(extract_codex_user_text(&v).is_none());
    }

    #[test]
    fn extracts_claude_ai_title_and_last_prompt() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"ai-title","aiTitle":"Fix parser bug","sessionId":"abc"}"#,
        ).unwrap();
        assert_eq!(extract_claude_ai_title(&v).as_deref(), Some("Fix parser bug"));

        let v: serde_json::Value =
            serde_json::from_str(r#"{"type":"ai-title","aiTitle":""}"#).unwrap();
        assert!(extract_claude_ai_title(&v).is_none());

        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"last-prompt","lastPrompt":"how does X work?","sessionId":"abc"}"#,
        ).unwrap();
        assert_eq!(
            extract_claude_last_prompt(&v).as_deref(),
            Some("how does X work?")
        );

        let v: serde_json::Value =
            serde_json::from_str(r#"{"type":"user","message":{"role":"user","content":"x"}}"#).unwrap();
        assert!(extract_claude_ai_title(&v).is_none());
        assert!(extract_claude_last_prompt(&v).is_none());
    }

    #[test]
    fn session_description_priority_claude_ai_title_wins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"first prompt"}}"#, "\n",
                r#"{"type":"last-prompt","lastPrompt":"latest prompt","sessionId":"s"}"#, "\n",
                r#"{"type":"ai-title","aiTitle":"Refactor the parser","sessionId":"s"}"#, "\n",
            ),
        ).unwrap();
        let desc = session_description(path.to_str().unwrap(), "claude").unwrap();
        assert_eq!(desc, "Refactor the parser");
    }

    #[test]
    fn session_description_falls_back_to_last_prompt_then_user_message() {
        let dir = tempfile::tempdir().unwrap();

        let p1 = dir.path().join("a.jsonl");
        std::fs::write(
            &p1,
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"first prompt"}}"#, "\n",
                r#"{"type":"last-prompt","lastPrompt":"my latest","sessionId":"s"}"#, "\n",
            ),
        ).unwrap();
        assert_eq!(
            session_description(p1.to_str().unwrap(), "claude").as_deref(),
            Some("my latest")
        );

        let p2 = dir.path().join("b.jsonl");
        std::fs::write(
            &p2,
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"first thing"}}"#, "\n",
                r#"{"type":"user","message":{"role":"user","content":"latest thing"}}"#, "\n",
            ),
        ).unwrap();
        assert_eq!(
            session_description(p2.to_str().unwrap(), "claude").as_deref(),
            Some("latest thing")
        );
    }

    #[test]
    fn session_description_codex_picks_latest_user_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"first goal"}}"#, "\n",
                r#"{"type":"event_msg","payload":{"type":"agent_message","message":"working"}}"#, "\n",
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"now do this instead"}}"#, "\n",
            ),
        ).unwrap();
        assert_eq!(
            session_description(path.to_str().unwrap(), "codex").as_deref(),
            Some("now do this instead")
        );
    }

    #[test]
    fn recent_sessions_dedupe_picks_live_sidecar_when_transcripts_tie() {
        let _guard = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Two sidecars for the same session_id (dead + live post-resume)
        // share a transcript; live's newer mtime must win dedupe.
        let dir = tempfile::tempdir().unwrap();

        let original_home = std::env::var_os("HOME");
        std::env::set_var("HOME", dir.path());

        let sidecar_dir = dir.path().join(".config/limux-tabs");
        std::fs::create_dir_all(&sidecar_dir).unwrap();

        let transcript = dir.path().join("session.jsonl");
        std::fs::write(
            &transcript,
            r#"{"type":"last-prompt","lastPrompt":"hi","sessionId":"S"}"#,
        )
        .unwrap();

        let make_sidecar = |tab_id: &str| {
            let body = serde_json::json!({
                "tab_id": tab_id,
                "tool": "claude",
                "session_id": "S",
                "transcript_path": transcript.to_str().unwrap(),
                "cwd": "/tmp",
                "started_at": "2026-04-27T12:53:56Z",
                "graceful_exit": false,
            });
            std::fs::write(
                sidecar_dir.join(format!("{tab_id}.json")),
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
        };

        // 20ms gap so live's mtime is strictly later (Linux fs resolution
        // is at least ms).
        make_sidecar("dead-tab-id");
        std::thread::sleep(std::time::Duration::from_millis(20));
        make_sidecar("live-tab-id");

        let recents = recent_sessions(10);
        assert_eq!(recents.len(), 1, "session_id should be deduped");
        assert_eq!(
            recents[0].tab_id, "live-tab-id",
            "dedupe must keep the sidecar with the freshest mtime, not an orphan"
        );

        if let Some(h) = original_home {
            std::env::set_var("HOME", h);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn recent_sessions_ordered_by_attention_at_not_transcript_mtime() {
        let _guard = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // A's last turn-complete (attention_at) is newer; B's transcript was
        // touched more recently (simulated resume). A must rank first —
        // opening B shouldn't push it ahead.
        let dir = tempfile::tempdir().unwrap();
        let original_home = std::env::var_os("HOME");
        std::env::set_var("HOME", dir.path());
        let sidecar_dir = dir.path().join(".config/limux-tabs");
        std::fs::create_dir_all(&sidecar_dir).unwrap();

        let trans_a = dir.path().join("a.jsonl");
        let trans_b = dir.path().join("b.jsonl");
        std::fs::write(&trans_a, "{}").unwrap();
        std::fs::write(&trans_b, "{}").unwrap();

        // A: last turn an hour ago; older transcript.
        std::fs::write(
            sidecar_dir.join("tab-a.json"),
            serde_json::to_vec(&serde_json::json!({
                "tab_id": "tab-a",
                "tool": "claude",
                "session_id": "S-A",
                "transcript_path": trans_a.to_str().unwrap(),
                "cwd": "/tmp/a",
                "started_at": "2026-05-04T10:00:00Z",
                "attention_at": "2026-05-04T11:00:00Z",
            }))
            .unwrap(),
        )
        .unwrap();

        // B: last turn long ago; transcript touched now (fresh resume).
        std::fs::write(
            sidecar_dir.join("tab-b.json"),
            serde_json::to_vec(&serde_json::json!({
                "tab_id": "tab-b",
                "tool": "claude",
                "session_id": "S-B",
                "transcript_path": trans_b.to_str().unwrap(),
                "cwd": "/tmp/b",
                "started_at": "2026-05-04T08:00:00Z",
                "attention_at": "2026-05-04T08:30:00Z",
            }))
            .unwrap(),
        )
        .unwrap();
        // Bump B's transcript mtime > A's — old logic would put B on top.
        let _ = std::fs::File::options()
            .write(true)
            .open(&trans_b)
            .and_then(|f| f.set_len(2));

        let recents = recent_sessions(10);
        let ids: Vec<&str> = recents.iter().map(|r| r.tab_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["tab-a", "tab-b"],
            "attention_at must beat transcript mtime — recent reads/resumes shouldn't reorder",
        );

        if let Some(h) = original_home {
            std::env::set_var("HOME", h);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn read_tail_drops_partial_leading_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let content = "abc\ndefghi\nXYZ\n";
        std::fs::write(&path, content).unwrap();

        // Read > file size → no truncation.
        let bytes = read_tail(&path, 1024).unwrap();
        assert_eq!(bytes, content.as_bytes());

        // Mid-first-line cut → leading partial dropped.
        let bytes = read_tail(&path, 10).unwrap();
        let s = std::str::from_utf8(&bytes).unwrap();
        assert!(!s.starts_with("abc"));
        assert!(s.contains("XYZ"));
    }

    #[test]
    fn sanitize_collapses_whitespace_and_truncates() {
        assert_eq!(
            sanitize_prompt("  hello\n  world  ").unwrap(),
            "hello world"
        );
        assert!(sanitize_prompt("").is_none());
        assert!(sanitize_prompt("   \n\t  ").is_none());
        let long = "a".repeat(200);
        let out = sanitize_prompt(&long).unwrap();
        assert_eq!(out.chars().count(), 140);
        assert!(out.ends_with('…'));
    }

    #[test]
    fn title_for_uses_basename_or_session_prefix() {
        assert_eq!(title_for("/home/serg/dev/limux", "abcd1234efgh"), "limux");
        assert_eq!(title_for("", "abcd1234efgh"), "abcd1234");
        assert_eq!(title_for("/", "deadbeef"), "deadbeef");
    }
}
