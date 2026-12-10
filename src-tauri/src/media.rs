//! Now playing: the Windows media session manager (GSMTC) — works with most players (NetEase
//! Cloud Music, QQ Music, Spotify, browsers, the Windows media player). Polled on a worker thread
//! with an MTA apartment; the cover is read when the track changes and again for a few polls after.

use std::future::{Future, IntoFuture};
use std::pin::pin;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::Serialize;
use windows::core::{Error as WinError, HRESULT};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamReference};

#[derive(Serialize, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NowPlaying {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// player's app id, e.g. "cloudmusic.exe" or "Spotify.exe"
    pub app: String,
    pub playing: bool,
    /// data: URL of the cover, when the player provides one
    pub cover: Option<String>,
    pub position: f64,
    pub duration: f64,
    pub at: u64,
    /// playback speed multiplier (1.0 when unreported); additive for UI progress extrapolation
    pub rate: f64,
}

const WINRT_TIMEOUT: Duration = Duration::from_millis(2500);
const COVER_TIMEOUT: Duration = Duration::from_millis(4000);

struct CondvarWake(Mutex<bool>, Condvar);

impl Wake for CondvarWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        let mut ready = self.0.lock().unwrap();
        *ready = true;
        self.1.notify_one();
    }
}

/// Polls a WinRT `IntoFuture` (`IAsyncOperation` / `DataReaderLoadOperation`) with a hard deadline
/// (never blocking `INFINITE`) and invokes `cancel` on timeout. Uses an `Arc<CondvarWake>` so late
/// WinRT completion callbacks after timeout are always memory-safe.
fn wait_winrt<F, T, C>(fut: F, cancel: C, timeout: Duration) -> windows::core::Result<T>
where
    F: IntoFuture<Output = windows::core::Result<T>>,
    C: FnOnce(),
{
    let state = Arc::new(CondvarWake(Mutex::new(false), Condvar::new()));
    let waker = Waker::from(state.clone());
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(fut.into_future());
    let deadline = Instant::now() + timeout;
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(res) => return res,
            Poll::Pending => {
                let mut ready = state.0.lock().unwrap();
                while !*ready {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        drop(ready);
                        cancel();
                        return Err(WinError::from_hresult(HRESULT(0x8007_05B4u32 as i32)));
                    };
                    let (g, res) = state.1.wait_timeout(ready, rem).unwrap();
                    ready = g;
                    if res.timed_out() && !*ready {
                        drop(ready);
                        cancel();
                        return Err(WinError::from_hresult(HRESULT(0x8007_05B4u32 as i32)));
                    }
                }
                *ready = false;
            }
        }
    }
}

pub type Shared = Arc<Mutex<Option<NowPlaying>>>;

type ControlMsg = (String, SyncSender<Result<(), String>>);

fn control_bus() -> &'static (Sender<ControlMsg>, Mutex<Option<Receiver<ControlMsg>>>) {
    static BUS: OnceLock<(Sender<ControlMsg>, Mutex<Option<Receiver<ControlMsg>>>)> = OnceLock::new();
    BUS.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        (tx, Mutex::new(Some(rx)))
    })
}

fn raster_mime(declared: &str, buf: &[u8]) -> Option<&'static str> {
    let m = declared.trim().split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match m.as_str() {
        "image/png" => return Some("image/png"),
        "image/jpeg" | "image/jpg" => return Some("image/jpeg"),
        "image/webp" => return Some("image/webp"),
        "image/gif" => return Some("image/gif"),
        "image/bmp" | "image/x-bmp" | "image/x-ms-bmp" => return Some("image/bmp"),
        _ => {}
    }
    if buf.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if buf.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if buf.len() >= 12 && &buf[0..4] == b"RIFF" && &buf[8..12] == b"WEBP" {
        Some("image/webp")
    } else if buf.starts_with(b"GIF87a") || buf.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if buf.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

