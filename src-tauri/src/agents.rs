//! Live AI sessions, shown in the pill while they work.
//!
//! Claude Code, Codex and Antigravity: `aiwork.rs` reads their own turn state every 2 s and hands
//! it to `sync_watched`. Grok, and Claude Code versions too old to keep that state: hooks tell the
//! start (UserPromptSubmit), a permission prompt (Notification) and the end (Stop). What they don't
//! tell is followed through the session's transcript (JSON lines) and its live CLI process:
//! - new lines after a permission prompt: the user answered, the session runs again;
//! - "[Request interrupted by user]" as the last user text line: stopped with Esc (no Stop hook);
//! - its CLI process exited or its terminal window closed, or nothing written for a long time: the
//!   session is over.

use std::io::{Read, Seek, SeekFrom};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::Value;

use crate::aiwork::Turn;
use crate::notify::{self, Target};
use crate::window_ctl::mono_ms;
use crate::{log, now_ms};

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub tool: String,
    /// last folder of the working directory
    pub project: String,
    /// run | ask
    pub state: String,
    pub started: u64,
    pub state_at: u64,
    /// what it waits for ("使用 Bash")
    pub ask: String,
    #[serde(skip)]
    target: Target,
    #[serde(skip)]
    transcript: String,
    #[serde(skip)]
    mtime: Option<SystemTime>,
    /// last observed transcript byte length (triggers re-parse even on NTFS same-tick writes)
    #[serde(skip)]
    file_len: u64,
    /// transcript byte length when the current `"run"` turn started (0 if unknown / file truncated)
    #[serde(skip)]
    start_len: u64,
    /// transcript byte length when the session entered `"ask"` (content after this drives ask -> run/end)
    #[serde(skip)]
    ask_len: u64,
    /// monotonic ms when entering current state (immune to backward wall-clock jumps)
    #[serde(skip)]
    state_mono: u64,
    /// monotonic ms of last transcript activity or hook (immune to backward wall-clock jumps)
    #[serde(skip)]
    active_mono: u64,
    /// monotonic ms when the last transcript change (len/mtime) was observed
    #[serde(skip)]
    last_change_mono: u64,
    /// monotonic ms when a settleable `TurnEnded` record was first observed
    #[serde(skip)]
    pending_end_mono: Option<u64>,
    /// (pid, process_create_time_100ns) of the live CLI process so tab close / Ctrl+C ends it at once
    #[serde(skip)]
    tool_pid: Option<(u32, u64)>,
    /// true only when `tool_pid` is verified as a dedicated Claude CLI process (never shared IDE host)
    #[serde(skip)]
    verified_claude_pid: bool,
    /// the turn as read from the tool's own files (`sync_watched`): it begins and ends there, not
    /// in `watch`
    #[serde(skip)]
    watched: Option<Turn>,
}

/// Watched turns the user removed from the list, (id, started): not shown again while they run.
static DISMISSED: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

static LIST: Mutex<Vec<Session>> = Mutex::new(Vec::new());

/// A running session with no transcript activity for this long is taken as gone (closed
/// terminal, crash); one waiting for the user is kept longer. One long command (a build) writes
/// nothing until it ends, so this is generous.
const RUN_QUIET: u64 = 60 * 60_000;
const ASK_QUIET: u64 = 3 * 3600_000;
/// Grace period before checking pre-existing records on a turn whose file length never grew
/// (covers instant errors / local commands that hit disk before `UserPromptSubmit`'s curl arrives).
const FAST_TURN_GRACE_MS: u64 = 2500;
/// Progressive reverse tail chunk sizes so 1.2 MB+ `tool_result` / `api-request-blob` lines never blind the parser.
const TAIL_CHUNKS: [u64; 4] = [16 * 1024, 128 * 1024, 1024 * 1024, 4 * 1024 * 1024];

fn on() -> bool {
    crate::settings::bool_at("ai.live", true)
}

fn file_meta(path: &str) -> (Option<SystemTime>, u64) {
    if path.is_empty() {
        return (None, 0);
    }
    match std::fs::metadata(path) {
        Ok(m) => (m.modified().ok(), m.len()),
        Err(_) => (None, 0),
    }
}

fn publish() {
    notify::emit("agents", list());
}

