//! User settings: one JSON document in %LOCALAPPDATA%\MicaBar\settings.json.
//! The page edits it by sending partial patches; missing keys fall back to the defaults, so new
//! settings added in later versions appear with their default values.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HotSettings {
    pub hover_delay_ms: u64,
    pub click_mode: bool,
    pub passthrough: bool,
    pub peek: bool,
    /// 0 = saver, 1 = balanced, 2 = smooth
    pub profile: u8,
    pub fullscreen_hide: bool,
    /// hovering opens the island over a fullscreen app as well
    pub fullscreen_open: bool,
    pub monitor_cursor: bool,
    pub line_when_maximized: bool,
    pub shape_style_line: bool,
}

static HOT: AtomicU64 = AtomicU64::new(0);
static DISK_VER: Mutex<u64> = Mutex::new(0);

struct StoreState {
    val: Value,
    ver: u64,
}

fn pack_hot(v: &Value) -> u64 {
    let hover_delay_ms = v
        .pointer("/interaction/hoverDelay")
        .and_then(|x| x.as_f64())
        .unwrap_or(500.0)
        .clamp(0.0, 3000.0) as u64;
    let click_mode = v.pointer("/interaction/expand").and_then(|x| x.as_str()) == Some("click");
    let passthrough = v.pointer("/interaction/passthrough").and_then(|x| x.as_bool()).unwrap_or(false);
    let peek = v.pointer("/interaction/peek").and_then(|x| x.as_bool()).unwrap_or(true);
    let profile: u8 = match v.pointer("/general/profile").and_then(|x| x.as_str()).unwrap_or("balanced") {
        "saver" => 0,
        "smooth" => 2,
        _ => 1,
    };
    let fullscreen = v.pointer("/interaction/fullscreen").and_then(|x| x.as_str()).unwrap_or("open");
    let fullscreen_hide = fullscreen == "hide";
    let fullscreen_open = fullscreen == "open";
    let monitor_cursor = v.pointer("/general/monitor").and_then(|x| x.as_str()) == Some("cursor");
    let line_when_maximized = v
        .pointer("/shape/lineWhenMaximized")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let shape_style_line = v.pointer("/shape/style").and_then(|x| x.as_str()) == Some("line");
    (1u64 << 63)
        | (hover_delay_ms & 0xffff_ffff)
        | ((click_mode as u64) << 32)
        | ((passthrough as u64) << 33)
        | ((peek as u64) << 34)
        | (((profile as u64) & 0b11) << 35)
        | ((fullscreen_hide as u64) << 37)
        | ((monitor_cursor as u64) << 38)
        | ((line_when_maximized as u64) << 39)
        | ((shape_style_line as u64) << 40)
        | ((fullscreen_open as u64) << 41)
}

fn unpack_hot(raw: u64) -> HotSettings {
    HotSettings {
        hover_delay_ms: raw & 0xffff_ffff,
        click_mode: (raw >> 32) & 1 != 0,
        passthrough: (raw >> 33) & 1 != 0,
        peek: (raw >> 34) & 1 != 0,
        profile: ((raw >> 35) & 0b11) as u8,
        fullscreen_hide: (raw >> 37) & 1 != 0,
        monitor_cursor: (raw >> 38) & 1 != 0,
        line_when_maximized: (raw >> 39) & 1 != 0,
        shape_style_line: (raw >> 40) & 1 != 0,
        fullscreen_open: (raw >> 41) & 1 != 0,
    }
}

fn sync_hot(v: &Value) {
    HOT.store(pack_hot(v), Ordering::Release);
}

pub fn hot() -> HotSettings {
    let mut raw = HOT.load(Ordering::Acquire);
    if raw & (1u64 << 63) == 0 {
        let _ = store();
        raw = HOT.load(Ordering::Acquire);
    }
    unpack_hot(raw)
}