fn read_cover(r: &IRandomAccessStreamReference) -> Option<String> {
    let open_op = r.OpenReadAsync().ok()?;
    let open_cancel = open_op.clone();
    let stream = wait_winrt(open_op, move || { let _ = open_cancel.Cancel(); }, COVER_TIMEOUT).ok()?;
    let size = stream.Size().ok()?;
    if size == 0 || size > 4 * 1024 * 1024 {
        return None;
    }
    let _ = stream.Seek(0);
    let declared = stream.ContentType().map(|s| s.to_string()).unwrap_or_default();
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    let target = size as usize;
    let mut buf = Vec::with_capacity(target);
    let mut chunk = Vec::new();
    while buf.len() < target {
        let want = (target - buf.len()) as u32;
        let op = reader.LoadAsync(want).ok()?;
        let op_cancel = op.clone();
        let n = wait_winrt(op, move || { let _ = op_cancel.Cancel(); }, COVER_TIMEOUT).ok()? as usize;
        if n == 0 || buf.len() + n > 4 * 1024 * 1024 {
            return None;
        }
        chunk.resize(n, 0);
        reader.ReadBytes(&mut chunk).ok()?;
        buf.extend_from_slice(&chunk);
    }
    let mime = raster_mime(&declared, &buf)?;
    Some(format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(&buf)))
}

fn app_label(aumid: &str) -> String {
    // "Spotify.exe", "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic", "308046B0AF4A39CB" (browsers)
    let a = aumid.rsplit('!').next().unwrap_or(aumid);
    a.trim_end_matches(".exe").rsplit('\\').next().unwrap_or(a).to_string()
}

/// Polls (1.5 s each) after a track change during which the cover is read again: players publish
/// the new title first and the new thumbnail a moment later (NetEase Cloud Music, QQ Music), and
/// browsers (YouTube Music) only after downloading the artwork, so a single read at the change kept
/// the previous song's cover (or none). Up to ~30 s; once a new cover arrived, two more reads.
const COVER_REREADS: u32 = 20;
const COVER_SETTLE: u32 = 2;
const WIN_EPOCH_100NS: i64 = 116_444_736_000_000_000;

fn is_playing(s: &Session) -> bool {
    s.GetPlaybackInfo()
        .and_then(|p| p.PlaybackStatus())
        .map(|st| st == Status::Playing)
        .unwrap_or(false)
}

fn playback_rate(s: &Session) -> f64 {
    s.GetPlaybackInfo()
        .ok()
        .and_then(|p| p.PlaybackRate().ok())
        .and_then(|r| r.Value().ok())
        .filter(|&r| r.is_finite() && r > 0.0 && r <= 16.0)
        .unwrap_or(1.0)
}

/// Returns candidate sessions in priority order:
/// current playing -> other playing -> current non-playing -> other non-playing.
fn ordered_sessions(mgr: &Manager) -> windows::core::Result<Vec<Session>> {
    let sessions = mgr.GetSessions()?;
    let cur = mgr.GetCurrentSession().ok();
    let cur_id = cur
        .as_ref()
        .and_then(|s| s.SourceAppUserModelId().ok())
        .map(|h| h.to_string());
    let mut playing_other = Vec::new();
    let mut idle_other = Vec::new();
    for i in 0..sessions.Size().unwrap_or(0) {
        let Ok(s) = sessions.GetAt(i) else { continue };
        let same_as_cur = cur.as_ref().map(|c| c == &s).unwrap_or(false)
            || cur_id
                .as_ref()
                .zip(s.SourceAppUserModelId().ok().map(|h| h.to_string()).as_ref())
                .map(|(a, b)| a == b && is_playing(&s) == cur.as_ref().map(is_playing).unwrap_or(false))
                .unwrap_or(false);
        if same_as_cur {
            continue;
        }
        if is_playing(&s) {
            playing_other.push(s);
        } else {
            idle_other.push(s);
        }
    }
    let mut out = Vec::new();
    if let Some(c) = cur {
        if is_playing(&c) {
            out.push(c);
            out.extend(playing_other);
            out.extend(idle_other);
        } else {
            out.extend(playing_other);
            out.push(c);
            out.extend(idle_other);
        }
    } else {
        out.extend(playing_other);
        out.extend(idle_other);
    }
    Ok(out)
}

fn pick_session(mgr: &Manager) -> windows::core::Result<Option<Session>> {
    Ok(ordered_sessions(mgr)?.into_iter().next())
}

