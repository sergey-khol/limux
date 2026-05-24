//! Sidecar files written by Claude Code / Codex `SessionStart` hooks to
//! associate a limux tab UUID with the most recent agent session that ran in
//! it. Path: `~/.config/limux-tabs/<tab_id>.json`.
//!
//! Format:
//!     {
//!       "tab_id":          "...",
//!       "tool":            "claude" | "codex",
//!       "session_id":      "...",
//!       "transcript_path": "/.../<id>.jsonl",
//!       "cwd":             "...",
//!       "started_at":      "2026-04-27T12:53:56Z",
//!       "graceful_exit":   false,    // claude only — codex has no SessionEnd
//!       "ended_at":        "..."     // present only when graceful_exit
//!     }
//!
//! On tab restore, limux consults this file. If the JSONL still exists and the
//! session was not gracefully exited, the tab is launched with the appropriate
//! resume command instead of the default shell.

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
    /// ISO-8601 timestamp set by the Stop/notify hooks on each turn-complete
    /// event. Never cleared by limux — only the `attention` boolean flips
    /// when the user reads it. Used by the recent-sessions list as the
    /// "last activity" key so opening/resuming a session doesn't reorder it
    /// (only an actual completed turn does).
    #[serde(default)]
    attention_at: Option<String>,
    /// Most recent user prompt, written by claude's `UserPromptSubmit` hook
    /// (`~/.claude/hooks/limux-prompt.sh`) the moment the user hits enter —
    /// before claude has appended the message to the transcript JSONL.
    /// Lets the sidebar's description line update on submit instead of
    /// waiting for the Stop hook. Truncated to ~500 chars by the hook.
    #[serde(default)]
    last_prompt: Option<String>,
    /// Coarse agent activity: `"working"` (prompt submitted, no Stop yet),
    /// `"idle"` (between turns / session start / session end), or absent
    /// (legacy sidecars before this field existed). Used to drive an
    /// "agent is currently running" indicator on the sidebar, separate
    /// from `attention` (which is the "unread turn-complete" badge).
    #[serde(default)]
    state: Option<String>,
}

/// Per-tab agent state snapshot used by the sidebar highlight logic.
/// Built from the sidecar files in `~/.config/limux-tabs/`. One entry per
/// sidecar that has either `attention=true` OR a non-idle `state` —
/// idle/missing state is the default and needs no visual.
#[derive(Debug, Clone)]
pub struct AttentionEntry {
    pub tab_id: String,
    /// True when the agent finished a turn and the user hasn't focused this
    /// workspace since. Cleared by `clear_attention` from the GTK side.
    pub attention: bool,
    /// `"working"` while a prompt is being answered. Set by `UserPromptSubmit`
    /// hooks, cleared (to `"idle"`) by `Stop` / `SessionEnd` / `SessionStart`.
    /// None for legacy sidecars predating the field.
    pub state: Option<String>,
}

/// One entry in the "Recent Sessions" sidebar section. Built from the sidecar
/// dir, sorted by transcript mtime descending.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct RecentSession {
    pub tab_id: String,
    pub tool: String,
    pub cwd: String,
    pub session_id: String,
    /// Short label (cwd basename, falling back to "~" or "session_id"[..8]).
    pub title: String,
    /// First real user prompt from the transcript, truncated. Empty if none
    /// could be parsed (e.g. fresh session before any user message).
    pub description: String,
    /// Last activity time — transcript file mtime if available, else sidecar mtime.
    pub last_activity: std::time::SystemTime,
    /// Path to the agent's JSONL transcript on disk (empty if the sidecar
    /// didn't record one). Exposed so the search bar can read the file body
    /// to match against every prompt, not just the cached description.
    pub transcript_path: String,
}

pub struct ResumePlan {
    pub command: String,
    pub cwd: String,
}

fn sidecar_dir() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".config").join("limux-tabs"))
}

/// `~/.config/limux-tabs` — exposed so the GUI can install a `gio::FileMonitor`
/// on the directory.
pub fn sidecar_dir_path() -> Option<PathBuf> {
    sidecar_dir()
}

fn sidecar_path(tab_id: &str) -> Option<PathBuf> {
    Some(sidecar_dir()?.join(format!("{tab_id}.json")))
}