/// Atomically writes `bytes` to `path` via a synced sibling `.tmp` file, retrying `rename` on
/// transient Windows sharing / `PermissionDenied` errors and cleaning up `.tmp` on failure.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp_os);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let mut attempt = 0;
    loop {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let transient = e.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(5 | 32 | 33));
                if transient && attempt < 4 {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(15));
                    continue;
                }
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        }
    }
}

fn persist_versioned(ver: u64, bytes: &[u8]) {
    let mut written = DISK_VER.lock().unwrap();
    if ver <= *written {
        return;
    }
    if atomic_write(&path(), bytes).is_ok() {
        *written = ver;
    }
}

fn path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    let d = PathBuf::from(base).join("MicaBar");
    let _ = std::fs::create_dir_all(&d);
    d.join("settings.json")
}

pub fn defaults() -> Value {
    json!({
        "general": {
            "autostart": false,
            "autoUpdate": true,
            "lang": "auto",
            // saver | balanced | smooth
            "profile": "balanced",
            // primary | cursor | <monitor name>
            "monitor": "primary",
            // the first-run tour on the island was finished or skipped
            "tourDone": false
        },
        "interaction": {
            // hover | click
            "expand": "hover",
            "hoverDelay": 500,
            // how long a press has to be held before the island is grabbed (fling it along the edge)
            "holdMs": 260,
            // mouse never opens the island; only the hotkey does, clicks pass through
            "passthrough": false,
            // hover mode: the collapsed pill turns see-through while the cursor rests on it
            "peek": true,
            "hotkey": "Ctrl+Alt+N",
            // fullscreen app in front: open (hovering opens the island as usual) | pill (shown, never
            // opens by itself) | hide
            "fullscreen": "open"
        },
        "shape": {
            // capsule | notch | line
            "style": "capsule",
            // top | bottom | left | right
            "dock": "top",
            // where along that edge: start (left / top) | center | end (right / bottom); set by flinging
            "anchor": "center",
            "lineWhenMaximized": false
        },
        "pill": {
            // shown side by side in this order; what doesn't fit the width takes turns in one slot at the end
            "items": [
                { "id": "exits", "on": true },
                { "id": "speed", "on": true },
                { "id": "ai-claude", "on": true },
                { "id": "ai-codex", "on": true },
                { "id": "ai-antigravity", "on": true },
                { "id": "ai-grok", "on": true },
                { "id": "media", "on": true },
                { "id": "leaks", "on": true },
                { "id": "conns", "on": false },
                { "id": "latency", "on": false },
                { "id": "cpu", "on": false },
                { "id": "mem", "on": false },
                { "id": "clock", "on": false },
                { "id": "exit", "on": false },
                { "id": "rotate", "on": false },
                { "id": "notes", "on": true },
                { "id": "clip", "on": true }
            ],
            // simple | digital | serif
            "clockStyle": "simple",
            "clockSeconds": false
        },
        "size": {
            // collapsed pill: height, and width (0 = fit the content, up to pillMaxW)
            "pillH": 44,
            "pillW": 0,
            "pillMaxW": 760,
            // expanded panel
            "panelW": 600,
            "panelH": 540
        },
        "rotate": {
            // the pill's rotating slot: cards shown one after another
            "interval": 5,
            "items": [
                { "id": "exits", "on": true },
                { "id": "media", "on": true },
                { "id": "ai", "on": true },
                { "id": "speed", "on": false },
                { "id": "latency", "on": false }
            ]
        },
        "ai": {
            "on": true,
            // AI tasks at work in the pill (Claude Code / Grok: hooks; Codex, Antigravity: their own files)
            "live": true,
            // minutes between queries (Claude: at least 10)
            "interval": 10,
            // proxy port the quota queries go through (0 = the proxy client's own port, found
            // automatically); there is no direct fallback
            "proxyPort": 0,
            "claude": true,
            "codex": true,
            "antigravity": true,
            "grok": true,
            // quota rings: which usage window each tool's ring shows (both | first | second | max),
            // colour steps by share used, and the three colours
            "ring": {
                // a tool's ring stands in the pill: open (while it is running) | work (only while it
                // works) | always
                "show": "open",
                "mode": { "claude": "both", "codex": "both", "antigravity": "both", "grok": "first" },
                "warn": 60,
                "crit": 85,
                "colors": { "ok": "#34d399", "warn": "#fbbf24", "crit": "#f87171" }
            }
        },
        "media": {
            "on": true,
            "cover": true,
            // the song in the pill: viz (cover + bars moving with the music) | title
            "pillStyle": "viz"
        },
        "exit": {
            // exit control (the Clash Party override: MicaBar group, per-group ports, guard rules);
            // false = never offered, the UI hides it (turning it off removes the override first)
            "control": true,
            // auto = the fallback (MATCH) group + the busiest proxy groups; manual = `groups`
            "mode": "auto",
            "groups": [],
            "max": 4,
            // registered organisation + type (home / hosting / mobile / proxy) of each exit IP,
            // looked up through the proxy port (ipapi.is + ip-api.com), cached 24 h per IP
            "ipOrg": true
        },
        // network diagnosis: quiet probes, a full check when they fail, system proxy watch
        "diag": { "on": true },
        // a note when a program reaches the internet for the first time (system programs under
        // the Windows folder only with "system")
        "firstNet": { "on": true, "system": false },
        "flash": {
            "exitChange": true,
            "nodeDown": true,
            "latencyHigh": true,
            "latencyMs": 800,
            "speedSpike": true,
            "speedMBps": 5
        },
        "panel": {
            "tabs": [
                { "id": "conns", "on": true },
                { "id": "listen", "on": true },
                { "id": "rules", "on": true },
                { "id": "guard", "on": true },
                { "id": "speed", "on": true },
                { "id": "traffic", "on": true },
                { "id": "nodes", "on": true }
            ],
            // pages of the open island, switched by the icons at its top
            "pages": [
                { "id": "net", "on": true },
                { "id": "sys", "on": true },
                { "id": "music", "on": true },
                { "id": "ai", "on": true },
                { "id": "notes", "on": true },
                { "id": "clip", "on": true }
            ]
        },
        "notify": {
            "on": true,
            // sources: Windows toasts (notification database), taskbar flashes (WeChat…)
            "toast": true,
            "flash": true,
            // how a new note shows: icon (small app icon at the pill's right end) | inline (one
            // line in the pill for a few seconds) | card (the pill springs into a card)
            "style": "icon",
            // seconds a note shows (inline / card; longer while the cursor is on a card)
            "duration": 5,
            // source (app + sender, never the message text) | smart (text hidden while fullscreen /
            // recording) | full
            "privacy": "source",
            "followDnd": true,
            // a note when an AI task finishes or waits for the user (every tool)
            "aiDone": true,
            "quiet": { "on": false, "from": 23, "to": 8 },
            // local endpoint for Grok's hooks
            "port": 47900,
            // per app key: { "island": bool, "mute": bool }
            "apps": {}
        },
        // clipboard history: text (+ pictures), kept on disk encrypted for this Windows user or only
        // in memory, removed after days days (0 = never by age) / beyond max entries; pinned stay;
        // content a password manager marks private is skipped
        "clip": { "on": true, "images": true, "store": "disk", "days": 7, "max": 200, "skipPrivate": true },
        "meta": {
            // 2 = big pill with items side by side (0.2.4)
            "pillV": 2,
            // 1 = Antigravity ring shows 5 h + weekly of its busier model group (0.2.6)
            "ringV": 1,
            // 1 = notifications: the page and the pill's unread count switched on once;
            // 2 = message text hidden by default ("所有的通知都不要显示内容")
            "notifyV": 2,
            // 1 = the clipboard page and its pill icon switched on once (0.2.21)
            "clipV": 1,
            // 1 = hovering opens the island over fullscreen apps too (asked for)
            "fullscreenV": 1
        },
        "appearance": {
            // auto | glass-dark | glass-light | <preset id> | custom
            "theme": "auto",
            // live blurred backdrop; off = solid background (and no screen capture)
            "glass": true,
            // 20..100, 50 = default look
            "opacity": 50,
            // keeps text readable over any backdrop: off | normal | strong (white glass lifts dark
            // areas behind it, black glass dims bright ones, pixel by pixel)
            "legible": "normal",
            // the collapsed pill as a whole, text included (percent; the open panel is always opaque)
            "pillOpacity": 100,
            "font": "",
            // percent
            "scale": 100,
            // animations: auto (follow Windows "animation effects") | on | off
            "motion": "auto",
            "custom": { "base": "dark", "bg": "#16161c", "text": "#f2f2f5", "accent": "#60a5fa" }
        }
    })
}