/// (the page shows them only with `ai.live` on; the done notices need them either way)
pub fn list() -> Vec<Session> {
    LIST.lock().unwrap().clone()
}

/// A prompt was sent: the session runs (a queued prompt while running keeps the start time).
#[allow(dead_code)]
pub fn started(id: &str, tool: &str, project: &str, transcript: &str, target: Target) {
    started_with_pid(id, tool, project, transcript, target, None, false);
}

pub(crate) fn started_with_pid(
    id: &str,
    tool: &str,
    project: &str,
    transcript: &str,
    target: Target,
    tool_pid: Option<(u32, u64)>,
    verified_claude_pid: bool,
) {
    if id.is_empty() || !on() {
        return;
    }
    let resolved_path = if transcript.is_empty() {
        LIST.lock()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.transcript.clone())
            .unwrap_or_default()
    } else {
        transcript.to_string()
    };
    let (cur_mtime, cur_len) = file_meta(&resolved_path);
    // For Claude, inspect existing tail before resetting baseline so we can reset stale elapsed
    // time if an existing session_id's previous turn had already finished.
    let prior_ended = if tool == "claude" && !resolved_path.is_empty() {
        matches!(
            transcript_scan(&resolved_path).state,
            TranscriptState::TurnEndedNow | TranscriptState::TurnEnded | TranscriptState::Interrupted
        )
    } else {
        false
    };
    let now = now_ms();
    let mono = mono_ms();
    let mut evicted_logs: Vec<String> = Vec::new();
    {
        let mut l = LIST.lock().unwrap();
        // Claude-only: one verified Claude CLI PID runs one active foreground session at a time,
        // so `/clear` or `/resume` switching to a new session_id evicts the orphaned prior session.
        if tool == "claude" && verified_claude_pid {
            if let Some(pid) = tool_pid {
                l.retain(|s| {
                    if s.tool == "claude" && s.id != id && s.verified_claude_pid && s.tool_pid == Some(pid) {
                        evicted_logs.push(format!("agents: claude {} replaced by new session on same pid", s.project));
                        false
                    } else {
                        true
                    }
                });
            }
        }
        match l.iter_mut().find(|s| s.id == id) {
            Some(s) => {
                if prior_ended || s.state == "ask" {
                    s.started = now;
                }
                s.state = "run".into();
                s.state_at = now;
                s.state_mono = mono;
                s.ask.clear();
                s.active_mono = mono;
                s.last_change_mono = mono;
                s.pending_end_mono = None;
                if !transcript.is_empty() {
                    s.transcript = transcript.into();
                }
                s.mtime = cur_mtime;
                s.file_len = cur_len;
                s.start_len = cur_len;
                s.ask_len = 0;
                if !matches!(target, Target::None) {
                    s.target = target;
                }
                if tool_pid.is_some() {
                    s.tool_pid = tool_pid;
                    s.verified_claude_pid = verified_claude_pid;
                }
            }
            None => l.push(Session {
                id: id.into(),
                tool: tool.into(),
                project: project.into(),
                state: "run".into(),
                started: now,
                state_at: now,
                ask: String::new(),
                target,
                transcript: transcript.into(),
                mtime: cur_mtime,
                file_len: cur_len,
                start_len: cur_len,
                ask_len: 0,
                state_mono: mono,
                active_mono: mono,
                last_change_mono: mono,
                pending_end_mono: None,
                tool_pid,
                verified_claude_pid,
                watched: None,
            }),
        }
    }
    for m in evicted_logs {
        log(m);
    }
    publish();
}

/// A permission prompt: the session waits for the user.
#[allow(dead_code)]
pub fn asking(id: &str, tool: &str, project: &str, what: &str, transcript: &str, target: Target) {
    asking_with_pid(id, tool, project, what, transcript, target, None, false);
}

