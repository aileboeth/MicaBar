//! Which AI tools are open on this PC, and what they are working on.
//!
//! - Open: a CLI process, or a desktop app with a window on screen or in the taskbar (one that only
//!   sits in the tray doesn't count). The pill shows a tool's quota ring while it is open.
//! - Work: Claude Code keeps the state of each session in a small JSON file, Codex and Antigravity
//!   that of every turn in SQLite. It is read there: nothing to install, read-only, and only ids,
//!   states, times and folders. Grok documents no such state; it reports through hooks (`agents.rs`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::Value;

use crate::notify::{self, Target};
use crate::window_ctl::mono_ms;
use crate::{ai, log, now_ms, procinfo, settings};

const EVERY: Duration = Duration::from_secs(2);
/// A tool counts as open this long after it was last seen, so short `-p` / `exec` runs in a row
/// don't make its ring blink.
const LINGER_MS: u64 = 60_000;
/// A turn that wrote nothing for this long is taken as dead (crash). One long command writes
/// nothing until it ends, so this is generous (same as for Claude Code).
const QUIET_MS: u64 = 60 * 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    App,
    Cli,
}

struct Proc {
    pid: u32,
    tool: &'static str,
    kind: Kind,
}

/// (tools open now, whether the first look is done)
static OPEN: Mutex<(Vec<&'static str>, bool)> = Mutex::new((Vec::new(), false));

pub fn open_tools() -> Vec<&'static str> {
    OPEN.lock().unwrap().0.clone()
}

/// Whether the quota of `tool` is worth asking for at the normal pace: its ring can be on screen.
pub fn wanted(tool: &str) -> bool {
    settings::str_at("ai.ring.show", "open") == "always" || OPEN.lock().unwrap().0.iter().any(|t| *t == tool)
}

/// Which tool a process belongs to, from its name, path and parent's name (all lower case).
fn classify(name: &str, path: &str, parent: &str) -> Option<(&'static str, Kind)> {
    match name {
        "claude.exe" if path.contains("\\anthropicclaude\\") || path.contains("\\windowsapps\\claude_") => {
            Some(("claude", Kind::App))
        }
        "claude.exe" => Some(("claude", Kind::Cli)),
        // Codex's desktop app is ChatGPT.exe inside the OpenAI.Codex package; the codex.exe it
        // starts is its helper, not a CLI someone opened
        "chatgpt.exe" if path.contains("\\openai.codex_") => Some(("codex", Kind::App)),
        "codex.exe" if parent == "chatgpt.exe" => None,
        "codex.exe" => Some(("codex", Kind::Cli)),
        "antigravity.exe" => Some(("antigravity", Kind::App)),
        "agy.exe" => Some(("antigravity", Kind::Cli)),
        "grok.exe" => Some(("grok", Kind::Cli)),
        _ => None,
    }
}

type Tree = HashMap<u32, (u32, String)>;
type Known = HashMap<(u32, String), Option<(&'static str, Kind)>>;

/// The AI tools among the running processes. `known` remembers each process, so paths and command
/// lines are only read once.
fn find_procs(tree: &Tree, known: &mut Known) -> Vec<Proc> {
    let mut out = Vec::new();
    let mut seen: HashSet<(u32, String)> = HashSet::new();
    for (&pid, (parent, name)) in tree {
        let lname = name.to_ascii_lowercase();
        if !matches!(
            lname.as_str(),
            "claude.exe" | "chatgpt.exe" | "codex.exe" | "antigravity.exe" | "agy.exe" | "grok.exe" | "node.exe"
        ) {
            continue;
        }
        let key = (pid, lname);
        let hit = *known.entry(key.clone()).or_insert_with(|| {
            if key.1 == "node.exe" {
                return notify::is_claude_node_process(pid).then_some(("claude", Kind::Cli));
            }
            let path = procinfo::image_path(pid).unwrap_or_default().to_ascii_lowercase();
            let parent = tree.get(parent).map(|(_, n)| n.to_ascii_lowercase()).unwrap_or_default();
            classify(&key.1, &path, &parent)
        });
        seen.insert(key);
        if let Some((tool, kind)) = hit {
            out.push(Proc { pid, tool, kind });
        }
    }
    known.retain(|k, _| seen.contains(k));
    out
}

/// Process creation time (100 ns since 1601) -> epoch ms.
fn unix_ms(filetime: u64) -> u64 {
    filetime.saturating_sub(116_444_736_000_000_000) / 10_000
}

/// When the longest running process of a tool started: turns left "running" before that are from a
/// crash or a killed process.
fn oldest_start(procs: &[Proc], tool: &str, kind: Option<Kind>) -> Option<u64> {
    procs
        .iter()
        .filter(|p| p.tool == tool && kind.map(|k| k == p.kind).unwrap_or(true))
        .filter_map(|p| notify::process_create_time(p.pid))
        .min()
        .map(unix_ms)
}

/// One turn at work.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Turn {
    pub id: String,
    pub project: String,
    /// epoch ms
    pub started: u64,
    /// waits for the user (an approval, a question)
    pub ask: bool,
    /// the tool's own id of the turn (Codex)
    pub key: String,
    /// the process it runs in, when the tool says so (Claude Code)
    pub pid: u32,
}