fn same_kind(a: &Value, b: &Value) -> bool {
    matches!(
        (a, b),
        (Value::Null, Value::Null)
            | (Value::Bool(_), Value::Bool(_))
            | (Value::Number(_), Value::Number(_))
            | (Value::String(_), Value::String(_))
            | (Value::Array(_), Value::Array(_))
            | (Value::Object(_), Value::Object(_))
    )
}

/// Recursively fills keys missing or mismatched in `v` from `d` (arrays are taken as a whole from
/// `v`, except ordered `{id, on}` lists: ids added in a later version are appended, switched off).
fn fill(v: &mut Value, d: &Value) {
    if !same_kind(v, d) {
        *v = d.clone();
        return;
    }
    if let (Some(va), Some(da)) = (v.as_array_mut(), d.as_array()) {
        if !da.is_empty() && da.iter().all(|x| x.get("id").is_some()) {
            va.retain(|y| y.is_object() && y.get("id").and_then(|x| x.as_str()).is_some());
            for y in va.iter_mut() {
                if !y.get("on").map(|x| x.is_boolean()).unwrap_or(false) {
                    y["on"] = Value::Bool(false);
                }
            }
            for x in da {
                let id = x.get("id");
                if !va.iter().any(|y| y.get("id") == id) {
                    let mut add = x.clone();
                    add["on"] = Value::Bool(false);
                    va.push(add);
                }
            }
        }
        return;
    }
    if let (Some(vo), Some(dobj)) = (v.as_object_mut(), d.as_object()) {
        for (k, dv) in dobj {
            match vo.get_mut(k) {
                Some(x) if same_kind(x, dv) => fill(x, dv),
                _ => {
                    vo.insert(k.clone(), dv.clone());
                }
            }
        }
    }
}