/// Look up a sidecar for `tab_id` and return a resume plan if the session is
/// still resumable on tab restore. Returns None for any of:
///   - sidecar missing or unparseable
///   - graceful_exit=true (the user typed /exit, don't auto-resume)
///   - referenced JSONL transcript no longer exists
///   - unknown `tool` value
pub fn lookup_resume(tab_id: &str) -> Option<ResumePlan> {
    let plan = resume_plan_for(tab_id)?;
    if read_sidecar(tab_id).map(|s| s.graceful_exit).unwrap_or(false) {
        return None;
    }
    Some(plan)
}

/// Build a resume plan for `tab_id` ignoring `graceful_exit` (the user clicked
/// the recent-sessions list, so they explicitly want to resume regardless of
/// how the previous tab ended). Still requires the transcript to exist.
pub fn resume_plan_for(tab_id: &str) -> Option<ResumePlan> {
    let sidecar = read_sidecar(tab_id)?;
    if sidecar.session_id.is_empty() {
        return None;
    }
    if !sidecar.transcript_path.is_empty()
        && !Path::new(&sidecar.transcript_path).exists()
    {
        return None;
    }
    let command = match sidecar.tool.as_str() {
        // Default to claude for legacy sidecars written before the `tool` field existed.
        "" | "claude" => format!("claude --resume {}", sidecar.session_id),
        "codex" => format!("codex resume {}", sidecar.session_id),
        _ => return None,
    };
    Some(ResumePlan {
        command,
        cwd: sidecar.cwd,
    })
}

fn read_sidecar(tab_id: &str) -> Option<Sidecar> {
    let path = sidecar_path(tab_id)?;
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Return the `session_id` recorded in `tab_id`'s sidecar, if any. Used by
/// the sidebar to map "this live tab" back to its agent session so a pool
/// entry surfaced by `recent_sessions()` under one tab_id can be re-pointed
/// at a *live* tab_id sharing the same session_id (otherwise pane::tab_title
/// and the click handler resolve against a dead/stale tab_id).
pub fn session_id_for_tab(tab_id: &str) -> Option<String> {
    let sidecar = read_sidecar(tab_id)?;
    if sidecar.session_id.is_empty() {
        None
    } else {
        Some(sidecar.session_id)
    }
}

/// Build a minimal `RecentSession` straight from `tab_id`'s sidecar, without
/// requiring the transcript file to exist yet. Used by the per-workspace
/// session expansion as a fallback when `recent_sessions()` hasn't yet
/// surfaced this session (it filters out entries whose transcript file
/// isn't on disk, so fresh agent sessions where the JSONL hasn't been
/// touched yet wouldn't show up — and the user wants the row to appear as
/// soon as the agent starts, not only after the first response).
///
/// `last_activity` is the sidecar mtime (best signal we have without a
/// transcript). `description` is parsed if the transcript exists, else
/// empty.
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
    let title = title_for(&sidecar.cwd, &sidecar.session_id);
    let description = sidecar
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
        });
    Some(RecentSession {
        tab_id: tab_id.to_string(),
        tool,
        cwd: sidecar.cwd,
        session_id: sidecar.session_id,
        title,
        description,
        last_activity,
        transcript_path: sidecar.transcript_path,
    })
}

/// Scan the sidecar directory and return one entry per tab whose sidecar
/// carries any actionable agent state — either `attention: true` (the agent
/// finished a turn the user hasn't seen) or `state == "working"` (a prompt
/// is currently being answered). Sidecars in the default idle state are
/// skipped so callers don't pay for tabs that need no badge. Best-effort:
/// malformed or unreadable sidecars are silently skipped.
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
        let is_working = sidecar.state.as_deref() == Some("working");
        if !sidecar.attention && !is_working {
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

/// Clear the `attention` flag on `tab_id`'s sidecar by atomically rewriting it
/// with `attention: false` and `attention_at` removed. No-op if the sidecar
/// doesn't exist or is unparseable; errors are silently swallowed (this runs
/// from the GTK main loop).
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
    // Only flip the boolean. `attention_at` is preserved as a monotonic
    // "last turn-complete" timestamp the recent-sessions list orders by.
    map.insert("attention".to_string(), serde_json::Value::Bool(false));
    let Ok(serialized) = serde_json::to_vec_pretty(&value) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &serialized).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Snapshot the sidecar directory: a list of `(tab_id, sidecar_mtime)`. Used
/// by the recent-sessions UI to detect when the listing needs to be rebuilt
/// without parsing any transcripts.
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

