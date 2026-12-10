//! Per-app traffic accounting by local day, split into "through a proxy node" and "direct".
//! One JSON file per day in %LOCALAPPDATA%\MicaBar\traffic\YYYY-MM-DD.json.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppTraffic {
    pub name: String,
    pub path: Option<String>,
    /// bytes: proxy up / down, direct up / down
    pub pu: f64,
    pub pd: f64,
    pub du: f64,
    pub dd: f64,
}

#[derive(Default)]
struct PendingDay {
    date: String,
    apps: HashMap<String, AppTraffic>,
    load_failed: bool,
}

#[derive(Default)]
pub struct Book {
    date: String,
    apps: HashMap<String, AppTraffic>,
    dirty: bool,
    /// True when the existing on-disk file for `self.date` could not be loaded (e.g. sharing lock
    /// or corrupt JSON); we must never blindly overwrite it with a partial in-memory map.
    load_failed: bool,
    /// Unflushed prior days preserved if midnight rollover flush failed.
    pending_flush: Vec<PendingDay>,
}

fn dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    let d = PathBuf::from(base).join("MicaBar").join("traffic");
    let _ = std::fs::create_dir_all(&d);
    d
}

// Howard Hinnant's civil <-> days algorithms (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn today_civil_day() -> i64 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut l: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut l) };
    days_from_civil(l.wYear as i64, l.wMonth as i64, l.wDay as i64)
}