/// Deep-merges `patch` into `v` (objects merge, everything else replaces).
fn merge(v: &mut Value, patch: &Value) {
    match (v.as_object_mut(), patch.as_object()) {
        (Some(vo), Some(po)) => {
            for (k, pv) in po {
                match vo.get_mut(k) {
                    Some(x) if x.is_object() && pv.is_object() => merge(x, pv),
                    _ => {
                        vo.insert(k.clone(), pv.clone());
                    }
                }
            }
        }
        _ => *v = patch.clone(),
    }
}

fn parse(raw: &[u8]) -> Option<Value> {
    serde_json::from_str(std::str::from_utf8(raw).ok()?.trim_start_matches('\u{feff}')).ok()
}

fn store() -> &'static Mutex<StoreState> {
    static S: OnceLock<Mutex<StoreState>> = OnceLock::new();
    S.get_or_init(|| {
        let mut v: Value = match std::fs::read(path()) {
            Ok(raw) => parse(&raw).unwrap_or_else(|| {
                // damaged: the next change writes the defaults over it, so keep a copy to repair
                let _ = std::fs::copy(path(), path().with_file_name("settings.json.bad"));
                crate::log("settings: settings.json can't be read, kept as settings.json.bad; using the defaults");
                json!({})
            }),
            Err(_) => json!({}),
        };
        if !v.is_object() {
            v = json!({});
        }
        let fresh = v.as_object().map(|o| o.is_empty()).unwrap_or(true);
        let old_pill = v.pointer("/meta/pillV").and_then(|x| x.as_u64()).unwrap_or(0) < 2;
        let old_ring = v.pointer("/meta/ringV").and_then(|x| x.as_u64()).unwrap_or(0) < 1;
        let notify_v = v.pointer("/meta/notifyV").and_then(|x| x.as_u64()).unwrap_or(0);
        let old_notify = notify_v < 1;
        let old_clip = v.pointer("/meta/clipV").and_then(|x| x.as_u64()).unwrap_or(0) < 1;
        let old_fullscreen = v.pointer("/meta/fullscreenV").and_then(|x| x.as_u64()).unwrap_or(0) < 1;
        let d = defaults();
        fill(&mut v, &d);
        let mut migrated = false;
        if notify_v < 2 && !fresh {
            // the first notification builds showed the text: now hidden unless chosen again
            if v.pointer("/notify/privacy").and_then(|x| x.as_str()) == Some("smart") {
                v["notify"]["privacy"] = json!("source");
            }
            v["meta"]["notifyV"] = json!(2);
            migrated = true;
        }
        if old_notify && !fresh {
            // new lists items arrive switched off; the notification page and count start on
            for (list, id) in [("/panel/pages", "notes"), ("/pill/items", "notes")] {
                if let Some(a) = v.pointer_mut(list).and_then(|x| x.as_array_mut()) {
                    for i in a.iter_mut().filter(|i| i.get("id").and_then(|x| x.as_str()) == Some(id)) {
                        i["on"] = json!(true);
                    }
                }
            }
            v["meta"]["notifyV"] = json!(2);
            migrated = true;
        }
        if old_clip && !fresh {
            // new list items arrive switched off; the clipboard page and pill icon start on (asked for)
            for list in ["/panel/pages", "/pill/items"] {
                if let Some(a) = v.pointer_mut(list).and_then(|x| x.as_array_mut()) {
                    for i in a.iter_mut().filter(|i| i.get("id").and_then(|x| x.as_str()) == Some("clip")) {
                        i["on"] = json!(true);
                    }
                }
            }
            v["meta"]["clipV"] = json!(1);
            migrated = true;
        }
        if old_fullscreen && !fresh {
            // "pill" was the old default, written into every settings file
            if v.pointer("/interaction/fullscreen").and_then(|x| x.as_str()) == Some("pill") {
                v["interaction"]["fullscreen"] = json!("open");
            }
            v["meta"]["fullscreenV"] = json!(1);
            migrated = true;
        }
        if old_ring && !fresh {
            // 0.2.6: Antigravity now reports 5-hour + weekly pools; "max" was the old default
            if v.pointer("/ai/ring/mode/antigravity").and_then(|x| x.as_str()) == Some("max") {
                v["ai"]["ring"]["mode"]["antigravity"] = json!("both");
            }
            v["meta"]["ringV"] = json!(1);
            migrated = true;
        }
        if old_pill && !fresh {
            // 0.2.4: bigger pill, items side by side instead of one rotating slot
            let h = v.pointer("/size/pillH").and_then(|x| x.as_f64()).unwrap_or(36.0).max(44.0);
            let w = v.pointer("/size/pillMaxW").and_then(|x| x.as_f64()).unwrap_or(520.0).max(760.0);
            v["size"]["pillH"] = json!(h);
            v["size"]["pillMaxW"] = json!(w);
            v["pill"]["items"] = d["pill"]["items"].clone();
            v["meta"]["pillV"] = json!(2);
            migrated = true;
        }
        sync_hot(&v);
        if migrated {
            if let Ok(bytes) = serde_json::to_vec_pretty(&v) {
                let _ = atomic_write(&path(), &bytes);
            }
        }
        Mutex::new(StoreState { val: v, ver: 0 })
    })
}