pub(crate) fn asking_with_pid(
    id: &str,
    tool: &str,
    project: &str,
    what: &str,
    transcript: &str,
    target: Target,
    tool_pid: Option<(u32, u64)>,
    verified_claude_pid: bool,
) {
    if id.is_empty() || !on() {
        return;
    }
    let resolved_path = if transcript.is_empty() {
        LIST.lock()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.transcript.clone())
            .unwrap_or_default()
    } else {
        transcript.to_string()
    };
    // the baseline: decisive records written after this byte length mean the user answered
    let (cur_mtime, cur_len) = file_meta(&resolved_path);
    let now = now_ms();
    let mono = mono_ms();
    {
        let mut l = LIST.lock().unwrap();
        if !l.iter().any(|s| s.id == id) {
            // MicaBar started after the prompt: the session is known from here on
            l.push(Session {
                id: id.into(),
                tool: tool.into(),
                project: project.into(),
                state: "ask".into(),
                started: now,
                state_at: now,
                ask: String::new(),
                target: Target::None,
                transcript: String::new(),
                mtime: None,
                file_len: 0,
                start_len: 0,
                ask_len: 0,
                state_mono: mono,
                active_mono: mono,
                last_change_mono: mono,
                pending_end_mono: None,
                tool_pid: None,
                verified_claude_pid: false,
                watched: None,
            });
        }
        let s = l.iter_mut().find(|s| s.id == id).unwrap();
        s.state = "ask".into();
        s.state_at = now;
        s.state_mono = mono;
        s.ask = what.into();
        s.active_mono = mono;
        s.last_change_mono = mono;
        s.pending_end_mono = None;
        if !transcript.is_empty() {
            s.transcript = transcript.into();
        }
        s.mtime = cur_mtime;
        s.file_len = cur_len;
        s.ask_len = cur_len;
        if !matches!(target, Target::None) {
            s.target = target;
        }
        if tool_pid.is_some() {
            s.tool_pid = tool_pid;
            s.verified_claude_pid = verified_claude_pid;
        }
    }
    publish();
}

pub fn stopped(id: &str) {
    let removed = {
        let mut l = LIST.lock().unwrap();
        let n = l.len();
        l.retain(|s| s.id != id);
        n != l.len()
    };
    if removed {
        publish();
    }
}

/// Removes a session the user dismissed.
pub fn dismiss(id: &str) {
    if let Some(s) = LIST.lock().unwrap().iter().find(|s| s.id == id && s.watched.is_some()) {
        DISMISSED.lock().unwrap().push((s.id.clone(), s.started));
    }
    stopped(id);
}

/// The turns of a tool that keeps their state itself, as they are now: new ones appear, finished
/// ones go, the others keep their place. Returns (turns no longer at work, turns that just began
/// to wait for the user).
pub(crate) fn sync_watched(tool: &str, name: &str, mut turns: Vec<Turn>) -> (Vec<Turn>, Vec<Turn>) {
    {
        let mut d = DISMISSED.lock().unwrap();
        let prefix = format!("{tool}:");
        d.retain(|(id, at)| !id.starts_with(&prefix) || turns.iter().any(|t| t.id == *id && t.started == *at));
        turns.retain(|t| !d.iter().any(|(id, at)| t.id == *id && t.started == *at));
    }
    let now = now_ms();
    let mut logs: Vec<String> = Vec::new();
    let (mut ended, mut asks) = (Vec::new(), Vec::new());
    let mut changed = false;
    {
        let mut l = LIST.lock().unwrap();
        l.retain(|s| match &s.watched {
            Some(t) if s.tool == tool && !turns.iter().any(|x| x.id == t.id) => {
                logs.push(format!("agents: {tool} {} turn over", s.project));
                ended.push(t.clone());
                false
            }
            _ => true,
        });
        changed |= !ended.is_empty();
        for mut turn in turns {
            if turn.project.is_empty() {
                turn.project = name.to_string();
            }
            let state = if turn.ask { "ask" } else { "run" };
            let old = l.iter_mut().find(|s| s.id == turn.id);
            if turn.ask && old.as_ref().map(|s| s.state != "ask").unwrap_or(true) {
                asks.push(turn.clone());
            }
            match old {
                Some(s) => {
                    if s.watched.as_ref() != Some(&turn) {
                        if s.state != state {
                            s.state_at = now;
                        }
                        s.state = state.into();
                        s.started = turn.started;
                        s.project = turn.project.clone();
                        s.watched = Some(turn);
                        changed = true;
                    }
                }
                None => {
                    logs.push(format!("agents: {tool} {} turn started", turn.project));
                    changed = true;
                    l.push(Session {
                        id: turn.id.clone(),
                        tool: tool.into(),
                        project: turn.project.clone(),
                        state: state.into(),
                        started: turn.started,
                        state_at: now,
                        ask: String::new(),
                        target: Target::None,
                        transcript: String::new(),
                        mtime: None,
                        file_len: 0,
                        start_len: 0,
                        ask_len: 0,
                        state_mono: 0,
                        active_mono: 0,
                        last_change_mono: 0,
                        pending_end_mono: None,
                        tool_pid: None,
                        verified_claude_pid: false,
                        watched: Some(turn),
                    });
                }
            }
        }
    }
    for m in logs {
        log(m);
    }
    if changed {
        publish();
    }
    (ended, asks)
}