/// Build the most-recent-N agent sessions list. Sorted by transcript mtime
/// descending, falling back to sidecar mtime. Each entry has a short title
/// (cwd basename) and a description (first real user prompt from the
/// transcript). Best-effort: malformed sidecars/transcripts are skipped.
pub fn recent_sessions(limit: usize) -> Vec<RecentSession> {
    let Some(dir) = sidecar_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };

    // Rank candidates by activity time *before* parsing transcripts, so we only
    // pay the parse cost on the top `limit` entries.
    struct Candidate {
        tab_id: String,
        tool: String,
        cwd: String,
        session_id: String,
        transcript_path: String,
        /// Per-sidecar attention_at (ISO parsed). Used to derive the
        /// session-wide activity timestamp below.
        attention_at: Option<std::time::SystemTime>,
        /// Per-sidecar started_at (ISO parsed). The MIN across siblings of
        /// the same session_id is used as activity when no attention_at
        /// signal exists — that keeps a row from jumping when the user
        /// clicks it (which writes a fresh sidecar with started_at = now).
        started_at: Option<std::time::SystemTime>,
        /// Transcript file mtime — used as a final fallback only.
        transcript_mtime: Option<std::time::SystemTime>,
        /// Computed below in a propagation pass: the session-wide activity
        /// time used for sorting.
        last_activity: std::time::SystemTime,
        /// Sidecar file mtime — bumped on SessionStart, Stop, and attention
        /// clear. Used as a tiebreaker for dedupe: when two sidecars share a
        /// transcript (a dead pre-resume sidecar + a live post-resume sidecar
        /// for the same `session_id`), the live one always has the fresher
        /// sidecar mtime, so we keep it and discard the dead one.
        sidecar_mtime: std::time::SystemTime,
        /// `last_prompt` carried over from the sidecar — set by the
        /// UserPromptSubmit hook on each submit. Wins over transcript-parsed
        /// description below, since we see it before claude even writes the
        /// message to the transcript JSONL.
        last_prompt: Option<String>,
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
        let tool = if sidecar.tool.is_empty() {
            "claude".to_string()
        } else {
            sidecar.tool
        };
        let sidecar_mtime = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        // Activity inputs are captured per-sidecar here; the actual
        // `last_activity` used for sorting is computed after the loop, where
        // siblings sharing a session_id propagate their signals to each other.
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
        });
    }

    // Propagate activity signals across sibling sidecars sharing a session_id.
    // Clicking a recent-session row spawns a new tab with a fresh tab_id and
    // a fresh SessionStart hook firing, which writes a *second* sidecar for
    // the same session_id with `started_at = now` and no `attention_at`. If
    // we sorted that sidecar in isolation, its fresh started_at would push
    // the row to the top of the list. Instead, compute one activity timestamp
    // per session_id:
    //   1. Max `attention_at` across siblings — a real turn-complete in any
    //      sidecar (live or historical) bumps the session.
    //   2. Else min `started_at` across siblings — the original creation
    //      time, so a click-resume doesn't change the row's position.
    //   3. Else min `transcript_mtime` across siblings.
    //   4. Else the sidecar's own mtime.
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
    // Drop sessions whose transcript file was deleted — we can't resume those,
    // so showing them in the list would just produce dead clicks.
    candidates.retain(|c| {
        !c.transcript_path.is_empty() && Path::new(&c.transcript_path).exists()
    });

    // Sort by activity desc, breaking ties on sidecar mtime desc. The
    // tiebreak matters when several sidecars share a transcript (live tab
    // plus orphan dead-tab sidecars from earlier resumes): the live tab's
    // sidecar always wins because every hook write bumps its mtime past the
    // dead one's frozen timestamp.
    candidates.sort_by(|a, b| {
        b.last_activity
            .cmp(&a.last_activity)
            .then_with(|| b.sidecar_mtime.cmp(&a.sidecar_mtime))
    });

    // Dedupe by session_id, keeping the most-recent sidecar per session.
    // After dedupe the surviving entry is the live tab's sidecar (see comment
    // on `sidecar_mtime` above) — exactly what `navigate_to_tab` needs to
    // find an existing tab instead of spawning a duplicate.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    candidates.retain(|c| seen.insert(c.session_id.clone()));

    candidates.truncate(limit);

    candidates
        .into_iter()
        .map(|c| {
            let title = title_for(&c.cwd, &c.session_id);
            // Prefer the sidecar's `last_prompt` (UserPromptSubmit hook
            // writes it the instant the user hits enter) over re-parsing
            // the transcript JSONL. The transcript only catches up after
            // claude appends the message itself, which happens after the
            // hook returns — so the sidecar value is the freshest signal
            // of what the user just typed.
            let description = c
                .last_prompt
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    session_description(&c.transcript_path, &c.tool).unwrap_or_default()
                });
            RecentSession {
                tab_id: c.tab_id,
                tool: c.tool,
                cwd: c.cwd,
                session_id: c.session_id,
                title,
                description,
                last_activity: c.last_activity,
                transcript_path: c.transcript_path,
            }
        })
        .collect()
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