fn date_from_day(z: i64) -> String {
    let (y, m, d) = civil_from_days(z);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Local date `days_ago` days before today, "YYYY-MM-DD".
pub fn local_date(days_ago: i64) -> String {
    date_from_day(today_civil_day() - days_ago)
}

fn day_cache() -> &'static Mutex<HashMap<String, HashMap<String, AppTraffic>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, HashMap<String, AppTraffic>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

enum LoadErr {
    Io(std::io::Error),
    Parse(String),
}

fn load_result(date: &str) -> Result<HashMap<String, AppTraffic>, LoadErr> {
    let path = dir().join(format!("{date}.json"));
    let mut last_err = None;
    for attempt in 0..3 {
        match std::fs::read_to_string(&path) {
            Ok(t) => {
                return serde_json::from_str::<HashMap<String, AppTraffic>>(t.trim_start_matches('\u{feff}'))
                    .map_err(|e| LoadErr::Parse(e.to_string()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(e) => {
                let transient = e.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(32) | Some(33));
                last_err = Some(e);
                if transient && attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    continue;
                }
                break;
            }
        }
    }
    Err(LoadErr::Io(last_err.unwrap()))
}

fn merge_apps(dst: &mut HashMap<String, AppTraffic>, delta: &HashMap<String, AppTraffic>) {
    for (k, a) in delta {
        let e = dst.entry(k.clone()).or_default();
        if e.name.is_empty() {
            e.name = a.name.clone();
        }
        if e.path.is_none() {
            e.path = a.path.clone();
        }
        e.pu += a.pu;
        e.pd += a.pd;
        e.du += a.du;
        e.dd += a.dd;
    }
}

fn backup_corrupt(date: &str) {
    let src = dir().join(format!("{date}.json"));
    let dst = dir().join(format!("{date}.corrupt-{}.json", crate::now_ms()));
    if std::fs::rename(&src, &dst).is_err() {
        let _ = std::fs::copy(&src, &dst);
    }
}

/// Loads an immutable past day's traffic, caching parsed JSON in memory.
/// Failed reads are never cached so a transient lock recovers on the next query.
fn load_past(date: &str) -> HashMap<String, AppTraffic> {
    if let Some(cached) = day_cache().lock().unwrap().get(date).cloned() {
        return cached;
    }
    match load_result(date) {
        Ok(data) => {
            let mut c = day_cache().lock().unwrap();
            if c.len() > 64 {
                c.clear();
            }
            c.insert(date.to_string(), data.clone());
            data
        }
        Err(LoadErr::Io(e)) => {
            crate::log(format!("traffic: failed to read {date}.json: {e}"));
            HashMap::new()
        }
        Err(LoadErr::Parse(e)) => {
            crate::log(format!("traffic: corrupt {date}.json: {e}"));
            HashMap::new()
        }
    }
}

/// Records are kept for today plus this many days before it; older day files are removed.
pub const KEEP_DAYS: i64 = 30;

/// Removes day files older than KEEP_DAYS (names are YYYY-MM-DD, so they compare as text).
fn prune() {
    let oldest = local_date(KEEP_DAYS);
    day_cache().lock().unwrap().retain(|k, _| k.as_str() >= oldest.as_str());
    let Ok(rd) = std::fs::read_dir(dir()) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(stem) = name.strip_suffix(".json") else { continue };
        let b = stem.as_bytes();
        let is_date = b.len() == 10 && b[4] == b'-' && b[7] == b'-' && stem.chars().filter(|c| c.is_ascii_digit()).count() == 8;
        if is_date && stem < oldest.as_str() {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

impl Book {
    fn load_for_day(date: &str) -> (HashMap<String, AppTraffic>, bool) {
        match load_result(date) {
            Ok(apps) => (apps, false),
            Err(LoadErr::Io(e)) => {
                crate::log(format!("traffic: failed to load {date}.json (will retry before write): {e}"));
                (HashMap::new(), true)
            }
            Err(LoadErr::Parse(e)) => {
                crate::log(format!("traffic: corrupt {date}.json (backing up before rewrite): {e}"));
                backup_corrupt(date);
                (HashMap::new(), false)
            }
        }
    }

    fn write_day(date: &str, apps: &mut HashMap<String, AppTraffic>, load_failed: &mut bool) -> bool {
        if *load_failed {
            match load_result(date) {
                Ok(mut on_disk) => {
                    merge_apps(&mut on_disk, apps);
                    *apps = on_disk;
                    *load_failed = false;
                }
                Err(LoadErr::Parse(e)) => {
                    crate::log(format!("traffic: corrupt {date}.json on retry (backing up): {e}"));
                    backup_corrupt(date);
                    *load_failed = false;
                }
                Err(LoadErr::Io(e)) => {
                    crate::log(format!("traffic: skipping overwrite of unreadable {date}.json: {e}"));
                    return false;
                }
            }
        }
        let Ok(t) = serde_json::to_string(apps) else {
            return false;
        };
        let path = dir().join(format!("{date}.json"));
        match crate::settings::atomic_write(&path, t.as_bytes()) {
            Ok(()) => {
                day_cache().lock().unwrap().remove(date);
                true
            }
            Err(e) => {
                crate::log(format!("traffic: flush {date}.json failed: {e}"));
                false
            }
        }
    }

    pub fn new() -> Book {
        prune();
        let date = local_date(0);
        let (apps, load_failed) = Self::load_for_day(&date);
        Book { date, apps, dirty: false, load_failed, pending_flush: Vec::new() }
    }

    /// Adds one tick of bytes for an app.
    pub fn add(&mut self, key: &str, name: &str, path: Option<&String>, proxy: (f64, f64), direct: (f64, f64)) {
        let today = local_date(0);
        if today != self.date {
            self.flush();
            if self.dirty {
                let prev = PendingDay {
                    date: self.date.clone(),
                    apps: std::mem::take(&mut self.apps),
                    load_failed: self.load_failed,
                };
                if let Some(existing) = self.pending_flush.iter_mut().find(|p| p.date == prev.date) {
                    merge_apps(&mut existing.apps, &prev.apps);
                    existing.load_failed |= prev.load_failed;
                } else {
                    if self.pending_flush.len() >= 7 {
                        self.pending_flush.remove(0);
                    }
                    self.pending_flush.push(prev);
                }
            }
            self.date = today.clone();
            let (apps, load_failed) = Self::load_for_day(&today);
            self.apps = apps;
            self.load_failed = load_failed;
            self.dirty = false;
            prune();
        }
        if proxy.0 + proxy.1 + direct.0 + direct.1 <= 0.0 {
            return;
        }
        let e = self.apps.entry(key.to_string()).or_default();
        e.name = name.to_string();
        if e.path.is_none() {
            e.path = path.cloned();
        }
        e.pu += proxy.0;
        e.pd += proxy.1;
        e.du += direct.0;
        e.dd += direct.1;
        self.dirty = true;
    }

    pub fn flush(&mut self) {
        if !self.pending_flush.is_empty() {
            let mut still = Vec::new();
            for mut p in std::mem::take(&mut self.pending_flush) {
                if !Self::write_day(&p.date, &mut p.apps, &mut p.load_failed) {
                    still.push(p);
                }
            }
            self.pending_flush = still;
        }
        if !self.dirty {
            return;
        }
        if Self::write_day(&self.date, &mut self.apps, &mut self.load_failed) {
            self.dirty = false;
        }
    }

    pub fn today(&self) -> (String, HashMap<String, AppTraffic>) {
        (self.date.clone(), self.apps.clone())
    }

    fn pending_for(&self, date: &str) -> Option<HashMap<String, AppTraffic>> {
        self.pending_flush.iter().find(|p| p.date == date).map(|p| p.apps.clone())
    }
}

/// Every program in the kept history: (name, path).
pub fn all_programs(book: &Book) -> Vec<(String, String)> {
    let mut seen: HashMap<String, (String, String)> = HashMap::new();
    let (today, today_apps) = book.today();
    let base_day = today_civil_day();
    for ago in 0..=KEEP_DAYS {
        let date = date_from_day(base_day - ago);
        let data = if date == today {
            today_apps.clone()
        } else if let Some(p) = book.pending_for(&date) {
            p
        } else {
            load_past(&date)
        };
        for a in data.into_values() {
            if let Some(p) = a.path {
                seen.entry(p.to_lowercase()).or_insert((a.name, p));
            }
        }
    }
    seen.into_values().collect()
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct DayTotal {
    pub date: String,
    pub pu: f64,
    pub pd: f64,
    pub du: f64,
    pub dd: f64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AppTotal {
    pub key: String,
    #[serde(flatten)]
    pub t: AppTraffic,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub days: Vec<DayTotal>,
    pub apps: Vec<AppTotal>,
}

/// The last `n` days (oldest first) with per-day totals, and per-app totals over the range
/// (or over the one day `focus`, "YYYY-MM-DD", when given).
pub fn report(book: &Book, n: i64, focus: Option<&str>) -> Report {
    let (today, today_apps) = book.today();
    let base_day = today_civil_day();
    let mut days = Vec::new();
    let mut apps: HashMap<String, AppTraffic> = HashMap::new();
    for ago in (0..n).rev() {
        let date = date_from_day(base_day - ago);
        let data = if date == today {
            today_apps.clone()
        } else if let Some(p) = book.pending_for(&date) {
            p
        } else {
            load_past(&date)
        };
        let mut d = DayTotal { date: date.clone(), ..Default::default() };
        let count = focus.map_or(true, |f| f == date);
        for (k, a) in data {
            d.pu += a.pu;
            d.pd += a.pd;
            d.du += a.du;
            d.dd += a.dd;
            if !count {
                continue;
            }
            let e = apps.entry(k).or_default();
            e.name = a.name;
            if e.path.is_none() {
                e.path = a.path;
            }
            e.pu += a.pu;
            e.pd += a.pd;
            e.du += a.du;
            e.dd += a.dd;
        }
        days.push(d);
    }
    let mut apps: Vec<AppTotal> = apps.into_iter().map(|(key, t)| AppTotal { key, t }).collect();
    apps.sort_by(|a, b| (b.t.pu + b.t.pd + b.t.du + b.t.dd).partial_cmp(&(a.t.pu + a.t.pd + a.t.du + a.t.dd)).unwrap_or(std::cmp::Ordering::Equal));
    apps.truncate(60);
    Report { days, apps }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn civil_roundtrip() {
        for z in [-1000i64, 0, 19000, 20500] {
            let (y, m, d) = civil_from_days(z);
            assert_eq!(days_from_civil(y, m, d), z);
        }
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }
}