/// A Claude Code turn that didn't run to its end: stopped by the user (Esc), or given up on an API
/// error. Read from the transcript's last megabyte.
pub(crate) fn cut_short(transcript: &str) -> bool {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(transcript)?;
        let start = f.metadata()?.len().saturating_sub(1024 * 1024);
        f.seek(SeekFrom::Start(start))?;
        let mut raw = Vec::new();
        f.read_to_end(&mut raw)?;
        Ok(raw)
    };
    let raw = read().unwrap_or_default();
    ended_badly(&String::from_utf8_lossy(&raw))
}

fn ended_badly(tail: &str) -> bool {
    for line in tail.lines().rev() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if v.get("isSidechain") == Some(&Value::Bool(true)) {
            continue;
        }
        match v.get("type").and_then(|t| t.as_str()) {
            Some("assistant") => return v.get("isApiErrorMessage") == Some(&Value::Bool(true)),
            Some("user") if classify_claude_record(&v).map(|(st, _)| st) == Some(TranscriptState::Interrupted) => return true,
            _ => {}
        }
    }
    false
}

/// Brings the session's terminal / editor window to the front.
pub fn focus(id: &str) -> Result<(), String> {
    let (t, watched) = LIST
        .lock()
        .unwrap()
        .iter()
        .find(|s| s.id == id)
        .map(|s| (s.target.clone(), s.watched.clone().map(|t| (s.tool.clone(), t.pid))))
        .ok_or_else(|| crate::i18n::t("这个任务已经结束了"))?;
    let t = watched.map(|(tool, pid)| crate::aiwork::window_of(&tool, pid)).unwrap_or(t);
    if matches!(t, Target::None) {
        return Err(crate::i18n::t("不知道它在哪个窗口里"));
    }
    notify::focus_target(&t);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TranscriptState {
    Running,
    ToolResult,
    Interrupted,
    TurnEndedNow,
    TurnEnded,
    MetadataOnly,
}

#[derive(Clone, Copy, Debug)]
struct TailScan {
    state: TranscriptState,
    line_end: u64,
    record_ts: Option<u64>,
    settle_ms: u64,
}

impl Default for TailScan {
    fn default() -> Self {
        Self {
            state: TranscriptState::MetadataOnly,
            line_end: 0,
            record_ts: None,
            settle_ms: 0,
        }
    }
}

fn is_interrupt_text(s: &str) -> bool {
    let t = s.trim();
    t == "[Request interrupted by user]"
        || t == "[Request interrupted by user for tool use]"
        || t.starts_with("[Request interrupted by user")
}

/// Classifies one parsed Claude Code JSONL record; returns `None` for sidechain/metadata records
/// that should be skipped while scanning backward for the latest decisive turn event.
fn classify_claude_record(v: &Value) -> Option<(TranscriptState, u64)> {
    if v.get("isSidechain") == Some(&Value::Bool(true)) {
        return None;
    }
    match v.get("type").and_then(|t| t.as_str()) {
        Some("system") => match v.get("subtype").and_then(|s| s.as_str()) {
            Some("turn_duration") => Some((TranscriptState::TurnEndedNow, 0)),
            Some("stop_hook_summary") => {
                // Blocking Stop hooks set preventedContinuation=true and keep the turn running.
                if v.get("preventedContinuation") == Some(&Value::Bool(true)) {
                    Some((TranscriptState::Running, 0))
                } else {
                    Some((TranscriptState::TurnEndedNow, 0))
                }
            }
            Some("api_error") | Some("turn_aborted") => Some((TranscriptState::TurnEnded, 2000)),
            Some("local_command") => Some((TranscriptState::TurnEnded, 2000)),
            _ => None, // away_summary, informational, compact_boundary, etc.
        },
        Some("assistant") => {
            if v.get("isApiErrorMessage") == Some(&Value::Bool(true)) {
                return Some((TranscriptState::TurnEnded, 1500));
            }
            let stop_reason = v.pointer("/message/stop_reason").and_then(|s| s.as_str());
            let content = v.pointer("/message/content").and_then(|c| c.as_array());
            let has_tool_use = content
                .map(|arr| arr.iter().any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_use")))
                .unwrap_or(false);
            let non_empty = content.map(|arr| !arr.is_empty()).unwrap_or(false);
            let terminal = matches!(
                stop_reason,
                Some("end_turn" | "max_tokens" | "stop_sequence" | "refusal" | "model_context_window_exceeded")
            );
            if terminal && !has_tool_use && (non_empty || stop_reason != Some("end_turn")) {
                Some((TranscriptState::TurnEnded, 1500))
            } else {
                Some((TranscriptState::Running, 0))
            }
        }
        Some("user") => match v.pointer("/message/content") {
            Some(Value::String(s)) => {
                if is_interrupt_text(s) {
                    Some((TranscriptState::Interrupted, 0))
                } else if s.contains("<local-command-stdout>") {
                    Some((TranscriptState::TurnEnded, 2000))
                } else {
                    // Never treat `isMeta: true` or `<command-name>` as TurnEnded: expanded slash skills
                    // emit `user(isMeta: true)` at the START of an active turn.
                    Some((TranscriptState::Running, 0))
                }
            }
            Some(Value::Array(arr)) => {
                // Only inspect `text` blocks for interrupt markers — never match inside `tool_result`
                // payloads (e.g. `cargo test` output containing the literal string).
                let is_int = arr.iter().any(|b| {
                    b.get("type").and_then(|t| t.as_str()) == Some("text")
                        && b.get("text").and_then(|t| t.as_str()).map(is_interrupt_text).unwrap_or(false)
                });
                if is_int {
                    return Some((TranscriptState::Interrupted, 0));
                }
                if arr.iter().any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result")) {
                    return Some((TranscriptState::ToolResult, 0));
                }
                let is_local_stdout = arr.iter().any(|b| {
                    b.get("type").and_then(|t| t.as_str()) == Some("text")
                        && b.get("text")
                            .and_then(|t| t.as_str())
                            .map(|s| s.contains("<local-command-stdout>"))
                            .unwrap_or(false)
                });
                if is_local_stdout {
                    Some((TranscriptState::TurnEnded, 2000))
                } else {
                    Some((TranscriptState::Running, 0))
                }
            }
            _ => Some((TranscriptState::Running, 0)),
        },
        _ => None, // cost-state, last-prompt, ai-title, file-history-*, api-request*, progress, etc.
    }
}

fn parse_transcript_chunk(chunk: &str, base_offset: u64, skip_first_partial: bool) -> Option<TailScan> {
    let start_rel = if skip_first_partial {
        match chunk.find('\n') {
            Some(i) => i + 1,
            None => return None,
        }
    } else {
        0
    };
    let slice = &chunk[start_rel..];
    // Walk lines in reverse while preserving each line's exact byte end offset in the file.
    let bytes = slice.as_bytes();
    let mut end = bytes.len();
    while end > 0 {
        while end > 0 && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r') {
            end -= 1;
        }
        if end == 0 {
            break;
        }
        let line_end = base_offset + (start_rel + end) as u64;
        let line_start = bytes[..end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|p| p + 1)
            .unwrap_or(0);
        let line = slice[line_start..end].trim();
        end = line_start;
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if let Some((state, settle_ms)) = classify_claude_record(&v) {
            let record_ts = v.get("timestamp").and_then(|t| t.as_str()).and_then(crate::ai::iso_ms);
            return Some(TailScan {
                state,
                line_end,
                record_ts,
                settle_ms,
            });
        }
    }
    None
}