/// Pick the best one-line description for a session. Reads only the tail of
/// the transcript (last 256 KB) — both claude's `ai-title` / `last-prompt`
/// records and any user message we'd want as a fallback are appended over
/// time, so the most recent ones live near the end.
///
/// Priority:
///   - **Claude**: latest `ai-title.aiTitle` → latest `last-prompt.lastPrompt`
///     → latest real user message → None.
///   - **Codex**: latest `event_msg.payload.user_message.message` (what the
///     user actually typed in the TUI) → latest `response_item` user content
///     → None. Codex doesn't auto-title sessions.
fn session_description(path: &str, tool: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let bytes = read_tail(Path::new(path), 256 * 1024).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;

    // Track latest occurrence of each candidate type by walking forward; the
    // last one wins because claude updates ai-title and last-prompt
    // periodically as the session evolves.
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

/// Read up to `max_bytes` of `path` and return every user-prompt text body
/// concatenated, lowercased, with internal "user" turns (slash-commands,
/// system reminders, env blobs) stripped. Used by the Recent Sessions
/// search bar to match against full conversation bodies, not just the
/// cached one-line description.
///
/// Returns `None` if the file can't be opened or contains no user prompts.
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

/// Mtime of `path`, used as the cache key for `transcript_prompt_haystack`.
pub fn transcript_mtime(path: &str) -> Option<std::time::SystemTime> {
    if path.is_empty() {
        return None;
    }
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Read the last `max_bytes` of `path`. Drops a leading partial line so the
/// caller always parses whole JSONL records.
fn read_tail(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let take = (max_bytes as u64).min(len);
    let start = len - take;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; take as usize];
    f.read_exact(&mut buf)?;
    // If we cut into the middle of a line, drop the partial prefix.
    if start > 0 {
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            buf.drain(..=nl);
        }
    }
    Ok(buf)
}

/// Claude's `ai-title` is a bookkeeping line emitted periodically with the
/// model's auto-generated short title for the session.
/// Shape: `{"type":"ai-title","aiTitle":"...","sessionId":"..."}`.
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