pub fn get() -> Value {
    store().lock().unwrap().val.clone()
}

pub fn update(patch: &Value) -> Value {
    let (ver, out, bytes) = {
        let mut s = store().lock().unwrap();
        merge(&mut s.val, patch);
        fill(&mut s.val, &defaults());
        sync_hot(&s.val);
        s.ver += 1;
        let bytes = serde_json::to_vec_pretty(&s.val).ok();
        (s.ver, s.val.clone(), bytes)
    };
    if let Some(b) = bytes {
        persist_versioned(ver, &b);
    }
    out
}

pub fn reset() -> Value {
    let (ver, out, bytes) = {
        let mut s = store().lock().unwrap();
        // "restore defaults" is about the look and behaviour: the tour doesn't come back
        let tour_done = s.val.pointer("/general/tourDone").cloned();
        s.val = defaults();
        if let Some(v) = tour_done {
            if v.is_boolean() {
                s.val["general"]["tourDone"] = v;
            }
        }
        sync_hot(&s.val);
        s.ver += 1;
        let bytes = serde_json::to_vec_pretty(&s.val).ok();
        (s.ver, s.val.clone(), bytes)
    };
    if let Some(b) = bytes {
        persist_versioned(ver, &b);
    }
    out
}

/// Dotted path lookup, e.g. "interaction.expand".
pub fn str_at(path: &str, default: &str) -> String {
    let s = store().lock().unwrap();
    let mut v = &s.val;
    for p in path.split('.') {
        match v.get(p) {
            Some(x) => v = x,
            None => return default.to_string(),
        }
    }
    v.as_str().unwrap_or(default).to_string()
}