struct PollCtx {
    last_key: String,
    last_app: String,
    last_album: String,
    last_cover: Option<String>,
    prev_cover: Option<String>,
    rereads: u32,
    had_cover_pref: bool,
    had_thumb: bool,
    session: Option<Session>,
}

impl PollCtx {
    fn reset(&mut self) {
        self.last_key.clear();
        self.last_app.clear();
        self.last_album.clear();
        self.last_cover = None;
        self.prev_cover = None;
        self.rereads = 0;
        self.had_thumb = false;
        self.session = None;
    }
}

/// One poll: walk prioritized sessions and pick the first whose metadata loads with a non-empty title.
/// Returns `Err` when the GSMTC manager itself is broken (e.g. Explorer/WinRT restarted).
fn poll(mgr: &Manager, ctx: &mut PollCtx) -> windows::core::Result<Option<(NowPlaying, bool)>> {
    let candidates = ordered_sessions(mgr)?;
    let mut picked = None;
    for s in candidates {
        let Ok(op) = s.TryGetMediaPropertiesAsync() else { continue };
        let op_cancel = op.clone();
        let Ok(props) = wait_winrt(op, move || { let _ = op_cancel.Cancel(); }, WINRT_TIMEOUT) else { continue };
        let title = props.Title().map(|h| h.to_string()).unwrap_or_default();
        if !title.is_empty() {
            picked = Some((s, props, title));
            break;
        }
    }
    let Some((s, props, title)) = picked else {
        ctx.reset();
        return Ok(None);
    };
    ctx.session = Some(s.clone());
    let artist = props.Artist().map(|h| h.to_string()).unwrap_or_default();
    let album = props.AlbumTitle().map(|h| h.to_string()).unwrap_or_default();
    let app = app_label(&s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default());
    let key = format!("{app}|{title}|{artist}|{album}");

    let want_cover = crate::settings::bool_at("media.cover", true);
    if !want_cover {
        ctx.last_key = key;
        ctx.last_app = app.clone();
        ctx.last_album = album.clone();
        ctx.last_cover = None;
        ctx.prev_cover = None;
        ctx.rereads = 0;
        ctx.had_thumb = false;
    } else {
        let thumb = props.Thumbnail().ok();
        let same_track = key == ctx.last_key;
        let app_or_album_changed = app != ctx.last_app || album != ctx.last_album || album.is_empty();
        if !same_track || !ctx.had_cover_pref {
            // Save previous track's cover BEFORE inspecting `thumb.is_none()` so stale cover detection works.
            let previous = if same_track { None } else { ctx.last_cover.take() };
            ctx.last_key = key;
            ctx.last_app = app.clone();
            ctx.last_album = album.clone();
            let first = thumb.as_ref().and_then(read_cover);
            ctx.rereads = if first.is_some() && first != previous { COVER_SETTLE } else { COVER_REREADS };
            ctx.prev_cover = previous;
            ctx.last_cover = first;
            ctx.had_thumb = thumb.is_some();
        } else if thumb.is_none() {
            // Transient Thumbnail() error or cover removed: clear display, and remember so we retry when it returns.
            ctx.last_cover = None;
            ctx.had_thumb = false;
        } else if !ctx.had_thumb && ctx.last_cover.is_none() {
            // Thumbnail() recovered after a transient failure: re-read immediately.
            ctx.had_thumb = true;
            if let Some(c) = thumb.as_ref().and_then(read_cover) {
                ctx.last_cover = Some(c);
            } else {
                ctx.rereads = ctx.rereads.max(COVER_SETTLE);
            }
        } else if ctx.rereads > 0 {
            ctx.rereads -= 1;
            match thumb.as_ref().and_then(read_cover) {
                Some(c) => {
                    if ctx.last_cover.as_ref() != Some(&c) {
                        if ctx.prev_cover.as_ref() != Some(&c) {
                            ctx.rereads = ctx.rereads.min(COVER_SETTLE);
                        }
                        ctx.last_cover = Some(c);
                    }
                    // If the player kept returning the previous track's artwork through all rereads
                    // even though the app or album changed (or album is empty like YouTube), drop the stale cover.
                    if ctx.rereads == 0 && ctx.prev_cover.is_some() && ctx.last_cover == ctx.prev_cover && app_or_album_changed {
                        ctx.last_cover = None;
                    }
                }
                None if ctx.rereads == 0 && ctx.prev_cover.is_some() && ctx.last_cover == ctx.prev_cover && app_or_album_changed => {
                    ctx.last_cover = None;
                }
                None => {}
            }
        }
    }
    ctx.had_cover_pref = want_cover;

    let playing = is_playing(&s);
    let rate = playback_rate(&s);
    let now_ms = crate::now_ms();
    let (mut position, mut duration, mut has_updated_ts) = (0.0, 0.0, false);
    if let Ok(tl) = s.GetTimelineProperties() {
        // TimeSpan = 100 ns ticks
        let start = tl.StartTime().map(|t| t.Duration as f64 / 1e7).unwrap_or(0.0);
        let raw_pos = tl.Position().map(|t| (t.Duration as f64 / 1e7) - start).unwrap_or(0.0).max(0.0);
        duration = tl.EndTime().map(|t| (t.Duration as f64 / 1e7) - start).unwrap_or(0.0).max(0.0);
        position = if duration > 0.0 { raw_pos.min(duration) } else { raw_pos };
        if let Ok(dt) = tl.LastUpdatedTime() {
            if dt.UniversalTime > WIN_EPOCH_100NS {
                has_updated_ts = true;
                let updated_ms = ((dt.UniversalTime - WIN_EPOCH_100NS) / 10_000) as u64;
                if playing && now_ms > updated_ms {
                    let elapsed = (now_ms - updated_ms) as f64 / 1000.0;
                    if elapsed < 86_400.0 {
                        position = raw_pos + elapsed * rate;
                        if duration > 0.0 {
                            position = position.min(duration);
                        }
                    }
                }
            }
        }
    }
    Ok(Some((
        NowPlaying {
            title,
            artist,
            album,
            app,
            playing,
            cover: ctx.last_cover.clone(),
            position,
            duration,
            at: now_ms,
            rate,
        },
        has_updated_ts,
    )))
}