fn open_db(p: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.busy_timeout(Duration::from_millis(200))?;
    Ok(c)
}

/// The last folder of a path or file:// URI.
fn folder_name(s: &str) -> String {
    s.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("").to_string()
}

// ---------- Claude Code ----------

/// ~/.claude/sessions/<pid>.json, written by each running Claude Code.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct ClaudeSession {
    pid: u32,
    /// the process's creation time (100 ns since 1601)
    proc_start: Value,
    session_id: String,
    cwd: String,
    /// busy | waiting | idle; missing in older versions
    status: String,
    status_updated_at: u64,
    /// what a waiting session waits for: "permission prompt", "input needed", "dialog open"…
    waiting_for: String,
    /// when the user last sent a prompt
    prompted_at: u64,
}

/// What is remembered of a session between two looks.
#[derive(Default)]
struct ClaudeRun {
    /// when it last became idle
    idle_since: u64,
    /// start of the turn at work, 0 = none
    started: u64,
}

fn claude_sessions(home: &Path) -> Vec<ClaudeSession> {
    let Ok(rd) = std::fs::read_dir(home.join("sessions")) else { return Vec::new() };
    rd.flatten()
        .filter(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
        .filter_map(|e| {
            let read = || serde_json::from_slice::<ClaudeSession>(&std::fs::read(e.path()).ok()?).ok();
            // caught while it was being written: once more
            read().or_else(|| {
                std::thread::sleep(Duration::from_millis(30));
                read()
            })
        })
        .filter(|s| !s.status.is_empty() && !s.session_id.is_empty())
        .collect()
}

/// The file of a crashed session stays behind: its process has to be the one that wrote it.
fn claude_alive(s: &ClaudeSession) -> bool {
    let start = s.proc_start.as_u64().or_else(|| s.proc_start.as_str()?.parse().ok());
    match notify::process_create_time(s.pid) {
        Some(ct) => start.map(|x| x.abs_diff(ct) < 10_000_000).unwrap_or(true),
        None => false,
    }
}

fn claude_turns(home: &Path, runs: &mut HashMap<String, ClaudeRun>, alive: impl Fn(&ClaudeSession) -> bool) -> Vec<Turn> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for s in claude_sessions(home).into_iter().filter(|s| alive(s)) {
        seen.insert(s.session_id.clone());
        let r = runs.entry(s.session_id.clone()).or_default();
        // a menu the user opened (/model…): no question to them, and no work unless a turn runs
        let dialog = s.status == "waiting" && s.waiting_for == "dialog open";
        let working = match s.status.as_str() {
            "busy" => true,
            "waiting" => !dialog || r.started != 0,
            _ => false,
        };
        if !working {
            r.started = 0;
            if s.status == "idle" {
                r.idle_since = s.status_updated_at;
            }
            continue;
        }
        // a prompt queued while it works (newer than the state) belongs to the next turn
        let next_turn = s.prompted_at > r.started && s.prompted_at <= s.status_updated_at;
        if r.started == 0 || next_turn {
            // woken by itself (a background task, a "!" command): that prompt was an earlier turn's
            let own_prompt = s.prompted_at != 0 && s.prompted_at >= r.idle_since;
            r.started = if own_prompt { s.prompted_at.min(s.status_updated_at) } else { s.status_updated_at };
        }
        out.push(Turn {
            id: format!("claude:{}", s.session_id),
            project: folder_name(&s.cwd),
            started: r.started,
            ask: s.status == "waiting" && !dialog,
            key: String::new(),
            pid: s.pid,
        });
    }
    runs.retain(|id, _| seen.contains(id));
    out
}

/// Whether Claude Code reports this session itself, so a hook call about it says nothing new.
pub(crate) fn claude_tracks(session: &str) -> bool {
    claude_sessions(&ai::claude_home()).iter().any(|s| s.session_id == session)
}

pub(crate) fn codex_tracks() -> bool {
    newest_db(&ai::codex_home(), "thread_history_").is_some()
}