pub fn bool_at(path: &str, default: bool) -> bool {
    let s = store().lock().unwrap();
    let mut v = &s.val;
    for p in path.split('.') {
        match v.get(p) {
            Some(x) => v = x,
            None => return default,
        }
    }
    v.as_bool().unwrap_or(default)
}

pub fn num_at(path: &str, default: f64) -> f64 {
    let s = store().lock().unwrap();
    let mut v = &s.val;
    for p in path.split('.') {
        match v.get(p) {
            Some(x) => v = x,
            None => return default,
        }
    }
    v.as_f64().unwrap_or(default)
}

/// Whether an item of an ordered `{id, on}` list is switched on.
pub fn item_on(list_path: &str, id: &str) -> bool {
    let s = store().lock().unwrap();
    let mut v = &s.val;
    for p in list_path.split('.') {
        match v.get(p) {
            Some(x) => v = x,
            None => return false,
        }
    }
    v.as_array()
        .map(|a| a.iter().any(|i| i.get("id").and_then(|x| x.as_str()) == Some(id) && i.get("on").and_then(|x| x.as_bool()).unwrap_or(false)))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_settings_pack_and_unpack_all_bits() {
        let d = defaults();
        let h = unpack_hot(pack_hot(&d));
        assert_eq!(h.hover_delay_ms, 500);
        assert!(!h.click_mode);
        assert!(!h.passthrough);
        assert!(h.peek);
        assert_eq!(h.profile, 1);
        assert!(!h.fullscreen_hide);
        assert!(h.fullscreen_open);
        assert!(!h.monitor_cursor);
        assert!(!h.line_when_maximized);
        assert!(!h.shape_style_line);

        let mut custom = d.clone();
        custom["interaction"]["hoverDelay"] = json!(1250);
        custom["interaction"]["expand"] = json!("click");
        custom["interaction"]["passthrough"] = json!(true);
        custom["interaction"]["peek"] = json!(false);
        custom["interaction"]["fullscreen"] = json!("hide");
        custom["general"]["profile"] = json!("smooth");
        custom["general"]["monitor"] = json!("cursor");
        custom["shape"]["lineWhenMaximized"] = json!(true);
        custom["shape"]["style"] = json!("line");

        let raw = pack_hot(&custom);
        assert_ne!(raw & (1u64 << 39), 0);
        assert_ne!(raw & (1u64 << 40), 0);
        let h2 = unpack_hot(raw);
        assert_eq!(h2.hover_delay_ms, 1250);
        assert!(h2.click_mode);
        assert!(h2.passthrough);
        assert!(!h2.peek);
        assert_eq!(h2.profile, 2);
        assert!(h2.fullscreen_hide);
        assert!(!h2.fullscreen_open);
        assert!(h2.monitor_cursor);
        assert!(h2.line_when_maximized);
        assert!(h2.shape_style_line);
    }
}