fn send_action(session: &Session, action: &str) -> Result<(), String> {
    let op = match action {
        "next" => session.TrySkipNextAsync(),
        "previous" => session.TrySkipPreviousAsync(),
        _ => session.TryTogglePlayPauseAsync(),
    }
    .map_err(|e| e.to_string())?;
    let op_cancel = op.clone();
    wait_winrt(op, move || { let _ = op_cancel.Cancel(); }, WINRT_TIMEOUT).map_err(|e| e.to_string())?;
    Ok(())
}

fn request_mgr() -> windows::core::Result<Manager> {
    let op = Manager::RequestAsync()?;
    let op_cancel = op.clone();
    wait_winrt(op, move || { let _ = op_cancel.Cancel(); }, WINRT_TIMEOUT)
}

fn run_control(mgr: &mut Option<Manager>, cached: &Option<Session>, action: &str) -> Result<(), String> {
    if let Some(s) = cached {
        if send_action(s, action).is_ok() {
            return Ok(());
        }
    }
    if mgr.is_none() {
        *mgr = Some(request_mgr().map_err(|e| e.to_string())?);
    }
    let session = match pick_session(mgr.as_ref().unwrap()) {
        Ok(s) => s,
        Err(_) => {
            *mgr = Some(request_mgr().map_err(|e| e.to_string())?);
            pick_session(mgr.as_ref().unwrap()).map_err(|e| e.to_string())?
        }
    }
    .ok_or_else(|| crate::i18n::t("没有正在播放的程序"))?;
    send_action(&session, action)
}