/// ~/.claude/projects/<folder>/<session>.jsonl
fn claude_transcript(home: &Path, session: &str) -> Option<PathBuf> {
    let file = format!("{session}.jsonl");
    std::fs::read_dir(home.join("projects")).ok()?.flatten().map(|e| e.path().join(&file)).find(|p| p.is_file())
}

// ---------- Codex ----------

/// "<dir>\<prefix><n>.sqlite" with the highest n (Codex raises it when the layout changes).
fn newest_db(dir: &Path, prefix: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            let v: u32 = n.strip_prefix(prefix)?.strip_suffix(".sqlite")?.parse().ok()?;
            Some((v, e.path()))
        })
        .max_by_key(|(v, _)| *v)
        .map(|(_, p)| p)
}

/// Codex's turns in progress. Err = could not be read just now (keep what is shown).
fn codex_turns(home: &Path, since: u64, now: u64) -> rusqlite::Result<Vec<Turn>> {
    let Some(history) = newest_db(home, "thread_history_") else { return Ok(Vec::new()) };
    let c = open_db(&history)?;
    let mut st = c.prepare(
        "SELECT thread_id, turn_id, started_at FROM thread_turns
         WHERE status = 'inProgress' AND started_at >= ?1 ORDER BY started_at DESC LIMIT 16",
    )?;
    let rows: Vec<(String, String, i64)> = st
        .query_map([(since / 1000) as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let state = newest_db(home, "state_").and_then(|p| open_db(&p).ok());
    let mut out: Vec<Turn> = Vec::new();
    for (thread, turn, started) in rows {
        let id = format!("codex:{thread}");
        if out.iter().any(|t| t.id == id) {
            continue; // an older turn of the same thread, left over
        }
        let started = (started.max(0) as u64).saturating_mul(1000);
        let last: i64 = c
            .query_row(
                "SELECT ifnull(max(max(created_at_ms, ifnull(completed_at_ms, 0))), 0) FROM thread_items
                 WHERE thread_id = ?1 AND turn_id = ?2",
                [&thread, &turn],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if now.saturating_sub(started.max(last.max(0) as u64)) >= QUIET_MS {
            continue;
        }
        let (cwd, source): (String, String) = state
            .as_ref()
            .and_then(|s| {
                s.query_row("SELECT cwd, source FROM threads WHERE id = ?1", [&thread], |r| Ok((r.get(0)?, r.get(1)?))).ok()
            })
            .unwrap_or_default();
        if source.contains("subagent") {
            continue; // its parent's turn is the one to show
        }
        out.push(Turn { id, project: folder_name(&cwd), started, key: turn, ..Default::default() });
    }
    Ok(out)
}

// ---------- Antigravity ----------

/// CORTEX_STEP_STATUS_*: done; waits for the user
const AG_DONE: i64 = 3;
const AG_WAITING: i64 = 9;

/// The file a conversation is kept in.
fn ag_db(dir: &Path, id: &str) -> Option<PathBuf> {
    let ok = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    ok.then(|| dir.join("conversations").join(format!("{id}.db"))).filter(|p| p.is_file())
}

/// When a conversation was made and when it was last written (epoch ms). It is written all the time
/// while it works, unlike its line in the summaries: that one gets its times late, for a new
/// conversation up to minutes later.
fn ag_times(dir: &Path, id: &str) -> Option<(u64, u64)> {
    let ms = |t: std::io::Result<SystemTime>| Some(t.ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64);
    let p = ag_db(dir, id)?;
    let db = std::fs::metadata(&p).ok()?;
    let written = ms(db.modified())?;
    let mut wal = p.into_os_string();
    wal.push("-wal");
    // (an empty one says nothing: just opening the file to read it makes one)
    let wal = std::fs::metadata(wal).ok().filter(|m| m.len() > 0).and_then(|m| ms(m.modified()));
    Some((ms(db.created()).unwrap_or(written), written.max(wal.unwrap_or(0))))
}

/// The states of a conversation's latest steps, newest first.
fn ag_steps(dir: &Path, id: &str) -> Vec<i64> {
    let Some(p) = ag_db(dir, id) else { return Vec::new() };
    let read = || -> rusqlite::Result<Vec<i64>> {
        let c = open_db(&p)?;
        let mut st = c.prepare("SELECT status FROM steps ORDER BY idx DESC LIMIT 12")?;
        let v = st.query_map([], |r| r.get(0))?.collect();
        v
    };
    read().unwrap_or_default()
}

/// The project of a conversation from its workspace list (JSON array of file:// URIs).
fn ag_project(uris: &str) -> String {
    let list: Vec<String> = serde_json::from_str(uris).unwrap_or_default();
    let names: Vec<String> = list.iter().map(|u| folder_name(&percent_decode(u))).filter(|n| !n.is_empty()).collect();
    // callers that pass files along add a folder for them; the project is the other one
    names.iter().find(|n| *n != "attachments").or(names.first()).cloned().unwrap_or_default()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%')
            .then(|| b.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether agy was started for one task (`-p`, or fed by another program): it runs exactly as long
/// as that task.
fn ag_one_task(cmd: &str) -> bool {
    cmd.split_whitespace().any(|a| {
        let name = a.trim_start_matches('-');
        a.starts_with('-') && matches!(name.split('=').next(), Some("p" | "print" | "prompt" | "input-format" | "output-format"))
    })
}

/// Conversations at work in one Antigravity data folder (the app's or the agy CLI's). `since` = start
/// of the longest running process, `one_task` = of the longest running one-task agy.
fn ag_turns(dir: &Path, app: bool, since: u64, one_task: Option<u64>, now: u64) -> rusqlite::Result<Vec<Turn>> {
    let p = dir.join("conversation_summaries.db");
    if !p.is_file() {
        return Ok(Vec::new());
    }
    let c = open_db(&p)?;
    let mut st = c.prepare(
        "SELECT conversation_id, status, source, workspace_uris,
                CAST(last_user_input_time AS TEXT), CAST(last_modified_time AS TEXT)
         FROM conversation_summaries
         WHERE killed = 0 AND parent_conversation_id = ''
           AND (not_fully_idle <> 0 OR status LIKE '%\\_RUNNING' ESCAPE '\\' OR status LIKE '%\\_BUSY' ESCAPE '\\')
         ORDER BY last_modified_time DESC LIMIT 16",
    )?;
    let rows: Vec<[String; 6]> = st
        .query_map([], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?]))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for [id, status, source, uris, input, modified] in rows {
        // the app also lists the CLI's conversations; those are read from the CLI's own folder
        if app && source.ends_with("_CLI") {
            continue;
        }
        // times not known yet are written as year 1
        let known = |t: &str| ai::iso_ms(t).filter(|t| (1_500_000_000_000..=now).contains(t));
        let Some((made, written)) = ag_times(dir, &id).or_else(|| known(&modified).map(|t| (t, t))) else { continue };
        if written < since || now.saturating_sub(written) >= QUIET_MS {
            continue;
        }
        let ask = ag_steps(dir, &id).contains(&AG_WAITING);
        let busy = status.ends_with("_RUNNING") || status.ends_with("_BUSY");
        // idle but "not fully": something runs in the background. A one-task agy waits for that and
        // goes on; otherwise the turn is over (a dev server left running, say)
        if !busy && !ask && !one_task.map(|t| written >= t).unwrap_or(false) {
            continue;
        }
        let started = known(&input).unwrap_or(made);
        out.push(Turn { id: format!("antigravity:{id}"), project: ag_project(&uris), started, ask, ..Default::default() });
    }
    Ok(out)
}

// ---------- the loop ----------

/// Whether a turn that is over ran to its end: not stopped by the user, failed, or cut off with
/// its process.
fn completed(tool: &str, t: &Turn) -> bool {
    let id = t.id.split_once(':').map(|(_, id)| id).unwrap_or_default();
    match tool {
        "claude" => {
            let home = ai::claude_home();
            claude_sessions(&home).iter().any(|s| s.session_id == id && s.status == "idle" && claude_alive(s))
                && !claude_transcript(&home, id)
                    .map(|p| crate::agents::cut_short(&p.to_string_lossy()))
                    .unwrap_or(false)
        }
        "codex" => newest_db(&ai::codex_home(), "thread_history_")
            .and_then(|p| open_db(&p).ok())
            .and_then(|c| {
                c.query_row("SELECT status FROM thread_turns WHERE thread_id = ?1 AND turn_id = ?2", [id, t.key.as_str()], |r| {
                    r.get::<_, String>(0)
                })
                .ok()
            })
            .map(|s| s == "completed")
            .unwrap_or(false),
        _ => ["antigravity", "antigravity-cli"]
            .iter()
            .map(|d| ag_steps(&ai::home().join(".gemini").join(d), id))
            .find(|s| !s.is_empty())
            .map(|s| s[0] == AG_DONE)
            .unwrap_or(false),
    }
}

/// The same notices for every tool: a turn finished, a turn waits for the user.
fn announce(tool: &str, name: &str, ended: Vec<Turn>, asks: Vec<Turn>) {
    if !notices() {
        return;
    }
    let now = now_ms();
    // from waiting straight to idle: the question was dismissed, nothing got done
    for t in ended.into_iter().filter(|t| !t.ask && completed(tool, t)) {
        let transcript = (tool == "claude")
            .then(|| claude_transcript(&ai::claude_home(), t.id.trim_start_matches("claude:")))
            .flatten();
        let target = window_of(tool, t.pid);
        notify::ai_done(tool, name, &t.id, &t.project, Some(now.saturating_sub(t.started)), transcript.as_deref(), target);
    }
    for t in asks {
        notify::ai_ask(tool, name, &t.id, &t.project, window_of(tool, t.pid));
    }
}

fn notices() -> bool {
    settings::bool_at("notify.on", true) && settings::bool_at("notify.aiDone", true)
}

/// Looks in a row that failed before a tool's turns are taken off the pill (a minute).
const MAX_FAILS: u32 = 30;

#[derive(Default)]
struct Poll {
    claude: HashMap<String, ClaudeRun>,
    /// per tool: failed looks in a row
    fails: HashMap<&'static str, u32>,
}

fn poll_turns(procs: &[Proc], poll: &mut Poll) {
    let now = now_ms();
    let slack = |t: u64| t.saturating_sub(5_000);
    let codex = match oldest_start(procs, "codex", None) {
        Some(since) => codex_turns(&ai::codex_home(), slack(since), now),
        None => Ok(Vec::new()),
    };
    let gemini = ai::home().join(".gemini");
    let mut ag: rusqlite::Result<Vec<Turn>> = Ok(Vec::new());
    for (kind, sub) in [(Kind::App, "antigravity"), (Kind::Cli, "antigravity-cli")] {
        let Some(since) = oldest_start(procs, "antigravity", Some(kind)) else { continue };
        let one_task = procs
            .iter()
            .filter(|p| kind == Kind::Cli && p.tool == "antigravity" && p.kind == kind)
            .filter(|p| ai::command_line(p.pid).map(|c| ag_one_task(&c)).unwrap_or(false))
            .filter_map(|p| notify::process_create_time(p.pid))
            .min()
            .map(|t| slack(unix_ms(t)));
        ag = match (ag, ag_turns(&gemini.join(sub), kind == Kind::App, slack(since), one_task, now)) {
            (Ok(mut a), Ok(b)) => {
                a.extend(b);
                Ok(a)
            }
            (Err(e), _) | (_, Err(e)) => Err(e),
        };
    }
    let claude = claude_turns(&ai::claude_home(), &mut poll.claude, claude_alive);
    for (tool, name, r) in [("claude", "Claude Code", Ok(claude)), ("codex", "Codex", codex), ("antigravity", "Antigravity", ag)] {
        match r {
            Ok(turns) => {
                poll.fails.remove(tool);
                let (ended, asks) = crate::agents::sync_watched(tool, name, turns);
                announce(tool, name, ended, asks);
            }
            // locked for a moment, or a layout this version doesn't know: said once, and what is
            // shown doesn't stay for good
            Err(e) => {
                let n = poll.fails.entry(tool).or_insert(0);
                *n += 1;
                if *n == 1 {
                    log(format!("agents: reading {tool}'s turns failed: {e}"));
                } else if *n == MAX_FAILS {
                    crate::agents::sync_watched(tool, name, Vec::new());
                }
            }
        }
    }
}

fn run() {
    let mut known: Known = HashMap::new();
    let mut last_seen: HashMap<&'static str, u64> = HashMap::new();
    let mut poll = Poll::default();
    loop {
        crate::perf::tick("ai tools");
        let live = settings::bool_at("ai.live", true) || notices();
        if live || settings::bool_at("ai.on", true) {
            let procs = find_procs(&notify::process_tree(), &mut known);
            let windows = if procs.iter().any(|p| p.kind == Kind::App) { notify::pids_with_window() } else { HashSet::new() };
            let mono = mono_ms();
            for p in &procs {
                if p.kind == Kind::Cli || windows.contains(&p.pid) {
                    last_seen.insert(p.tool, mono);
                }
            }
            let open: Vec<&'static str> = ai::TOOLS
                .iter()
                .map(|(t, _)| *t)
                .filter(|t| last_seen.get(t).map(|at| mono.saturating_sub(*at) < LINGER_MS).unwrap_or(false))
                .collect();
            let changed = {
                let mut g = OPEN.lock().unwrap();
                let changed = g.0 != open || !g.1;
                *g = (open.clone(), true);
                changed
            };
            if changed {
                log(format!("ai tools open: {}", if open.is_empty() { "none".into() } else { open.join(", ") }));
                notify::emit("ai-open", open);
            }
            if live {
                poll_turns(&procs, &mut poll);
            }
        }
        std::thread::sleep(EVERY);
    }
}

pub fn start() {
    std::thread::spawn(run);
}

/// The window a watched turn runs in: the tool's desktop app, else the terminal or editor its CLI
/// was started from (`pid` when the turn names its process).
pub(crate) fn window_of(tool: &str, pid: u32) -> Target {
    let tree = notify::process_tree();
    if pid != 0 {
        return notify::window_of_process(pid, &tree);
    }
    let mut procs = find_procs(&tree, &mut HashMap::new());
    procs.retain(|p| p.tool == tool);
    procs.sort_by_key(|p| p.kind == Kind::Cli);
    procs
        .iter()
        .map(|p| match p.kind {
            Kind::App => notify::app_window(p.pid),
            Kind::Cli => notify::window_of_process(p.pid, &tree),
        })
        .find(|t| !matches!(t, Target::None))
        .unwrap_or(Target::None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_797_936_400_000;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("micabar-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tells_apps_clis_and_helpers_apart() {
        let npm = r"d:\npm\node_modules\@anthropic-ai\claude-code\bin\claude.exe";
        assert_eq!(classify("claude.exe", npm, "powershell.exe"), Some(("claude", Kind::Cli)));
        assert_eq!(
            classify("claude.exe", r"c:\users\a\appdata\local\anthropicclaude\app-1.0\claude.exe", "explorer.exe"),
            Some(("claude", Kind::App))
        );
        let pkg = r"c:\program files\windowsapps\openai.codex_26.1_x64__2p2\app\chatgpt.exe";
        assert_eq!(classify("chatgpt.exe", pkg, "explorer.exe"), Some(("codex", Kind::App)));
        assert_eq!(classify("chatgpt.exe", r"c:\x\openai.chatgpt-desktop_1\chatgpt.exe", "explorer.exe"), None);
        assert_eq!(classify("codex.exe", "", "chatgpt.exe"), None);
        assert_eq!(classify("codex.exe", "", "pwsh.exe"), Some(("codex", Kind::Cli)));
        assert_eq!(classify("codex-windows-sandbox-service.exe", "", "services.exe"), None);
    }

    /// What this PC looks like right now: `cargo test live_look -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_look() {
        let mut known = HashMap::new();
        let mut poll = Poll::default();
        for _ in 0..30 {
            let t0 = std::time::Instant::now();
            let procs = find_procs(&notify::process_tree(), &mut known);
            let windows = notify::pids_with_window();
            let open: HashSet<&str> =
                procs.iter().filter(|p| p.kind == Kind::Cli || windows.contains(&p.pid)).map(|p| p.tool).collect();
            let looked = t0.elapsed();
            poll_turns(&procs, &mut poll);
            let turns: Vec<String> = crate::agents::list()
                .iter()
                .map(|s| format!("{} {} {} {}s", s.tool, s.project, s.state, now_ms().saturating_sub(s.started) / 1000))
                .collect();
            println!("open {open:?} | {} procs | turns {turns:?} | look {looked:?}, total {:?}", procs.len(), t0.elapsed());
            std::thread::sleep(EVERY);
        }
        for t in ["claude", "codex", "antigravity"] {
            println!("window of {t}: {:?}", window_of(t, 0));
        }
    }

    #[test]
    fn reads_claude_sessions() {
        let d = temp("claude");
        std::fs::create_dir_all(d.join("sessions")).unwrap();
        let put = |n: &str, t: &str| std::fs::write(d.join("sessions").join(n), t).unwrap();
        put("1.json", r#"{"pid":1,"sessionId":"a","cwd":"D:\\w\\app","procStart":"134","status":"busy","statusUpdatedAt":5000,"promptedAt":4990}"#);
        // waiting keeps the turn's start; a prompt queued while it works doesn't move it
        put("2.json", r#"{"pid":2,"sessionId":"b","cwd":"D:\\w","status":"waiting","statusUpdatedAt":9000,"promptedAt":4000}"#);
        put("3.json", r#"{"pid":3,"sessionId":"c","cwd":"D:\\w","status":"busy","statusUpdatedAt":5000,"promptedAt":8000}"#);
        put("4.json", r#"{"pid":4,"sessionId":"d","cwd":"D:\\w","status":"idle","statusUpdatedAt":5000}"#);
        put("5.json", r#"{"pid":5,"sessionId":"dead","cwd":"D:\\w","status":"busy","statusUpdatedAt":5000}"#);
        put("6.json", r#"{"pid":6,"sessionId":"old","cwd":"D:\\w"}"#);
        put("6.abc.key", "{}");
        let mut runs = HashMap::new();
        let mut t = claude_turns(&d, &mut runs, |s| s.pid != 5);
        t.sort_by(|a, b| a.id.cmp(&b.id));
        let got: Vec<(&str, &str, u64, bool, u32)> =
            t.iter().map(|t| (t.id.as_str(), t.project.as_str(), t.started, t.ask, t.pid)).collect();
        assert_eq!(got, [("claude:a", "app", 4990, false, 1), ("claude:b", "w", 4000, true, 2), ("claude:c", "w", 5000, false, 3)]);

        // one session over time: (state, waits for, state since, last prompt) -> (start, asks)
        for f in ["1.json", "2.json", "3.json", "4.json", "5.json", "6.json"] {
            std::fs::remove_file(d.join("sessions").join(f)).unwrap();
        }
        let mut runs = HashMap::new();
        for (status, waits, since, prompted, want) in [
            ("idle", "", 1000, 0, None),
            ("waiting", "dialog open", 1500, 0, None),    // /model while idle
            ("busy", "", 2010, 2000, Some((2000, false))),
            ("busy", "", 2010, 2500, Some((2000, false))), // a prompt queued meanwhile
            ("waiting", "permission prompt", 3000, 2000, Some((2000, true))),
            ("waiting", "dialog open", 3100, 2000, Some((2000, false))),
            ("busy", "", 3200, 2000, Some((2000, false))),
            ("busy", "", 4010, 4000, Some((4000, false))), // the idle moment between was missed
            ("idle", "", 5000, 4000, None),
            ("busy", "", 9000, 4000, Some((9000, false))), // woken by a background task
        ] {
            put("7.json", &serde_json::json!({ "pid": 7, "sessionId": "x", "cwd": "D:\\w", "status": status,
                "waitingFor": waits, "statusUpdatedAt": since, "promptedAt": prompted }).to_string());
            let t = claude_turns(&d, &mut runs, |_| true);
            assert_eq!(t.first().map(|t| (t.started, t.ask)), want, "{status} {waits} since {since}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reads_codex_turns() {
        let d = temp("codex");
        // an older layout next to the current one is ignored
        std::fs::write(d.join("thread_history_1.sqlite"), b"").unwrap();
        let c = Connection::open(d.join("thread_history_2.sqlite")).unwrap();
        let s = NOW as i64 / 1000;
        c.execute_batch(&format!(
            "CREATE TABLE thread_turns(thread_id TEXT, turn_id TEXT, status TEXT, started_at INTEGER);
             CREATE TABLE thread_items(thread_id TEXT, turn_id TEXT, created_at_ms INTEGER, completed_at_ms INTEGER);
             INSERT INTO thread_turns VALUES ('a','1','inProgress',{}), ('a','0','inProgress',{}),
               ('b','1','completed',{}), ('old','1','inProgress',{}), ('sub','1','inProgress',{}), ('dead','1','inProgress',{});
             INSERT INTO thread_items VALUES ('a','1',{},NULL);",
            s - 4000, s - 5000, s - 5, s - 90_000, s - 5, s - 4000, NOW as i64 - 1000
        ))
        .unwrap();
        let c = Connection::open(d.join("state_5.sqlite")).unwrap();
        c.execute_batch(
            r#"CREATE TABLE threads(id TEXT, cwd TEXT, source TEXT);
               INSERT INTO threads VALUES ('a','\\?\D:\work\my app','vscode'), ('sub','D:\x','{"subagent":{"other":"guardian"}}');"#,
        )
        .unwrap();
        let t = codex_turns(&d, NOW - 10_000_000, NOW).unwrap();
        // 'a' ran long but wrote a second ago; 'dead' is as old and silent; 'old' predates the process
        assert_eq!(t, vec![Turn { id: "codex:a".into(), project: "my app".into(), started: (s as u64 - 4000) * 1000, key: "1".into(), ..Default::default() }]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reads_antigravity_turns() {
        let d = temp("ag");
        std::fs::create_dir_all(d.join("conversations")).unwrap();
        let c = Connection::open(d.join("conversation_summaries.db")).unwrap();
        c.execute_batch(
            r#"CREATE TABLE conversation_summaries(conversation_id text, status text, source text, workspace_uris text,
                 last_user_input_time datetime, last_modified_time datetime, killed numeric, parent_conversation_id text, not_fully_idle numeric);
               INSERT INTO conversation_summaries VALUES
               ('run','CASCADE_RUN_STATUS_RUNNING','','["file:///D:/p/attachments","file:///D:/p/my%20app"]','2026-12-22 10:45:00.5+00:00','2026-12-22 10:46:30+00:00',0,'',1),
               ('ask','CASCADE_RUN_STATUS_RUNNING','','','2026-12-22 10:45:00+00:00','2026-12-22 10:46:30+00:00',0,'',1),
               ('idle','CASCADE_RUN_STATUS_IDLE','','','2026-12-22 10:45:00+00:00','2026-12-22 10:46:30+00:00',0,'',0),
               ('bg','CASCADE_RUN_STATUS_IDLE','','','2026-12-22 10:45:00+00:00','2026-12-22 10:46:30+00:00',0,'',1),
               ('cli','CASCADE_RUN_STATUS_RUNNING','CORTEX_TRAJECTORY_SOURCE_CLI','','2026-12-22 10:45:00+00:00','2026-12-22 10:46:30+00:00',0,'',1),
               ('sub','CASCADE_RUN_STATUS_RUNNING','','','2026-12-22 10:45:00+00:00','2026-12-22 10:46:30+00:00',0,'run',1),
               ('stale','CASCADE_RUN_STATUS_RUNNING','','','2026-12-16 10:45:00+00:00','2026-12-16 10:46:30+00:00',0,'',1);"#,
        )
        .unwrap();
        let s = Connection::open(d.join("conversations").join("ask.db")).unwrap();
        s.execute_batch("CREATE TABLE steps(idx integer, status integer); INSERT INTO steps VALUES (0,3),(1,9);").unwrap();
        let mut t = ag_turns(&d, true, 0, None, NOW).unwrap();
        t.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(t.len(), 2, "{t:?}");
        assert_eq!((t[0].id.as_str(), t[0].ask), ("antigravity:ask", true));
        assert_eq!((t[1].id.as_str(), t[1].ask, t[1].project.as_str()), ("antigravity:run", false, "my app"));
        assert_eq!(t[1].started, ai::iso_ms("2026-12-22T10:45:00.5Z").unwrap());
        let later = now_ms() + 10_000;
        assert!(ag_turns(&d, true, later, None, later).unwrap().is_empty(), "nothing from before the process");

        // a one-task agy that waits for its background command is still at work
        let ids = |v: Vec<Turn>| {
            let mut v: Vec<String> = v.into_iter().map(|t| t.id.trim_start_matches("antigravity:").to_string()).collect();
            v.sort();
            v
        };
        assert_eq!(ids(ag_turns(&d, false, 0, Some(0), NOW).unwrap()), ["ask", "bg", "cli", "run"]);
        assert_eq!(ids(ag_turns(&d, false, 0, Some(NOW), NOW).unwrap()), ["ask", "cli", "run"]);

        // the first turn of a new conversation: no times in the summaries yet, only its file has them
        let now = now_ms();
        c.execute_batch(
            r#"DELETE FROM conversation_summaries;
               INSERT INTO conversation_summaries VALUES
               ('new','CASCADE_RUN_STATUS_RUNNING','','','0001-01-01 00:00:00+00:00','0001-01-01 00:00:00+00:00',0,'',1),
               ('gone','CASCADE_RUN_STATUS_RUNNING','','','0001-01-01 00:00:00+00:00','0001-01-01 00:00:00+00:00',0,'',1);"#,
        )
        .unwrap();
        std::fs::write(d.join("conversations").join("new.db"), b"").unwrap();
        let t = ag_turns(&d, false, now - 60_000, None, now + 60_000).unwrap();
        assert_eq!(t.len(), 1, "{t:?}");
        assert!(t[0].id == "antigravity:new" && t[0].started.abs_diff(now) < 10_000, "{t:?}");
        // left "running" by an agy that was killed, while a later one runs; reading it (which leaves
        // an empty -wal) doesn't bring it back
        std::fs::write(d.join("conversations").join("new.db-wal"), b"").unwrap();
        assert!(ag_turns(&d, false, now + 10_000, None, now + 60_000).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tells_one_task_agy_from_an_open_one() {
        for c in ["agy.exe -p hello", "\"C:\\x\\agy.exe\" --input-format stream-json --mode plan", "agy --print=hi"] {
            assert!(ag_one_task(c), "{c}");
        }
        for c in ["agy.exe", "agy.exe --conversation abc -i hello", "agy.exe --print-timeout 5s", "agy usage"] {
            assert!(!ag_one_task(c), "{c}");
        }
    }
}