#[cfg(test)]
fn parse_transcript_tail(slice: &str) -> TranscriptState {
    parse_transcript_chunk(slice, 0, false)
        .map(|s| s.state)
        .unwrap_or(TranscriptState::MetadataOnly)
}

/// Inspects the tail of a Claude Code JSONL transcript using progressive reverse chunks
/// (`16 KB -> 128 KB -> 1 MB -> 4 MB`) so 99% of turns finish in 16 KB while huge 1.2 MB+
/// `tool_result` / `api-request-blob` lines never blind the detector.
fn transcript_scan(path: &str) -> TailScan {
    let Ok(mut f) = std::fs::File::open(path) else { return TailScan::default() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len == 0 {
        return TailScan::default();
    }
    for &window in &TAIL_CHUNKS {
        let start = len.saturating_sub(window);
        let to_read = (len - start) as usize;
        if f.seek(SeekFrom::Start(start)).is_err() {
            return TailScan::default();
        }
        let mut raw = vec![0u8; to_read];
        if f.read_exact(&mut raw).is_err() {
            // File may have shrunk mid-read; retry from start once
            if f.seek(SeekFrom::Start(0)).is_err() {
                return TailScan::default();
            }
            raw.clear();
            if f.read_to_end(&mut raw).is_err() {
                return TailScan::default();
            }
            let text = String::from_utf8_lossy(&raw);
            return parse_transcript_chunk(&text, 0, false).unwrap_or_default();
        }
        let text = String::from_utf8_lossy(&raw);
        if let Some(scan) = parse_transcript_chunk(&text, start, start > 0) {
            return scan;
        }
        if start == 0 {
            break;
        }
    }
    TailScan::default()
}

enum CheckOutcome {
    ProcessExited,
    WindowGone,
    Scanned {
        mtime: Option<SystemTime>,
        file_len: u64,
        grew: bool,
        scan: TailScan,
    },
    Unchanged,
}

fn watch() {
    loop {
        crate::perf::tick("agents");
        let has_active = !LIST.lock().unwrap().is_empty();
        // Poll at 1s while any session is active (~1s stop responsiveness), 2s when idle
        std::thread::sleep(Duration::from_secs(if has_active { 1 } else { 2 }));
        if !on() {
            let had = {
                let mut l = LIST.lock().unwrap();
                let n = l.len();
                l.retain(|s| s.watched.is_some());
                n != l.len()
            };
            if had {
                publish();
            }
            continue;
        }
        // Snapshot sessions outside LIST.lock() so file I/O and Win32 queries never hold the mutex
        let snap: Vec<Session> = LIST.lock().unwrap().iter().filter(|s| s.watched.is_none()).cloned().collect();
        if snap.is_empty() {
            continue;
        }
        let now_mono = mono_ms();
        let mut outcomes: Vec<(String, u64, Option<(u32, u64)>, Target, CheckOutcome)> = Vec::with_capacity(snap.len());
        for s in snap {
            let alive_ok = if let Some((pid, ct)) = s.tool_pid {
                if !notify::process_alive(pid, ct) {
                    Err(CheckOutcome::ProcessExited)
                } else if !notify::target_alive(&s.target) {
                    Err(CheckOutcome::WindowGone)
                } else {
                    Ok(())
                }
            } else if !notify::target_alive(&s.target) {
                Err(CheckOutcome::WindowGone)
            } else {
                Ok(())
            };
            let outcome = match alive_ok {
                Err(dead) => dead,
                Ok(()) => {
                    let (m, flen) = file_meta(&s.transcript);
                    let grew = m.is_some() && (flen != s.file_len || m != s.mtime);
                    let need_fast_check = s.tool == "claude"
                        && s.state == "run"
                        && flen == s.start_len
                        && s.pending_end_mono.is_none()
                        && now_mono.saturating_sub(s.state_mono) >= FAST_TURN_GRACE_MS
                        && now_mono.saturating_sub(s.state_mono) <= FAST_TURN_GRACE_MS + 5000;
                    let need_settle_recheck = s.pending_end_mono.is_some();
                    if grew || need_fast_check || need_settle_recheck {
                        CheckOutcome::Scanned {
                            mtime: m,
                            file_len: flen,
                            grew,
                            scan: transcript_scan(&s.transcript),
                        }
                    } else {
                        CheckOutcome::Unchanged
                    }
                }
            };
            outcomes.push((s.id, s.state_at, s.tool_pid, s.target, outcome));
        }
        let now = now_ms();
        let now_m = mono_ms();
        let mut changed = false;
        let mut logs: Vec<String> = Vec::new();
        let mut done_sessions: Vec<String> = Vec::new();
        {
            let mut l = LIST.lock().unwrap();
            let before = l.len();
            l.retain_mut(|s| {
                if s.watched.is_some() {
                    return true;
                }
                if let Some((_, snap_state_at, snap_pid, snap_target, outcome)) =
                    outcomes.iter().find(|(id, _, _, _, _)| *id == s.id)
                {
                    match outcome {
                        CheckOutcome::ProcessExited if s.tool_pid == *snap_pid => {
                            logs.push(format!("agents: {} {} process exited", s.tool, s.project));
                            return false;
                        }
                        CheckOutcome::WindowGone if s.target == *snap_target => {
                            logs.push(format!("agents: {} {} window gone", s.tool, s.project));
                            return false;
                        }
                        CheckOutcome::Scanned {
                            mtime: m,
                            file_len,
                            grew,
                            scan,
                        } if s.state_at == *snap_state_at => {
                            if *file_len < s.start_len {
                                s.start_len = 0;
                            }
                            if *file_len < s.ask_len {
                                s.ask_len = 0;
                            }
                            if *grew {
                                s.mtime = *m;
                                s.file_len = *file_len;
                                s.last_change_mono = now_m;
                            }
                            if s.state == "ask" {
                                // Content-driven ask transitions: ignore pure metadata/sidechains,
                                // react immediately (<3s too!) once a real record lands after ask_len.
                                let after_ask = scan.line_end > s.ask_len
                                    || scan.record_ts.map(|ts| ts >= s.state_at).unwrap_or(false);
                                if after_ask {
                                    match scan.state {
                                        TranscriptState::Interrupted => {
                                            logs.push(format!("agents: {} {} interrupted (from ask)", s.tool, s.project));
                                            done_sessions.push(s.id.clone());
                                            return false;
                                        }
                                        TranscriptState::TurnEndedNow | TranscriptState::TurnEnded => {
                                            logs.push(format!("agents: {} {} turn finished (from ask)", s.tool, s.project));
                                            done_sessions.push(s.id.clone());
                                            return false;
                                        }
                                        TranscriptState::ToolResult | TranscriptState::Running => {
                                            s.state = "run".into();
                                            s.state_at = now;
                                            s.state_mono = now_m;
                                            s.active_mono = now_m;
                                            s.start_len = s.ask_len;
                                            s.ask_len = 0;
                                            s.ask.clear();
                                            s.pending_end_mono = None;
                                            changed = true;
                                        }
                                        TranscriptState::MetadataOnly => {}
                                    }
                                }
                            } else {
                                // Running state: ignore records belonging to prior turns (`<= start_len`),
                                // except fast-finishing turns whose timestamp landed within 1s of prompt arrival.
                                let is_fresh = scan.line_end > s.start_len
                                    || (*file_len == s.start_len
                                        && now_m.saturating_sub(s.state_mono) >= FAST_TURN_GRACE_MS
                                        && scan
                                            .record_ts
                                            .map(|ts| ts.saturating_add(1000) >= s.state_at)
                                            .unwrap_or(false));
                                if is_fresh {
                                    match scan.state {
                                        TranscriptState::Interrupted => {
                                            logs.push(format!("agents: {} {} interrupted", s.tool, s.project));
                                            done_sessions.push(s.id.clone());
                                            return false;
                                        }
                                        TranscriptState::TurnEndedNow => {
                                            logs.push(format!("agents: {} {} turn finished (turn_duration)", s.tool, s.project));
                                            done_sessions.push(s.id.clone());
                                            return false;
                                        }
                                        TranscriptState::TurnEnded => {
                                            let first = *s.pending_end_mono.get_or_insert(now_m);
                                            if now_m.saturating_sub(first) >= scan.settle_ms
                                                && now_m.saturating_sub(s.last_change_mono) >= scan.settle_ms
                                            {
                                                logs.push(format!("agents: {} {} turn finished (transcript)", s.tool, s.project));
                                                done_sessions.push(s.id.clone());
                                                return false;
                                            }
                                        }
                                        TranscriptState::Running | TranscriptState::ToolResult => {
                                            s.pending_end_mono = None;
                                            if *grew {
                                                s.active_mono = now_m;
                                            }
                                        }
                                        TranscriptState::MetadataOnly => {
                                            // Do not clear pending_end_mono or extend active_mono on pure metadata
                                        }
                                    }
                                } else if *grew {
                                    s.active_mono = now_m;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let quiet = if s.state == "ask" { ASK_QUIET } else { RUN_QUIET };
                if now_m.saturating_sub(s.active_mono) >= quiet {
                    logs.push(format!("agents: {} {} quiet timeout ({})", s.tool, s.project, s.state));
                    return false;
                }
                true
            });
            changed |= l.len() != before;
        }
        // Mark transcript-finished Claude sessions as done so the 60s delayed `idle_prompt`
        // Notification hook does not pop up an unwanted "在等你回复" card.
        for sid in done_sessions {
            notify::mark_done(&sid);
        }
        for msg in logs {
            log(msg);
        }
        if changed {
            publish();
        }
    }
}

pub fn start() {
    std::thread::spawn(watch);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_finished_turns_from_cut_ones() {
        let done = r#"{"type":"assistant","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"Hi"}]}}"#;
        let esc = r#"{"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#;
        let err = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"529"}]}}"#;
        let tail = r#"{"type":"system","subtype":"turn_duration","durationMs":5}"#;
        assert!(!ended_badly(&format!("{esc}\n{done}\n{tail}\n")));
        assert!(ended_badly(&format!("{done}\n{esc}\n")));
        assert!(ended_badly(&format!("{done}\n{err}\n{tail}\n")));
        assert!(!ended_badly(""));
    }

    #[test]
    fn detects_turn_end_and_tool_loop() {
        let finished = concat!(
            r#"{"type":"user","message":{"content":"hello"}}"#, "\n",
            r#"{"type":"assistant","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"Hi!"}]}}"#, "\n"
        );
        assert_eq!(parse_transcript_tail(finished), TranscriptState::TurnEnded);

        let turn_dur = concat!(
            r#"{"type":"assistant","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"Hi!"}]}}"#, "\n",
            r#"{"type":"system","subtype":"turn_duration","durationMs":1234}"#, "\n",
            r#"{"type":"cost-state","totalCostUsd":0.01}"#, "\n"
        );
        assert_eq!(parse_transcript_tail(turn_dur), TranscriptState::TurnEndedNow);

        let blocking_stop_hook = concat!(
            r#"{"type":"system","subtype":"stop_hook_summary","preventedContinuation":true}"#, "\n"
        );
        assert_eq!(parse_transcript_tail(blocking_stop_hook), TranscriptState::Running);

        let api_err = concat!(
            r#"{"type":"assistant","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"529"}]}}"#, "\n"
        );
        assert_eq!(parse_transcript_tail(api_err), TranscriptState::TurnEnded);

        let skill_meta = concat!(
            r#"{"type":"user","isMeta":true,"message":{"content":"<command-name>/review</command-name>"}}"#, "\n"
        );
        assert_eq!(parse_transcript_tail(skill_meta), TranscriptState::Running);

        let in_tool = concat!(
            r#"{"type":"assistant","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"1"}]}}"#, "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"1","content":"[Request interrupted by user] in file"}]}}"#, "\n"
        );
        assert_eq!(parse_transcript_tail(in_tool), TranscriptState::ToolResult);

        let sidechain_end = concat!(
            r#"{"type":"assistant","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"1"}]}}"#, "\n",
            r#"{"type":"assistant","isSidechain":true,"message":{"stop_reason":"end_turn","content":[{"type":"text","text":"subagent done"}]}}"#, "\n"
        );
        assert_eq!(parse_transcript_tail(sidechain_end), TranscriptState::Running);

        let esc = concat!(
            r#"{"type":"assistant","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"1"}]}}"#, "\n",
            r#"{"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#, "\n"
        );
        assert_eq!(parse_transcript_tail(esc), TranscriptState::Interrupted);
    }
}