/// Claude's `last-prompt` is a bookkeeping line emitted on every user prompt
/// with the most recent prompt text.
/// Shape: `{"type":"last-prompt","lastPrompt":"...","sessionId":"..."}`.
fn extract_claude_last_prompt(value: &serde_json::Value) -> Option<String> {
    if value.get("type").and_then(|v| v.as_str()) != Some("last-prompt") {
        return None;
    }
    value
        .get("lastPrompt")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Claude transcript line shape (relevant fields):
///   { "type": "user", "isMeta": false,
///     "message": { "role": "user", "content": "..." | [...] }, ... }
/// Returns the raw text on a real user prompt, or None for meta/command/system rows.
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

/// Codex transcript user-message extraction. Two shapes are accepted:
///
///   1. TUI input (preferred — what the user actually typed):
///      { "type": "event_msg", "payload": { "type": "user_message", "message": "..." } }
///
///   2. API-formatted message (used when codex sends to the model):
///      { "type": "response_item",
///        "payload": { "type": "message", "role": "user",
///                     "content": [{ "type": "input_text", "text": "..." }] } }
///
/// Returns the raw text on a real user prompt, or None otherwise.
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

/// Drop session-internal user messages (slash commands, system reminders, env
/// blobs) and squash whitespace. Returns None if the prompt is essentially
/// empty after cleaning.
fn sanitize_prompt(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Skip non-user content that gets logged as "user" turns.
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

    // Collapse whitespace into single spaces; cap length.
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

/// Best-effort cleanup of stale sidecar files. Deletes any file whose
/// `started_at` is older than [`SIDECAR_GC_AFTER_DAYS`] days, falling back to
/// the file's mtime for entries that lack the field. Logs but does not propagate
/// errors — this runs at startup and must never block window creation.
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
    // started_at is ISO-8601 like "2026-04-27T12:53:56Z". Parse minimal subset.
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
    // Bytes layout: 0123-56-89T12:45:78Z  → 20 chars.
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

/// Howard Hinnant's days_from_civil formula — converts (Y, M, D) to days since
/// 1970-01-01. Valid for civil dates from -32768-01-01 onward.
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

    /// Tests that override `HOME` to redirect the sidecar dir must hold this
    /// mutex — env vars are process-wide and Cargo runs tests in parallel.
    static HOME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn parses_iso8601() {
        let t = parse_iso8601_z("2026-04-27T12:53:56Z").unwrap();
        let secs = t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        // 2026-04-27 12:53:56 UTC → 1777294436 (matches `date -u -d ... +%s`)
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
        // Real user prompt → returned.
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"user","isMeta":false,"message":{"role":"user","content":"hello world"}}"#,
        ).unwrap();
        assert_eq!(extract_claude_user_text(&v).as_deref(), Some("hello world"));

        // isMeta=true → skipped.
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"<meta>"}}"#,
        ).unwrap();
        let raw = extract_claude_user_text(&v);
        // Extraction returns the raw text; sanitize_prompt is what filters it.
        assert!(raw.is_none(), "isMeta should be filtered at extract step");

        // /clear command → extraction returns the raw, sanitize filters.
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"user","message":{"role":"user","content":"<command-name>/clear</command-name>"}}"#,
        ).unwrap();
        let raw = extract_claude_user_text(&v).unwrap();
        assert!(sanitize_prompt(&raw).is_none());

        // Non-user row → skipped.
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

        // Environment context → extracted but sanitize will drop it.
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>cwd</environment_context>"}]}}"#,
        ).unwrap();
        let raw = extract_codex_user_text(&v).unwrap();
        assert!(sanitize_prompt(&raw).is_none());

        // Assistant message → skipped.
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

        // Other event_msg types → skipped.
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

        // Wrong type → skipped.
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

        // No ai-title → last-prompt wins.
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

        // No ai-title and no last-prompt → latest user message wins.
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
        // Two sidecars for the same session_id (one orphaned dead-tab, one
        // live post-resume tab) point at the same transcript. The live one
        // has a newer sidecar mtime; recent_sessions must surface its tab_id.
        let dir = tempfile::tempdir().unwrap();

        // Override sidecar dir for the duration of the test.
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

        // Dead tab's sidecar first, then a tiny pause so the live one ends up
        // with a strictly later mtime. (Filesystem mtime resolution is at
        // least millisecond on every Linux fs we care about; 20ms is safe.)
        make_sidecar("dead-tab-id");
        std::thread::sleep(std::time::Duration::from_millis(20));
        make_sidecar("live-tab-id");

        let recents = recent_sessions(10);
        assert_eq!(recents.len(), 1, "session_id should be deduped");
        assert_eq!(
            recents[0].tab_id, "live-tab-id",
            "dedupe must keep the sidecar with the freshest mtime, not an orphan"
        );

        // Restore HOME so other tests aren't affected.
        if let Some(h) = original_home {
            std::env::set_var("HOME", h);
        } else {
            std::env::remove_var("HOME");
        }
    }

    #[test]
    fn recent_sessions_ordered_by_attention_at_not_transcript_mtime() {
        let _guard = HOME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Two sessions. Session B's transcript was touched more recently
        // (simulating a fresh `claude --resume B` write) but session A had
        // a more recent *turn complete* (attention_at). The list must put
        // A first — opening B shouldn't push it ahead of A.
        let dir = tempfile::tempdir().unwrap();
        let original_home = std::env::var_os("HOME");
        std::env::set_var("HOME", dir.path());
        let sidecar_dir = dir.path().join(".config/limux-tabs");
        std::fs::create_dir_all(&sidecar_dir).unwrap();

        let trans_a = dir.path().join("a.jsonl");
        let trans_b = dir.path().join("b.jsonl");
        std::fs::write(&trans_a, "{}").unwrap();
        std::fs::write(&trans_b, "{}").unwrap();

        // Session A — last turn finished an hour ago; transcript is older.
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

        // Session B — last turn finished long ago; transcript was touched
        // *just now* (simulating a fresh resume).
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
        // Touch B's transcript to "now" so its mtime > A's. With the old
        // logic this would put B on top.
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

        // Read more than the file → no truncation.
        let bytes = read_tail(&path, 1024).unwrap();
        assert_eq!(bytes, content.as_bytes());

        // Read enough to land mid-first-line → leading partial dropped.
        let bytes = read_tail(&path, 10).unwrap();
        let s = std::str::from_utf8(&bytes).unwrap();
        assert!(!s.starts_with("abc")); // partial chunk dropped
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