/// Starts the poller; `on_change` runs whenever the track, play state, seek or cover changes.
pub fn start(state: Shared, on_change: impl Fn(Option<NowPlaying>) + Send + 'static) {
    let rx = control_bus()
        .1
        .lock()
        .unwrap()
        .take()
        .unwrap_or_else(|| mpsc::channel().1);
    std::thread::spawn(move || {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let mut mgr: Option<Manager> = None;
        let mut ctx = PollCtx {
            last_key: String::new(),
            last_app: String::new(),
            last_album: String::new(),
            last_cover: None,
            prev_cover: None,
            rereads: 0,
            had_cover_pref: true,
            had_thumb: false,
            session: None,
        };
        let mut last_emitted: Option<NowPlaying> = None;
        let mut fails = 0u32;

        let wait_or_handle = |rx: &Receiver<ControlMsg>, mgr: &mut Option<Manager>, session: &Option<Session>, timeout: Duration| {
            if let Ok((act, reply)) = rx.recv_timeout(timeout) {
                let _ = reply.send(run_control(mgr, session, &act));
                while let Ok((act2, reply2)) = rx.try_recv() {
                    let _ = reply2.send(run_control(mgr, session, &act2));
                }
                // Give the player a brief moment to publish its updated PlaybackStatus/track.
                std::thread::sleep(Duration::from_millis(120));
            }
        };

        loop {
            crate::perf::tick("media");
            let on = crate::settings::bool_at("media.on", true);
            if !on {
                ctx.reset();
                last_emitted = None;
                if state.lock().unwrap().take().is_some() {
                    on_change(None);
                }
                wait_or_handle(&rx, &mut mgr, &ctx.session, Duration::from_secs(3));
                continue;
            }
            if mgr.is_none() {
                match request_mgr() {
                    Ok(m) => {
                        mgr = Some(m);
                        fails = 0;
                    }
                    Err(e) => {
                        if fails == 0 {
                            crate::log(format!("media: session manager unavailable: {e}"));
                        }
                        fails += 1;
                        last_emitted = None;
                        if state.lock().unwrap().take().is_some() {
                            on_change(None);
                        }
                        wait_or_handle(&rx, &mut mgr, &ctx.session, Duration::from_secs(30));
                        continue;
                    }
                }
            }
            match poll(mgr.as_ref().unwrap(), &mut ctx) {
                Ok(polled) => {
                    let (now, has_updated_ts) = match polled {
                        Some((np, ts)) => (Some(np), ts),
                        None => (None, false),
                    };
                    // Compare against `last_emitted` (what the UI is actually extrapolating from) so
                    // steady drift from non-1x speed or buffering cannot be absorbed across polls.
                    let differs = match (&last_emitted, &now) {
                        (Some(a), Some(b)) => {
                            let expected_pos = if a.playing {
                                let p = a.position + (b.at.saturating_sub(a.at) as f64 / 1000.0) * a.rate.max(0.01);
                                if a.duration > 0.0 { p.min(a.duration) } else { p }
                            } else {
                                a.position
                            };
                            let seeked = (b.position - expected_pos).abs() > 3.0;
                            let dur_changed = (b.duration - a.duration).abs() > 0.5;
                            let rate_changed = (b.rate - a.rate).abs() > 0.05;
                            a.title != b.title
                                || a.artist != b.artist
                                || a.album != b.album
                                || a.playing != b.playing
                                || a.cover != b.cover
                                || a.app != b.app
                                || dur_changed
                                || rate_changed
                                || seeked
                        }
                        (None, None) => false,
                        _ => true,
                    };
                    let emit_val = {
                        let mut cur = state.lock().unwrap();
                        if differs {
                            *cur = now.clone();
                            last_emitted = now.clone();
                            Some(now)
                        } else {
                            if has_updated_ts {
                                *cur = now;
                            } else if let (Some(a), Some(b)) = (&mut *cur, &now) {
                                if (b.position - a.position).abs() > 0.01 {
                                    *a = b.clone();
                                }
                            }
                            None
                        }
                    };
                    if let Some(v) = emit_val {
                        on_change(v);
                    }
                }
                Err(e) => {
                    crate::log(format!("media: session query failed ({e}); reconnecting"));
                    mgr = None;
                    ctx.reset();
                    wait_or_handle(&rx, &mut mgr, &ctx.session, Duration::from_secs(2));
                    continue;
                }
            }
            wait_or_handle(&rx, &mut mgr, &ctx.session, Duration::from_millis(1500));
        }
    });
}

/// play-pause | next | previous on the active session (dispatched to the media MTA thread).
pub fn control(action: &str) -> Result<(), String> {
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    control_bus()
        .0
        .send((action.to_string(), reply_tx))
        .map_err(|_| crate::i18n::t("没有正在播放的程序"))?;
    reply_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| crate::i18n::t("没有正在播放的程序"))?
}
