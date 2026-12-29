//! The replay buffer.
//!
//! One long-running ffmpeg process captures the monitor on the GPU, encodes it with the GPU's hardware
//! encoder, mixes in the three audio pipes (see audio.rs) as AAC, and writes an MPEG-TS stream to stdout.
//! (Or Backtrack's own recorder does, the same way: capture/, an experimental setting.)
//! We keep that stream in RAM as a ring of chunks that each start at a video keyframe, dropping chunks
//! older than the buffer length. Saving writes the last N seconds back through ffmpeg (stream copy, no
//! re-encode) into an .mp4 that looks like a GG clip to the library: Game / Chat / Mic audio tracks plus
//! a BACKTRACK_META tag with the game name and markers.

use crate::audio::{Audio, AudioConfig, RATE};
use crate::ffmpeg::Tools;
use crate::settings::RecorderSettings;
use crate::util;
use serde::Serialize;
use std::collections::VecDeque;
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TS: usize = 188;
const VIDEO_PID: u16 = 0x100;

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TrackStatus {
    pub name: String,
    pub source: String,
    pub level: f32,
    pub active: bool,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct HotkeyStatus {
    pub action: String,
    pub keys: String,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Saved {
    pub path: String,
    pub game: String,
    pub duration: f64,
    pub at: u64,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RecorderStatus {
    pub state: String,
    pub error: Option<String>,
    pub buffer_secs: u32,
    pub filled_secs: f64,
    pub memory_mb: f64,
    pub encoder: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The chosen resolution couldn't be recorded, so it's the monitor's own (see no_gpu_scale).
    pub full_size: bool,
    /// Backtrack's own recorder is the one recording, not ffmpeg.
    pub own_recorder: bool,
    /// Why ffmpeg is recording although Backtrack's own recorder is turned on.
    pub own_recorder_error: Option<String>,
    pub game: Option<String>,
    pub mic_muted: bool,
    pub tracks: Vec<TrackStatus>,
    pub hotkeys: Vec<HotkeyStatus>,
    pub last_saved: Option<Saved>,
}

struct Chunk {
    wall_ms: u64,
    data: Arc<Vec<u8>>,
}

/// A chunk normally lasts one keyframe interval (a second). With no keyframes (the video stopped), one is closed
/// after this long anyway, so old audio still leaves the ring and a clip can't grow past the buffer length (a monitor
/// switched off once left a single 4 h 49 min chunk of audio).
const MAX_CHUNK_MS: u64 = 5000;

/// Audio this far ahead of the last video frame means the video has stopped for good: ffmpeg interleaves its output,
/// so while the video is only paused (a still screen) the audio waits for it (measured: never ahead at all over a 30 s
/// still screen). Once the capture ends (its monitor switched off or unplugged), ffmpeg carries on with audio alone.
const VIDEO_GONE_SECS: f64 = 5.0;

/// The stream id and PTS (90 kHz) of the PES packet a TS packet starts, if it starts one with a PTS.
fn pes_pts(p: &[u8]) -> Option<(u8, u64)> {
    if p[1] & 0x40 == 0 {
        return None;
    }
    let off = match (p[3] >> 4) & 3 {
        1 => 4,
        3 => 5 + p[4] as usize,
        _ => return None,
    };
    let h = p.get(off..off + 14)?;
    if h[..3] != [0, 0, 1] || h[7] & 0x80 == 0 {
        return None;
    }
    let q = &h[9..14];
    let pts = ((q[0] as u64 >> 1) & 7) << 30 | (q[1] as u64) << 22 | (q[2] as u64 >> 1) << 15 | (q[3] as u64) << 7 | q[4] as u64 >> 1;
    Some((h[3], pts))
}

/// `a - b` in 90 kHz ticks, across the 33-bit PTS wrap (every 26.5 hours).
fn pts_diff(a: u64, b: u64) -> i64 {
    const WRAP: i64 = 1 << 33;
    (a as i64 - b as i64 + WRAP / 2).rem_euclid(WRAP) - WRAP / 2
}

#[derive(Default)]
struct Ring {
    chunks: VecDeque<Chunk>,
    cur: Vec<u8>,
    cur_wall: u64,
    pat: Option<Vec<u8>>,
    pmt: Option<Vec<u8>>,
    pmt_pid: u16,
    bytes: usize,
    keep_ms: u64,
    /// The PTS of the latest video frame and audio packet, and of the first audio packet (see `video_lag_secs`).
    video_pts: Option<u64>,
    audio_pts: Option<u64>,
    first_audio_pts: Option<u64>,
}

impl Ring {
    /// Add one TS packet that arrived at `now` (wall clock, ms). True when it closed a chunk.
    fn push_packet(&mut self, p: &[u8], now: u64) -> bool {
        let pid = (((p[1] & 0x1f) as u16) << 8) | p[2] as u16;
        let pusi = p[1] & 0x40 != 0;
        let afc = (p[3] >> 4) & 3;
        if let Some((sid, pts)) = pes_pts(p) {
            if pid == VIDEO_PID {
                self.video_pts = Some(pts);
            } else if (0xC0..=0xDF).contains(&sid) {
                self.audio_pts = Some(pts);
                self.first_audio_pts.get_or_insert(pts);
            }
        }
        if pid == 0 {
            if pusi {
                let off = 5 + p[4] as usize;
                if off + 12 <= TS {
                    self.pmt_pid = (((p[off + 10] & 0x1f) as u16) << 8) | p[off + 11] as u16;
                }
            }
            self.pat = Some(p.to_vec());
            return false;
        }
        if pid == self.pmt_pid && self.pmt_pid != 0 {
            self.pmt = Some(p.to_vec());
            return false;
        }
        let keyframe = pid == VIDEO_PID && afc & 2 != 0 && p[4] > 0 && p[5] & 0x40 != 0;
        // Only at the start of a packet of its own (a PES), so a frame or an audio packet isn't cut in two.
        let overdue = !keyframe && pusi && self.cur_wall != 0 && now.saturating_sub(self.cur_wall) > MAX_CHUNK_MS;
        let mut new_chunk = false;
        if keyframe || overdue {
            if !self.cur.is_empty() {
                // A keyframe chunk is given 4 MiB up front: keep only what it holds (about half that at 15 Mbps, a
                // few KB in the burst of tiny chunks after a still screen, where 250 of them once held 1 GB).
                let mut data = std::mem::take(&mut self.cur);
                data.shrink_to_fit();
                let data = Arc::new(data);
                self.bytes += data.len();
                self.chunks.push_back(Chunk { wall_ms: self.cur_wall, data });
                new_chunk = true;
            }
            self.cur_wall = now;
            self.cur.reserve(if keyframe { 4 << 20 } else { 64 << 10 });
        }
        if self.cur_wall == 0 {
            return false; // nothing useful before the first keyframe
        }
        self.cur.extend_from_slice(p);
        if new_chunk {
            while self.chunks.len() > 1 && now.saturating_sub(self.chunks[1].wall_ms) > self.keep_ms {
                if let Some(c) = self.chunks.pop_front() {
                    self.bytes -= c.data.len();
                }
            }
        }
        new_chunk
    }

    fn filled_secs(&self) -> f64 {
        self.chunks.front().map(|c| util::now_ms().saturating_sub(c.wall_ms) as f64 / 1000.0).unwrap_or(0.0)
    }

    /// What a clip from `start_wall` on is made of: every chunk from the last one that starts by then (the first
    /// chunk otherwise), plus the one still filling, and when the first starts. None with nothing buffered yet.
    fn parts_from(&self, start_wall: u64) -> Option<(Vec<Arc<Vec<u8>>>, u64)> {
        let idx = self.chunks.iter().rposition(|c| c.wall_ms <= start_wall).unwrap_or(0);
        let first = self.chunks.get(idx)?.wall_ms;
        let mut parts: Vec<Arc<Vec<u8>>> = self.chunks.iter().skip(idx).map(|c| c.data.clone()).collect();
        if !self.cur.is_empty() {
            parts.push(Arc::new(self.cur.clone()));
        }
        Some((parts, first))
    }

    /// How far (seconds) the audio is ahead of the last video frame, or of the first audio if no frame has come yet.
    fn video_lag_secs(&self) -> f64 {
        let Some(a) = self.audio_pts else { return 0.0 };
        let v = self.video_pts.or(self.first_audio_pts).unwrap_or(a);
        pts_diff(a, v) as f64 / 90_000.0
    }
}

struct Session {
    id: u64,
    child: Option<Child>,
    /// Which recorder it is, for the log.
    who: &'static str,
    audio: Arc<Audio>,
    stopping: Arc<AtomicBool>,
    /// The end of what ffmpeg printed (only errors), logged when it stops.
    err_tail: Arc<Mutex<String>>,
    /// ffmpeg's memory limit (see FFMPEG_MEMORY_CAP); closing it ends ffmpeg too, should Backtrack itself go.
    cap: Option<crate::winutil::MemoryCap>,
}

/// Most memory the recorder's ffmpeg may commit. It needs about 330 MB; past this Windows refuses it more, ffmpeg
/// stops ("Cannot allocate memory") and the replay buffer restarts, rather than ffmpeg taking the PC's memory.
const FFMPEG_MEMORY_CAP: usize = 3 << 30;

pub struct Recorder {
    state: Mutex<(String, Option<String>)>,
    ring: Mutex<Ring>,
    session: Mutex<Option<Session>>,
    next_session: AtomicU64,
    cfg: Mutex<RecorderSettings>,
    dims: Mutex<(u32, u32, u32)>,
    encoder_desc: Mutex<String>,
    pub mic_muted: Arc<AtomicBool>,
    markers: Mutex<Vec<u64>>,
    pub last_saved: Mutex<Option<Saved>>,
    pub hotkeys: Mutex<Vec<HotkeyStatus>>,
    pub game: Mutex<Option<String>>,
    saving: AtomicBool,
    started_at: Mutex<Option<Instant>>,
    /// The GPU scaler failed on a game's frames: record at the monitor's own size until Backtrack restarts.
    no_gpu_scale: AtomicBool,
    /// Restarts in a row that didn't get the recorder running for a while (see [`retry_delay`]).
    failures: AtomicU32,
    /// Recording stopped by itself since it last ran: say so when it's running again.
    troubled: AtomicBool,
    /// The graphics driver was reset (gpu.rs), so the recorder's ffmpeg was stopped on purpose.
    gpu_reset: AtomicBool,
    /// When the graphics driver was last reset, and whether Backtrack's own recorder was the one that noticed.
    last_reset: Mutex<Option<(Instant, bool)>>,
    /// The video stopped while the audio carried on (see VIDEO_GONE_SECS), so ffmpeg was stopped on purpose.
    video_gone: AtomicBool,
    /// Backtrack's own recorder: whether it's the one running, whether it has ever worked since it was turned on, and
    /// if it was given up on (ffmpeg records until Backtrack restarts, or it's turned on again), why.
    own: AtomicBool,
    own_worked: AtomicBool,
    own_failed: Mutex<Option<String>>,
    /// Something to tell someone who may be in a game (kind, title, line), taken by rec_app for the corner pop-up.
    notice: Mutex<Option<(String, String, String)>>,
}

/// How long to wait before restarting after `failures` restarts in a row that didn't last, or None to give up.
/// About four minutes in all: long enough for a graphics driver to come back after a crash.
pub(crate) fn retry_delay(failures: u32) -> Option<std::time::Duration> {
    const SECS: [u64; 8] = [2, 5, 10, 20, 30, 60, 60, 60];
    SECS.get(failures as usize).map(|s| std::time::Duration::from_secs(*s))
}

/// Whether to give up on Backtrack's own recorder, and let ffmpeg record, now that it stopped: at once if it has never
/// worked here, or when it has but restarting it didn't help, `failures` times in a row. What would have stopped ffmpeg
/// too doesn't count, or gets it more tries. `driver`: the graphics driver was reset lately. `said`: its last words.
/// `monitor`: whether its monitor is there.
fn give_up_on_own(worked: bool, failures: u32, driver: bool, said: &str, monitor: bool) -> bool {
    use crate::capture::{CLOCK_CHANGED, MONITOR_GONE, NO_CARD};
    if said.contains(CLOCK_CHANGED) || said.contains(MONITOR_GONE) && !monitor {
        return false;
    }
    // A driver that crashed or is being updated can be away for a while. But if it crashes every time, it's us.
    // (While it's away, Windows has the monitor but no graphics card that shows it.)
    let away = worked && (said.contains(NO_CARD) || said.contains(MONITOR_GONE));
    failures >= if driver || away { 5 } else if worked { 2 } else { 0 }
}

/// Backtrack's own recorder stops by itself when the driver is reset, before gpu.rs notices. When that reports it, this
/// soon after, it's the same reset, and the recorder is on its way back already.
const SAME_RESET: std::time::Duration = std::time::Duration::from_secs(10);
/// This long after a reset, whatever goes wrong may still be the driver's doing.
const DRIVER_SETTLING: std::time::Duration = std::time::Duration::from_secs(120);

/// A recorder that ran at least this long before stopping was working: its restarts start counting afresh.
const RAN_FINE_SECS: u64 = 60;

/// ": what ffmpeg said" for a log line, or nothing when it said nothing.
fn said(tail: &str) -> String {
    let t = tail.trim();
    if t.is_empty() { String::new() } else { format!(": {t}") }
}

static ENCODER: OnceLock<String> = OnceLock::new();

/// Pick a hardware encoder that actually works on this PC (tested once with a 1-frame capture).
fn detect_encoder(tools: &Tools) -> String {
    ENCODER
        .get_or_init(|| {
            let try_run = |args: &[&str]| {
                tools
                    .ffmpeg_cmd()
                    .args(["-v", "error"])
                    .args(args)
                    .args(["-frames:v", "1", "-f", "null", "-"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            };
            let enc = if try_run(&["-f", "lavfi", "-i", "vsrc_amf=framerate=10", "-c:v", "h264_amf"]) {
                "amf"
            } else if try_run(&["-f", "lavfi", "-i", "ddagrab=framerate=10", "-c:v", "h264_nvenc"]) {
                "nvenc"
            } else {
                "x264"
            };
            util::log("info", &format!("recorder encoder: {enc}"));
            enc.to_string()
        })
        .clone()
}

/// Whether to capture through Windows Graphics Capture, which also resizes, rather than the encoder's own way. AMD always
/// does (see [`video_pipeline`]); NVENC only to resize, when ffmpeg's scale_d3d11 can't.
fn windows_capture(tools: &Tools, encoder: &str, scaled: bool) -> bool {
    match encoder {
        "amf" => gfx_capture(tools, "h264_amf"),
        "nvenc" => scaled && !d3d11_scales(tools) && gfx_capture(tools, "h264_nvenc"),
        _ => false,
    }
}

/// Whether ffmpeg's scale_d3d11 works: tried with one frame, or false once it has failed while recording.
static D3D11_SCALES: Mutex<Option<bool>> = Mutex::new(None);

/// It doesn't in FFmpeg 8.1 to 9.0 at least: it asks Direct3D for its NV12 frames as one array of 10 textures, which
/// Direct3D refuses on every graphics card ("Could not create the texture (80070057)"). FFmpeg made them one by one until
/// its commit efd484cb2d, and the fix (FFmpeg pull request 24115) isn't merged. Once it is, NVENC resizes on the GPU again.
fn d3d11_scales(tools: &Tools) -> bool {
    *D3D11_SCALES.lock().unwrap().get_or_insert_with(|| {
        let ok = tools
            .ffmpeg_cmd()
            .args(["-v", "error", "-init_hw_device", "d3d11va=gpu", "-filter_hw_device", "gpu", "-f", "lavfi", "-i", "color=black:size=640x360"])
            .args(["-vf", &format!("format=bgra,hwupload,{}", d3d11_scale(320, 180)), "-frames:v", "1", "-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        util::log("info", &format!("recorder: this ffmpeg {} resize on the GPU (scale_d3d11)", if ok { "can" } else { "can't" }));
        ok
    })
}

/// ffmpeg's GPU scaler. It leaves its frames labelled as RGB, which looks washed out: they're BT.709.
fn d3d11_scale(w: u32, h: u32) -> String {
    format!("scale_d3d11=width={w}:height={h}:format=nv12,setparams=colorspace=bt709")
}

/// Whether this ffmpeg can feed this encoder from Windows Graphics Capture (`gfxcapture`, FFmpeg 8+), tested once.
fn gfx_capture(tools: &Tools, codec: &str) -> bool {
    static AMF: OnceLock<bool> = OnceLock::new();
    static NVENC: OnceLock<bool> = OnceLock::new();
    let nvenc = codec == "h264_nvenc";
    *(if nvenc { &NVENC } else { &AMF }).get_or_init(|| {
        let ok = tools
            .ffmpeg_cmd()
            .args(["-v", "error", "-f", "lavfi", "-i", "gfxcapture=monitor_idx=0:max_framerate=10:capture_cursor=0"])
            .args(["-vf", "hwdownload,format=bgra", "-c:v", codec, "-frames:v", "1", "-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        util::log("info", &format!("recorder capture: {}", if ok { "Windows Graphics Capture" } else if nvenc { "Desktop Duplication only" } else { "AMD (vsrc_amf)" }));
        ok
    })
}

/// The capture source (a lavfi graph) and the filter and encoder arguments that turn it into H.264 of `(w, h)`.
/// `scaled`: that size isn't the monitor's own. `gfx`: see [`windows_capture`].
pub(crate) fn video_pipeline(encoder: &str, gfx: bool, monitor: u32, fps: u32, (w, h): (u32, u32), scaled: bool) -> (String, Vec<String>) {
    let args = |a: &[&str]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    // Windows Graphics Capture, scaled by Windows on the GPU, then into the encoder through memory (~1% CPU).
    //
    // Windows hands over a new frame at most every 1/max_framerate s. At exactly the clip's rate, a frame that
    // comes a little early (as they do from a game with vsync off, or one keeping the GPU busy) is held back
    // until the next one, so v0.4.0's clips repeated up to a third of their frames and stuttered (frame_test).
    // So Windows may deliver up to 4× as often, and select keeps one frame for each of the clip's slots (the
    // first, rounded to the nearest slot as fps does) and drops the rest while they're still on the GPU.
    // fps fills the slots nothing came for only after hwdownload, with copies that share the frame before:
    // Windows sends no frames while the screen is still, and with fps before hwdownload every repeat became its
    // own 8 MB frame in memory, all at once when the screen changed again (12 GB after a couple of idle minutes,
    // 59 GB once), and ffmpeg never gave it back.
    let windows = || {
        let size = if scaled { format!(":width={w}:height={h}") } else { String::new() };
        let pick = format!("select='isnan(prev_selected_t)+gt(round(t*{fps}),round(prev_selected_t*{fps}))'");
        (
            format!("gfxcapture=monitor_idx={monitor}:max_framerate={}:capture_cursor=0:resize_mode=scale{size},settb=AVTB", fps * 4),
            format!("{pick},hwdownload,format=bgra,fps={fps}"),
        )
    };
    match encoder {
        // AMD's own capture (vsrc_amf) passes a full-screen game's RGBA frames on labelled as BGRA, so red and blue
        // swap and clips come out blue (seen with Rocket League), and AMF can't colour-convert textures it didn't
        // create (DirectX error 18), so they can't go to the encoder on the GPU.
        // From RGB, AMF encodes full-range BT.709 but doesn't say so in the stream, and a saved clip is a copy of
        // the stream, so players would take it as limited range (too dark, too contrasty): h264_metadata says so.
        "amf" if gfx => {
            let (src, vf) = windows();
            let mut rest = vec!["-vf".to_string(), format!("{vf},setparams=color_trc=bt709:colorspace=bt709")];
            rest.extend(args(&["-c:v", "h264_amf", "-quality", "balanced", "-rc", "vbr_peak"]));
            rest.extend(args(&["-bsf:v", "h264_metadata=video_full_range_flag=1:colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1"]));
            (src, rest)
        }
        // Older ffmpeg without gfxcapture.
        "amf" => {
            let mut rest = if scaled { vec!["-vf".into(), format!("vpp_amf=w={w}:h={h}:format=nv12")] } else { vec![] };
            rest.extend(args(&["-c:v", "h264_amf", "-quality", "balanced", "-rc", "vbr_peak"]));
            (format!("vsrc_amf=monitor_index={monitor}:framerate={fps},settb=AVTB"), rest)
        }
        // Desktop Duplication's frames go straight to the encoder. To resize without scale_d3d11, Windows does it. The
        // colours need no labels then: given RGB, ffmpeg labels what NVENC makes of it, as at the monitor's own size.
        "nvenc" => {
            let (src, vf) = if gfx {
                let (src, vf) = windows();
                (src, Some(vf))
            } else {
                (format!("ddagrab=output_idx={monitor}:framerate={fps}:draw_mouse=0,settb=AVTB"), scaled.then(|| d3d11_scale(w, h)))
            };
            let mut rest: Vec<String> = vf.map_or(vec![], |vf| vec!["-vf".into(), vf]);
            rest.extend(args(&["-c:v", "h264_nvenc", "-preset", "p4", "-tune", "ll", "-rc", "vbr"]));
            (src, rest)
        }
        _ => {
            let mut rest = vec!["-vf".into(), format!("hwdownload,format=bgra,scale={w}:{h},format=yuv420p")];
            rest.extend(args(&["-c:v", "libx264", "-preset", "veryfast"]));
            (format!("ddagrab=output_idx={monitor}:framerate={fps}:draw_mouse=0,settb=AVTB"), rest)
        }
    }
}

fn even(x: f64) -> u32 {
    ((x / 2.0).round() as u32).max(1) * 2
}

/// Output size: the monitor scaled so its short side is `res` (never upscaled); 0 = native.
pub fn output_dims(mon_w: u32, mon_h: u32, res: u32) -> (u32, u32) {
    let short = mon_w.min(mon_h);
    if res == 0 || res >= short {
        return (even(mon_w as f64), even(mon_h as f64));
    }
    if mon_w >= mon_h {
        (even(mon_w as f64 * res as f64 / mon_h as f64), res)
    } else {
        (res, even(mon_h as f64 * res as f64 / mon_w as f64))
    }
}

fn file_safe_game(game: &str) -> String {
    let s: String = game.chars().map(|c| if c.is_alphanumeric() || "()®™".contains(c) { c } else { '-' }).collect();
    let mut out = String::new();
    for c in s.chars() {
        if c == '-' && out.ends_with('-') {
            continue;
        }
        out.push(c);
    }
    let t = out.trim_matches('-').to_string();
    if t.is_empty() { "Clip".into() } else { t }
}

impl Recorder {
    pub fn new() -> Arc<Recorder> {
        Arc::new(Recorder {
            state: Mutex::new(("off".into(), None)),
            ring: Mutex::new(Ring::default()),
            session: Mutex::new(None),
            next_session: AtomicU64::new(1),
            cfg: Mutex::new(RecorderSettings::default()),
            dims: Mutex::new((0, 0, 0)),
            encoder_desc: Mutex::new(String::new()),
            mic_muted: Arc::new(AtomicBool::new(false)),
            markers: Mutex::new(Vec::new()),
            last_saved: Mutex::new(None),
            hotkeys: Mutex::new(Vec::new()),
            game: Mutex::new(None),
            saving: AtomicBool::new(false),
            started_at: Mutex::new(None),
            no_gpu_scale: AtomicBool::new(false),
            failures: AtomicU32::new(0),
            troubled: AtomicBool::new(false),
            gpu_reset: AtomicBool::new(false),
            last_reset: Mutex::new(None),
            video_gone: AtomicBool::new(false),
            own: AtomicBool::new(false),
            own_worked: AtomicBool::new(false),
            own_failed: Mutex::new(None),
            notice: Mutex::new(None),
        })
    }

    fn set_notice(&self, kind: &str, title: &str, line: &str) {
        *self.notice.lock().unwrap() = Some((kind.into(), title.into(), line.into()));
    }

    /// The latest thing worth a corner pop-up, once.
    pub fn take_notice(&self) -> Option<(String, String, String)> {
        self.notice.lock().unwrap().take()
    }

    /// Someone asked for the recorder (turned it on, or Try again): it gets the full set of retries again.
    pub fn reset_failures(&self) {
        self.failures.store(0, Ordering::SeqCst);
    }

    /// The graphics driver was reset: the capture is dead even if ffmpeg hasn't noticed. Stop ffmpeg, so the usual
    /// restart (see `start`) takes over. Returns false when there's no recorder running to restart.
    pub fn on_gpu_reset(&self) -> bool {
        let before = self.last_reset.lock().unwrap().replace((Instant::now(), false));
        if before.is_some_and(|(at, own)| own && at.elapsed() < SAME_RESET) {
            return true;
        }
        self.kill_ffmpeg(&self.gpu_reset)
    }

    /// Stop the running ffmpeg, saying why in `reason` first, so the usual restart (see `start`) takes over. False
    /// when there's none running (already gone: it's waiting to retry).
    fn kill_ffmpeg(&self, reason: &AtomicBool) -> bool {
        let mut sess = self.session.lock().unwrap();
        let Some(child) = sess.as_mut().and_then(|s| s.child.as_mut()) else { return false };
        if !matches!(child.try_wait(), Ok(None)) {
            return false;
        }
        reason.store(true, Ordering::SeqCst);
        let _ = child.kill();
        true
    }

    /// Give Backtrack's own recorder a fresh chance: it was turned off or on.
    pub fn retry_own(&self) {
        self.own_worked.store(false, Ordering::SeqCst);
        *self.own_failed.lock().unwrap() = None;
    }

    pub fn state(&self) -> String {
        self.state.lock().unwrap().0.clone()
    }

    fn set_state(&self, s: &str, err: Option<String>) {
        *self.state.lock().unwrap() = (s.to_string(), err);
    }

    pub fn fail(&self, msg: &str) {
        self.set_state("error", Some(msg.to_string()));
    }

    pub fn is_running(&self) -> bool {
        matches!(self.state().as_str(), "on" | "starting")
    }

    /// Start (or restart) the buffer. `mon` is the capture monitor's native size.
    pub fn start(self: &Arc<Self>, tools: &Tools, cfg: &RecorderSettings, mon: (u32, u32), on_change: Arc<dyn Fn() + Send + Sync>) -> Result<(), String> {
        self.halt();
        // The last ffmpeg may have been stopped for its video after someone else had stopped it: not this one's.
        self.video_gone.store(false, Ordering::SeqCst);
        self.set_state("starting", None);
        *self.cfg.lock().unwrap() = cfg.clone();
        on_change();

        // The CPU encoder is ffmpeg's.
        let own = cfg.own_recorder && cfg.encoder != "x264" && self.own_failed.lock().unwrap().is_none();
        self.own.store(own, Ordering::SeqCst);
        let encoder = if own {
            "own".to_string()
        } else if cfg.encoder == "auto" {
            detect_encoder(tools)
        } else {
            cfg.encoder.clone()
        };
        let native = (even(mon.0.max(2) as f64), even(mon.1.max(2) as f64));
        let (mut w, mut h) = output_dims(mon.0.max(2), mon.1.max(2), cfg.resolution);
        let fps = cfg.fps;
        // Once the GPU scaler has refused a game's frames, record at the monitor's own size (see the restart below).
        if !own && encoder != "x264" && self.no_gpu_scale.load(Ordering::SeqCst) {
            (w, h) = native;
        }
        *self.dims.lock().unwrap() = (w, h, fps);
        let gpu = crate::winutil::gpu_name();
        *self.encoder_desc.lock().unwrap() = match encoder.as_str() {
            "amf" => format!("AMD AMF · {}", if gpu.is_empty() { "GPU".into() } else { gpu }),
            "nvenc" => format!("NVIDIA NVENC · {}", if gpu.is_empty() { "GPU".into() } else { gpu }),
            // Says so itself, once it has picked one (below).
            "own" => "Backtrack's own recorder".into(),
            _ => "CPU (x264)".into(),
        };

        {
            let mut ring = self.ring.lock().unwrap();
            *ring = Ring::default();
            ring.keep_ms = cfg.buffer_secs as u64 * 1000 + 1500;
        }

        let id = self.next_session.fetch_add(1, Ordering::SeqCst);
        let audio = Audio::new(
            AudioConfig { chat_app: cfg.chat_app.clone(), mic_device: cfg.mic_device.clone(), mic_enabled: cfg.mic_enabled },
            self.mic_muted.clone(),
            id,
        );
        // One clock for every track: the wall clock (see audio::frames_due).
        let t0 = SystemTime::now();
        let t0_wall = t0.duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        audio.start(t0)?;

        // ---- ffmpeg command
        let b = cfg.bitrate_mbps;
        let mut args: Vec<String> = Vec::new();
        let s = |x: &str| x.to_string();
        args.extend(["-v", "error", "-nostats"].map(s));
        for name in &audio.pipe_names {
            args.extend(["-f", "f32le", "-ar"].map(s));
            args.push(RATE.to_string());
            args.extend(["-ac", "2", "-probesize", "32", "-analyzeduration", "0", "-thread_queue_size", "4096", "-i"].map(s));
            args.push(name.clone());
        }
        // Video gets wall-clock timestamps on the same timeline and clock as the audio (audio sample 0 = t0).
        args.extend(["-thread_queue_size", "64", "-use_wallclock_as_timestamps", "1", "-itsoffset"].map(s));
        args.push(format!("-{t0_wall:.6}"));
        args.extend(["-f", "lavfi", "-i"].map(s));
        let scaled = !own && (w, h) != native;
        let gfx = !own && windows_capture(tools, &encoder, scaled);
        let (src, rest) = video_pipeline(&encoder, gfx, cfg.monitor, fps, (w, h), scaled);
        args.push(src);
        args.extend(["-map", "3:v:0"].map(s));
        args.extend(rest);
        args.extend(["-b:v".into(), format!("{b}M"), "-maxrate".into(), format!("{}M", b * 3 / 2), "-bufsize".into(), format!("{}M", b * 2)]);
        args.extend(["-g".into(), fps.to_string(), "-bf".into(), "0".into()]);
        args.extend(["-fps_mode", "cfr", "-r"].map(s));
        args.push(fps.to_string());
        args.extend(["-map", "0:a:0", "-map", "1:a:0", "-map", "2:a:0", "-c:a", "aac", "-b:a", "192k"].map(s));
        args.extend(["-copyts", "-f", "mpegts", "pipe:1"].map(s));

        util::log("info", &format!("recorder: {} {}x{}@{} {}Mbps monitor {}", encoder, w, h, fps, b, cfg.monitor));
        let who = if own { "Backtrack's recorder" } else { "ffmpeg" };
        let monitor = crate::rec_app::device_at(&crate::winutil::monitor_layout(), cfg.monitor).unwrap_or_default();
        let mut cmd = if own {
            crate::capture::command(&crate::capture::Job {
                monitor: monitor.clone(),
                width: w,
                height: h,
                fps,
                bitrate_mbps: b,
                encoder: cfg.encoder.clone(),
                t0,
                audio: audio.pipe_names.clone(),
            })
        } else {
            let mut c = tools.recorder_cmd();
            c.args(&args);
            c
        };
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                audio.shutdown();
                format!("Couldn't start {who}: {e}")
            })?;
        let cap = crate::winutil::MemoryCap::new(&child, FFMPEG_MEMORY_CAP)
            .map_err(|e| util::log("warn", &format!("recorder: no memory limit for {who}: {e}")))
            .ok();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let stopping = Arc::new(AtomicBool::new(false));
        let err_tail = Arc::new(Mutex::new(String::new()));
        let tail2 = err_tail.clone();
        *self.session.lock().unwrap() =
            Some(Session { id, child: Some(child), who, audio: audio.clone(), stopping: stopping.clone(), err_tail: err_tail.clone(), cap });
        *self.started_at.lock().unwrap() = Some(Instant::now());

        let me = self.clone();
        let errors = std::thread::spawn(move || {
            let mut stderr = std::io::BufReader::new(stderr);
            let mut line = Vec::new();
            while stderr.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                let text = String::from_utf8_lossy(&line).into_owned();
                line.clear();
                // Our own recorder says what it's recording with; everything else is an error.
                if let Some(with) = text.strip_prefix(crate::capture::READY) {
                    util::log("info", &format!("recorder: {who} is running ({})", with.trim()));
                    if me.session.lock().unwrap().as_ref().is_some_and(|s| s.id == id) {
                        *me.encoder_desc.lock().unwrap() = with.trim().to_string();
                    }
                    continue;
                }
                let mut t = tail2.lock().unwrap();
                t.push_str(&text);
                if t.len() > 4000 {
                    let cut = (t.len() - 2000..).find(|i| t.is_char_boundary(*i)).unwrap_or(0);
                    t.drain(..cut);
                }
            }
        });

        let me = self.clone();
        let tools2 = tools.clone();
        let cfg2 = cfg.clone();
        std::thread::Builder::new()
            .name("ts-reader".into())
            .spawn(move || {
                me.read_stream(stdout, &on_change);
                // ffmpeg ended. Its last words may still be on their way.
                let _ = errors.join();
                audio.shutdown();
                if stopping.load(Ordering::SeqCst) {
                    return;
                }
                let mut gpu_reset = me.gpu_reset.swap(false, Ordering::SeqCst);
                let video_gone = me.video_gone.swap(false, Ordering::SeqCst);
                // Taken, so the restart's halt doesn't log it a second time.
                let tail = std::mem::take(&mut *err_tail.lock().unwrap());
                if own && tail.contains(crate::capture::DRIVER_RESET) {
                    gpu_reset = true;
                    *me.last_reset.lock().unwrap() = Some((Instant::now(), true));
                }
                let last = tail.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or(&format!("{who} stopped")).to_string();
                let peak = me.session.lock().unwrap().as_ref().and_then(|s| s.cap.as_ref()).map(|c| c.peak_mb()).unwrap_or(0);
                if tail.contains("Cannot allocate memory") {
                    util::log("error", &format!("recorder: {who} reached its memory limit ({peak} MB), restarting{}", said(&tail)));
                } else if video_gone {
                    util::log("warn", &format!("recorder: the video stopped but the audio carried on (its monitor switched off or unplugged?), restarting{}", said(&tail)));
                } else {
                    let why = if gpu_reset { " (graphics driver reset)" } else { "" };
                    util::log("error", &format!("recorder stopped unexpectedly{why} ({who} peaked at {peak} MB){}", said(&tail)));
                }
                let current = |me: &Recorder| me.session.lock().unwrap().as_ref().map(|s| s.id) == Some(id);
                if !current(&me) {
                    return; // turned off or started again meanwhile
                }
                // Some full-screen games switch the frames they hand the display to a format the GPU scaler refuses
                // mid-recording (AMD vpp_amf: "SubmitInput() failed with error 4", seen with Rocket League). The
                // encoder itself takes them, so carry on at the monitor's own size, straight away.
                // NVENC has another way to resize, so it tries that first.
                let scaler_failed = scaled && (tail.contains("vpp_amf") || tail.contains("scale_d3d11"));
                // One that had been running a while was working (a display mode change, say, stops it): restarts
                // count afresh.
                if me.started_at.lock().unwrap().is_some_and(|t| t.elapsed().as_secs() >= RAN_FINE_SECS) {
                    me.failures.store(0, Ordering::SeqCst);
                }
                let own_broken = own && {
                    let there = crate::winutil::monitor_layout().iter().any(|m| m.device == monitor);
                    let driver = me.last_reset.lock().unwrap().is_some_and(|(at, _)| at.elapsed() < DRIVER_SETTLING);
                    give_up_on_own(me.own_worked.load(Ordering::SeqCst), me.failures.load(Ordering::SeqCst), driver, &tail, there)
                };
                let delay = if own_broken {
                    util::log("warn", "recorder: Backtrack's own recorder doesn't work here, using ffmpeg until Backtrack restarts");
                    *me.own_failed.lock().unwrap() = Some(last.clone());
                    me.failures.store(0, Ordering::SeqCst);
                    me.set_notice("warn", "Recording with FFmpeg", "Backtrack's own recorder didn't work · see Settings > Experimental");
                    Some(std::time::Duration::ZERO)
                } else if scaler_failed && tail.contains("scale_d3d11") && gfx_capture(&tools2, "h264_nvenc") {
                    *D3D11_SCALES.lock().unwrap() = Some(false);
                    util::log("warn", "recorder: scale_d3d11 failed, resizing through Windows Graphics Capture until Backtrack restarts");
                    Some(std::time::Duration::ZERO)
                } else if scaler_failed {
                    me.no_gpu_scale.store(true, Ordering::SeqCst);
                    util::log("warn", "recorder: the GPU scaler refused the game's frames, recording at the monitor's own size until Backtrack restarts");
                    Some(std::time::Duration::ZERO)
                } else {
                    // Restarts that don't last count up, with longer and longer waits (a crashed graphics driver
                    // takes a while to come back), and then give up.
                    let failures = me.failures.fetch_add(1, Ordering::SeqCst);
                    // Say so when it's worth knowing about (someone may be mid-game): the driver crashed, or a
                    // restart didn't hold. One quick restart after a hiccup stays quiet, as it always has.
                    if (gpu_reset || failures >= 1) && !me.troubled.swap(true, Ordering::SeqCst) {
                        me.set_notice("warn", if gpu_reset { "Graphics driver reset" } else { "Recording stopped" }, "Restarting the replay buffer…");
                    }
                    retry_delay(failures)
                };
                let Some(delay) = delay else {
                    util::log("error", "recorder: still failing after every restart, giving up");
                    me.set_state("error", Some(format!("Recording stopped: {last}")));
                    me.set_notice("err", "Replay buffer stopped", "Backtrack couldn't restart it · open Backtrack to try again");
                    me.troubled.store(true, Ordering::SeqCst);
                    on_change();
                    return;
                };
                util::log("info", &format!("restarting recorder in {} s", delay.as_secs()));
                let reason = if gpu_reset { "Graphics driver reset" } else { "Recording stopped" };
                me.set_state("starting", Some(format!("{reason} · restarting")));
                on_change();
                std::thread::sleep(delay);
                if !current(&me) {
                    return;
                }
                if let Err(e) = me.start(&tools2, &cfg2, mon, on_change.clone()) {
                    me.set_state("error", Some(e));
                    on_change();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn read_stream(&self, mut out: std::process::ChildStdout, on_change: &Arc<dyn Fn() + Send + Sync>) {
        let mut buf = vec![0u8; TS * 1024];
        let mut carry: Vec<u8> = Vec::with_capacity(TS * 1100);
        let mut announced = false;
        let mut stopped = false;
        loop {
            let n = match out.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            carry.extend_from_slice(&buf[..n]);
            let now = util::now_ms();
            let mut i = 0;
            let mut ring = self.ring.lock().unwrap();
            while i + TS <= carry.len() {
                if carry[i] != 0x47 {
                    i += 1; // lost sync; skip until the next sync byte
                    continue;
                }
                ring.push_packet(&carry[i..i + TS], now);
                i += TS;
            }
            let has_chunk = !ring.chunks.is_empty();
            let lag = ring.video_lag_secs();
            drop(ring);
            carry.drain(..i);
            // The capture ended but ffmpeg carries on with the audio alone, and would for hours: restart it (the
            // reader thread in `start` does, once ffmpeg is gone).
            if lag > VIDEO_GONE_SECS && !stopped {
                stopped = self.kill_ffmpeg(&self.video_gone);
            }
            if has_chunk && !announced {
                announced = true;
                if self.own.load(Ordering::SeqCst) {
                    self.own_worked.store(true, Ordering::SeqCst);
                }
                self.set_state("on", None);
                util::log("info", "replay buffer running");
                if self.troubled.swap(false, Ordering::SeqCst) {
                    self.set_notice("ok", "Replay buffer back on", "Recording again");
                }
                on_change();
            }
        }
    }

    /// Stop recording because someone asked (turned off, quitting, restarting Backtrack): nothing more to report.
    pub fn stop(&self) {
        self.troubled.store(false, Ordering::SeqCst);
        self.failures.store(0, Ordering::SeqCst);
        self.gpu_reset.store(false, Ordering::SeqCst);
        self.video_gone.store(false, Ordering::SeqCst);
        *self.notice.lock().unwrap() = None;
        self.halt();
    }

    /// Stop ffmpeg and the audio, and empty the buffer (also before every start).
    fn halt(&self) {
        let sess = self.session.lock().unwrap().take();
        if let Some(mut s) = sess {
            s.stopping.store(true, Ordering::SeqCst);
            if let Some(mut c) = s.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            s.audio.shutdown();
            // Stopped on purpose, but ffmpeg may have been in trouble already (it prints only errors): keep a trace.
            let tail = s.err_tail.lock().unwrap().clone();
            let peak = s.cap.as_ref().map(|c| c.peak_mb()).unwrap_or(0);
            if !tail.trim().is_empty() {
                util::log("warn", &format!("recorder stopped ({} peaked at {peak} MB); it had said{}", s.who, said(&tail)));
            } else {
                util::log("info", &format!("recorder stopped ({} peaked at {peak} MB)", s.who));
            }
        }
        let mut ring = self.ring.lock().unwrap();
        *ring = Ring::default();
        drop(ring);
        self.set_state("off", None);
    }

    pub fn add_marker(&self) {
        let mut m = self.markers.lock().unwrap();
        m.push(util::now_ms());
        let len = m.len();
        if len > 100 {
            m.drain(..len - 100);
        }
    }

    pub fn status(&self) -> RecorderStatus {
        let (state, error) = self.state.lock().unwrap().clone();
        let cfg = self.cfg.lock().unwrap().clone();
        let (filled, mem) = {
            let r = self.ring.lock().unwrap();
            (r.filled_secs().min(cfg.buffer_secs as f64), (r.bytes + r.cur.len()) as f64 / 1e6)
        };
        let (w, h, fps) = *self.dims.lock().unwrap();
        let own_recorder = self.own.load(Ordering::SeqCst) && state != "off";
        let tracks = match self.session.lock().unwrap().as_ref() {
            Some(s) => s
                .audio
                .tracks
                .iter()
                .map(|t| TrackStatus { name: t.name.into(), source: t.source.lock().unwrap().clone(), level: t.level(), active: t.active.load(Ordering::Relaxed) })
                .collect(),
            None => vec![],
        };
        RecorderStatus {
            state,
            error,
            buffer_secs: cfg.buffer_secs,
            filled_secs: (filled * 10.0).round() / 10.0,
            memory_mb: mem.round(),
            encoder: self.encoder_desc.lock().unwrap().clone(),
            width: w,
            height: h,
            fps,
            full_size: cfg.resolution != 0 && cfg.resolution < w.min(h),
            own_recorder,
            own_recorder_error: self.own_failed.lock().unwrap().clone(),
            game: self.game.lock().unwrap().clone(),
            mic_muted: self.mic_muted.load(Ordering::Relaxed),
            tracks,
            hotkeys: self.hotkeys.lock().unwrap().clone(),
            last_saved: self.last_saved.lock().unwrap().clone(),
        }
    }

    /// Save the last `secs` seconds (keyframe-aligned) as an .mp4 in `out_dir`, named after `game`.
    pub fn save(&self, tools: &Tools, secs: f64, game: &str, out_dir: &Path) -> Result<Saved, String> {
        match self.state().as_str() {
            "on" => {}
            "starting" => return Err("The replay buffer is still starting.".into()),
            _ => return Err("The replay buffer isn't running.".into()),
        }
        if self.saving.swap(true, Ordering::SeqCst) {
            return Err("Already saving a clip.".into());
        }
        let result = self.save_inner(tools, secs, game, out_dir);
        self.saving.store(false, Ordering::SeqCst);
        if let Ok(s) = &result {
            *self.last_saved.lock().unwrap() = Some(s.clone());
        }
        result
    }

    fn save_inner(&self, tools: &Tools, secs: f64, game: &str, out_dir: &Path) -> Result<Saved, String> {
        let now = util::now_ms();
        let (parts, first_wall, pat, pmt) = {
            let ring = self.ring.lock().unwrap();
            let Some((parts, first_wall)) = ring.parts_from(now.saturating_sub((secs * 1000.0) as u64)) else {
                return Err("Nothing buffered yet; try again in a second.".into());
            };
            (parts, first_wall, ring.pat.clone(), ring.pmt.clone())
        };
        let (Some(pat), Some(pmt)) = (pat, pmt) else { return Err("The stream isn't ready yet.".into()) };
        let duration = now.saturating_sub(first_wall) as f64 / 1000.0;
        let markers: Vec<f64> = self
            .markers
            .lock()
            .unwrap()
            .iter()
            .filter(|m| **m >= first_wall && **m <= now)
            .map(|m| ((*m - first_wall) as f64 / 1000.0 * 100.0).round() / 100.0)
            .collect();

        std::fs::create_dir_all(out_dir).map_err(|e| format!("Couldn't create the clips folder: {e}"))?;
        let stem = format!("{}__{}", file_safe_game(game), crate::winutil::local_stamp());
        let out = util::unique_path(out_dir, &stem, "mp4");
        let part = out.with_extension("part.mp4");
        let meta = serde_json::json!({ "game": game, "markers": markers, "recordedAt": first_wall, "app": "Backtrack" }).to_string();

        let mut child = tools
            .ffmpeg_cmd()
            .args(["-v", "error", "-y", "-f", "mpegts", "-i", "pipe:0", "-map", "0:v:0", "-map", "0:a?", "-c", "copy"])
            .args(["-avoid_negative_ts", "make_zero"])
            .args(["-metadata:s:v:0", "handler_name=VideoHandler"])
            .args(["-metadata:s:a:0", "handler_name=Game", "-metadata:s:a:1", "handler_name=Chat", "-metadata:s:a:2", "handler_name=Mic"])
            .arg("-metadata")
            .arg(format!("BACKTRACK_META={meta}"))
            .args(["-movflags", "+faststart+use_metadata_tags"])
            .arg(&part)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut stdin = child.stdin.take().unwrap();
        let writer = std::thread::spawn(move || -> std::io::Result<()> {
            stdin.write_all(&pat)?;
            stdin.write_all(&pmt)?;
            for p in parts {
                stdin.write_all(&p)?;
            }
            Ok(())
        });
        let w = writer.join();
        let output = child.wait_with_output().map_err(|e| e.to_string())?;
        if !output.status.success() || !matches!(w, Ok(Ok(()))) {
            let _ = std::fs::remove_file(&part);
            let err = String::from_utf8_lossy(&output.stderr);
            util::log("error", &format!("saving clip failed: {err}"));
            return Err(format!("Couldn't save the clip: {}", err.lines().last().unwrap_or("ffmpeg failed")));
        }
        finish_clip(&part, &out, 20, Duration::from_millis(200))?;
        util::log("info", &format!("saved replay {} ({duration:.1}s, game {game})", out.display()));
        Ok(Saved { path: out.to_string_lossy().into_owned(), game: game.to_string(), duration, at: now })
    }
}

/// Give a saved clip its name: `name.part.mp4` → `name.mp4`. Windows refuses the rename while another program has
/// the new file open (an antivirus or the search indexer looking at it, "being used by another process"), so it's
/// tried `tries` times, `pause` apart, and then the clip is copied to its name instead. If even that fails, the
/// clip stays as `name.part.mp4` and gets its name the next time Backtrack starts (recover_unfinished).
fn finish_clip(part: &Path, out: &Path, tries: u32, pause: Duration) -> Result<(), String> {
    let mut last = None;
    for i in 0..tries.max(1) {
        match std::fs::rename(part, out) {
            Ok(()) => {
                if i > 0 {
                    util::log("info", &format!("renaming the new clip worked on try {}", i + 1));
                }
                return Ok(());
            }
            Err(e) => last = Some(e),
        }
        std::thread::sleep(pause);
    }
    let e = last.map(|e| e.to_string()).unwrap_or_default();
    util::log("warn", &format!("couldn't rename {} ({e}), copying it instead", part.display()));
    match std::fs::copy(part, out) {
        Ok(_) => {
            // If the other program still has it open, the leftover goes at the next start (recover_unfinished).
            let _ = std::fs::remove_file(part);
            Ok(())
        }
        Err(e2) => {
            let _ = std::fs::remove_file(out);
            util::log("error", &format!("couldn't copy {} either: {e2}", part.display()));
            Err("Another program kept the new clip busy, so it couldn't be finished. It will appear in your library \
                 the next time Backtrack starts."
                .into())
        }
    }
}

/// Clips a save didn't finish naming (`name.part.mp4`, from a rename that failed, also in versions before 0.4.9,
/// which lost them) get their names. The clip in such a file is whole: ffmpeg had finished writing it. Run at
/// startup before the library looks, for files over two minutes old (nothing is being saved then). A leftover whose
/// clip was copied to its name already (finish_clip) is deleted instead.
pub fn recover_unfinished(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let part = e.path();
        let is_mp4 = part.extension().map_or(false, |x| x.eq_ignore_ascii_case("mp4"));
        if !is_mp4 || !util::is_partial(&part) {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let age = meta.modified().ok().and_then(|m| m.elapsed().ok()).unwrap_or_default();
        if age < Duration::from_secs(120) {
            continue;
        }
        // "name.part.mp4" → "name"
        let Some(base) = part.file_stem().and_then(|s| Path::new(s).file_stem()).map(|s| s.to_string_lossy().into_owned())
        else {
            continue;
        };
        let named = dir.join(format!("{base}.mp4"));
        if std::fs::metadata(&named).map_or(false, |m| m.len() == meta.len()) {
            let _ = std::fs::remove_file(&part);
            util::log("info", &format!("deleted {}: its clip was already saved", part.display()));
            continue;
        }
        let to = util::unique_path(dir, &base, "mp4");
        match std::fs::rename(&part, &to) {
            Ok(()) => util::log("info", &format!("recovered an unfinished save: {}", to.display())),
            Err(e) => util::log("warn", &format!("couldn't recover {}: {e}", part.display())),
        }
    }
}

#[cfg(test)]
mod colour_test;
#[cfg(test)]
mod frame_test;

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp folder with a saved-but-unnamed clip in it.
    fn save_dir(name: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("backtrack-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("FC__2026-11-27__02-06-25.part.mp4");
        std::fs::write(&part, vec![7u8; 100_000]).unwrap();
        let out = dir.join("FC__2026-11-27__02-06-25.mp4");
        (dir, part, out)
    }

    /// Open `p` the way ffprobe or a virus scanner does: others may read it, but not rename or delete it.
    fn hold(p: &Path, share: u32) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().read(true).share_mode(share).open(p).unwrap()
    }

    /// Clips lost in v0.4.8: the library had the new clip open as it was renamed, and the save failed with
    /// "being used by another process". Now the rename is tried again for a while.
    #[test]
    fn a_clip_held_open_for_a_moment_still_gets_its_name() {
        let (dir, part, out) = save_dir("finish-retry");
        let f = hold(&part, 1);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(f);
        });
        assert!(finish_clip(&part, &out, 40, Duration::from_millis(50)).is_ok());
        t.join().unwrap();
        assert!(out.is_file() && !part.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Held for longer: the clip is copied to its name, and the leftover goes at the next start.
    #[test]
    fn a_clip_held_open_for_long_is_copied_then_its_leftover_deleted() {
        let (dir, part, out) = save_dir("finish-copy");
        let f = hold(&part, 1);
        assert!(finish_clip(&part, &out, 3, Duration::from_millis(10)).is_ok());
        assert_eq!(std::fs::read(&out).unwrap().len(), 100_000);
        assert!(part.exists(), "still held, so it couldn't be deleted yet");
        drop(f);
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&part).unwrap().set_modified(hour_ago).unwrap();
        recover_unfinished(&dir);
        assert!(!part.exists(), "a copy of a clip that's already saved is deleted");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Held so it can't even be read: the save says so in plain words, and the clip waits for the next start.
    #[test]
    fn a_clip_that_cant_be_finished_says_so_and_waits() {
        let (dir, part, out) = save_dir("finish-fail");
        let f = hold(&part, 0);
        let err = finish_clip(&part, &out, 2, Duration::from_millis(10)).unwrap_err();
        drop(f);
        assert!(err.contains("next time Backtrack starts") && !err.contains("os error"), "{err}");
        assert!(part.exists() && !out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// At startup, clips a save didn't name (also from versions before 0.4.9) get their names. One that's still
    /// fresh, or any other file, is left alone; a name already taken gets " (2)".
    #[test]
    fn unfinished_saves_are_recovered_at_startup() {
        let (dir, part, out) = save_dir("recover");
        let old = SystemTime::now() - Duration::from_secs(3600);
        let age = |p: &Path| std::fs::File::options().write(true).open(p).unwrap().set_modified(old).unwrap();
        age(&part);
        let taken = dir.join("FC__2026-11-27__02-33-51.part.mp4");
        std::fs::write(&taken, b"a different clip").unwrap();
        age(&taken);
        std::fs::write(dir.join("FC__2026-11-27__02-33-51.mp4"), b"already here").unwrap();
        let fresh = dir.join("FC__2026-11-27__02-40-00.part.mp4");
        std::fs::write(&fresh, b"being saved").unwrap();
        let export = dir.join("clip_discord.part.mov");
        std::fs::write(&export, b"not a saved clip").unwrap();
        age(&export);

        recover_unfinished(&dir);
        let mut names: Vec<String> =
            std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.file_name().is_some());
        assert_eq!(
            names,
            vec![
                "FC__2026-11-27__02-06-25.mp4",
                "FC__2026-11-27__02-33-51 (2).mp4",
                "FC__2026-11-27__02-33-51.mp4",
                "FC__2026-11-27__02-40-00.part.mp4",
                "clip_discord.part.mov",
            ]
        );
    }
    #[test]
    fn dims() {
        assert_eq!(output_dims(2560, 1440, 1080), (1920, 1080));
        assert_eq!(output_dims(2560, 1440, 0), (2560, 1440));
        assert_eq!(output_dims(2560, 1440, 1440), (2560, 1440));
        assert_eq!(output_dims(1440, 2560, 1080), (1080, 1920));
        assert_eq!(output_dims(1920, 1080, 1440), (1920, 1080));
    }
    #[test]
    fn names() {
        assert_eq!(file_safe_game("Rocket League"), "Rocket-League");
        assert_eq!(file_safe_game("Call of Duty: Modern Warfare 2 (2009)"), "Call-of-Duty-Modern-Warfare-2-(2009)");
        assert_eq!(file_safe_game("HELLDIVERS™ 2"), "HELLDIVERS™-2");
    }

    /// The `-vf` filter chain in the encoder arguments.
    fn filters(rest: &[String]) -> Option<&str> {
        rest.windows(2).find(|w| w[0] == "-vf").map(|w| w[1].as_str())
    }

    /// Windows Graphics Capture may deliver frames at 4× the clip's rate (at exactly the rate it held back frames that
    /// came a little early, and v0.4.0's clips stuttered), so the clip's frames are picked first, while they're still
    /// on the GPU: after hwdownload, every extra frame would be copied to memory too (8 MB each at 1080p). But the
    /// repeats that fill a still screen are made only after hwdownload, where they share one frame: made before it,
    /// each was its own 8 MB in memory (12 GB after a couple of idle minutes). Scaling stays on the GPU (gfxcapture's
    /// resize_mode), never a CPU scale filter. The frame tests check the smoothness on real hardware.
    #[test]
    fn gfx_capture_takes_4x_frames_and_keeps_the_clips_before_leaving_the_gpu() {
        for (fps, scaled) in [(60, true), (60, false), (30, true), (120, false)] {
            let (src, rest) = video_pipeline("amf", true, 1, fps, (1920, 1080), scaled);
            assert!(src.starts_with("gfxcapture=monitor_idx=1:"), "{src}");
            assert!(src.contains(&format!(":max_framerate={}:", fps * 4)), "4× the clip's rate: {src}");
            assert_eq!(src.contains("resize_mode=scale:width=1920:height=1080"), scaled, "scaled by Windows on the GPU: {src}");
            let vf = filters(&rest).expect("a filter chain");
            let (gpu, memory) = vf.split_once("hwdownload,").expect("hwdownload");
            assert!(gpu.starts_with("select=") && gpu.contains(&format!("round(t*{fps})")), "one frame a slot picked on the GPU: {vf}");
            assert!(!gpu.contains("fps="), "no repeats made before hwdownload (each would be its own frame in memory): {vf}");
            assert!(memory.contains(&format!("fps={fps},")), "the slots of a still screen filled after hwdownload: {vf}");
            assert!(!vf.contains("scale="), "no CPU scaling: {vf}");
        }
    }

    /// A still screen (Windows sends no frames) must not fill memory when it moves again: 20 s of nothing, then motion,
    /// at 240 fps through the recorder's own filters (after hwupload: gfxcapture's frames are on the GPU too), with a
    /// 1 GB memory cap like the recorder's. Up to v0.5.3 (fps before hwdownload) this needed ~10 GB and the cap stops
    /// it, which also shows the cap works. Skipped without ffmpeg or a Direct3D 11 device.
    #[test]
    fn a_still_screen_doesnt_fill_memory() {
        let Some(tools) = crate::ffmpeg::locate() else {
            eprintln!("no ffmpeg here: skipped");
            return;
        };
        let run = |vf: &str| {
            let mut child = tools
                .ffmpeg_cmd()
                .args(["-v", "error", "-init_hw_device", "d3d11va=dx", "-filter_hw_device", "dx", "-f", "lavfi", "-i"])
                .arg("testsrc2=s=1920x1080:r=240:d=3,format=bgra,setpts='PTS+if(gte(T,1),20/TB,0)'")
                .arg("-vf")
                .arg(format!("hwupload,{vf}"))
                .args(["-c:v", "rawvideo", "-f", "null", "-"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let cap = crate::winutil::MemoryCap::new(&child, 1 << 30).unwrap();
            let mut err = String::new();
            let _ = child.stderr.take().unwrap().read_to_string(&mut err);
            let ok = child.wait().unwrap().success();
            (ok, err, cap.peak_mb())
        };
        let (_, rest) = video_pipeline("amf", true, 0, 60, (1920, 1080), false);
        let (ok, err, peak) = run(filters(&rest).unwrap());
        if !ok && !err.contains("Cannot allocate memory") && (err.contains("Device creation failed") || err.contains("D3D11")) {
            eprintln!("no Direct3D 11 device here: skipped ({})", err.trim());
            return;
        }
        assert!(ok, "the recorder's filters failed after a still screen (peaked at {peak} MB): {err}");
        assert!(peak < 700, "the recorder's filters peaked at {peak} MB after a still screen");
        let (old_ok, old_err, old_peak) = run("fps=60,hwdownload,format=bgra,setparams=color_trc=bt709:colorspace=bt709");
        assert!(!old_ok && old_err.contains("Cannot allocate memory"), "v0.5.3's filters should hit the 1 GB cap (peaked at {old_peak} MB): {old_err}");
    }

    /// Each chunk keeps only the memory it uses: a keyframe chunk is given 4 MiB up front, and after a still screen a
    /// burst of tiny chunks once held 1 GB for 12 MB of video.
    #[test]
    fn the_ring_keeps_no_room_it_doesnt_use() {
        let wall0 = 9_000_000;
        let mut ring = Ring { keep_ms: 61_500, ..Ring::default() };
        record(&mut ring, 0, 60, wall0);
        // A burst like the one after a still screen: a keyframe every frame for 4 s.
        for f in 0..240u64 {
            ring.push_packet(&pes(VIDEO_PID, 0xE0, (3600 + f) * 1500, true), wall0 + 60_000 + f * 1000 / 60);
        }
        let held: usize = ring.chunks.iter().map(|c| c.data.capacity()).sum();
        assert!(ring.chunks.len() > 200, "{} chunks", ring.chunks.len());
        assert!(held as f64 <= ring.bytes as f64 * 1.05, "{held} bytes held for {} bytes of chunks", ring.bytes);
    }

    /// NVENC's capture and scaler stay on the GPU, while ffmpeg's scaler works; nothing is copied to memory.
    #[test]
    fn nvenc_keeps_frames_on_the_gpu() {
        for scaled in [true, false] {
            let (src, rest) = video_pipeline("nvenc", false, 0, 60, (1920, 1080), scaled);
            assert!(src.starts_with("ddagrab=") && src.contains(":framerate=60:"), "{src}");
            match filters(&rest) {
                Some(vf) => {
                    assert!(scaled && vf.starts_with("scale_d3d11=") && !vf.contains("hwdownload"), "{vf}");
                    assert!(vf.ends_with("setparams=colorspace=bt709"), "or clips look washed out: {vf}");
                }
                None => assert!(!scaled),
            }
        }
    }

    /// Without ffmpeg's scaler, NVENC gets the frames AMD does: resized by Windows, with a still screen's repeats made in
    /// memory. No colour labels: they'd be the wrong ones for what NVENC makes of RGB.
    #[test]
    fn nvenc_resizes_through_windows_when_ffmpegs_scaler_is_broken() {
        let (src, rest) = video_pipeline("nvenc", true, 1, 60, (1920, 1080), true);
        let (amd_src, amd_rest) = video_pipeline("amf", true, 1, 60, (1920, 1080), true);
        assert_eq!(src, amd_src);
        let (vf, amd_vf) = (filters(&rest).unwrap(), filters(&amd_rest).unwrap());
        assert_eq!(amd_vf.strip_prefix(&vf), Some(",setparams=color_trc=bt709:colorspace=bt709"));
        assert!(rest.contains(&"h264_nvenc".to_string()) && !rest.iter().any(|a| a.contains("h264_metadata")), "{rest:?}");
    }

    /// Needs a GPU, of any make. Says which of the two ways NVENC would resize with this ffmpeg, and that each does what
    /// the recorder thinks: the check agrees with the real filter on the real screen.
    #[test]
    #[ignore = "needs a GPU and a screen"]
    fn d3d11_scaler_check_is_right() {
        let tools = crate::ffmpeg::locate().expect("ffmpeg");
        let works = d3d11_scales(&tools);
        let (src, rest) = video_pipeline("nvenc", false, 0, 60, (1280, 720), true);
        let out = tools.ffmpeg_cmd().args(["-v", "error", "-f", "lavfi", "-i", &src, "-vf", filters(&rest).unwrap(), "-frames:v", "5", "-f", "null", "-"]).output().unwrap();
        println!("scale_d3d11 {}", if works { "works: NVENC resizes on the GPU" } else { "is broken: NVENC resizes through Windows" });
        assert_eq!(out.status.success(), works, "{}", String::from_utf8_lossy(&out.stderr));
    }

    /// Backtrack's own recorder gets one go on a PC where it has never worked. Where it has, it's restarted like ffmpeg
    /// is, and only given up on when that doesn't help.
    #[test]
    fn our_own_recorder_makes_way_for_ffmpeg_when_it_doesnt_work() {
        use crate::capture::{CLOCK_CHANGED, MONITOR_GONE, NO_CARD};
        // How many restarts in a row it takes, if it ever happens.
        let after = |worked, driver, said: &str, monitor| (0..50).find(|n| give_up_on_own(worked, *n, driver, said, monitor));
        assert_eq!(after(false, false, "This card can't encode", true), Some(0));
        assert_eq!(after(true, false, "It stopped", true), Some(2));
        // Not its fault: ffmpeg wouldn't do any better.
        assert_eq!(after(true, false, MONITOR_GONE, false), None);
        assert_eq!(after(false, false, CLOCK_CHANGED, true), None);
        // Windows has the monitor, but no graphics card does (no driver, a virtual PC): ffmpeg has other ways.
        assert_eq!(after(false, false, MONITOR_GONE, true), Some(0));
        // A driver needs time to come back, but one that crashes each time is our doing.
        assert_eq!(after(true, true, "", true), Some(5));
        assert_eq!(after(true, true, "AMD's encoder: Init failed with error 1", true), Some(5));
        assert_eq!((after(true, false, NO_CARD, true), after(false, false, NO_CARD, true)), (Some(5), Some(0)));
        assert_eq!(after(true, false, MONITOR_GONE, true), Some(5));
    }

    /// Hardware test, of Backtrack's own recorder as the app uses it: it records the screen (without showing anything)
    /// and the PC's sound, a clip is saved from it with everything in step, and it comes back by itself after a crash.
    ///   cargo test own_recorder -- --ignored --nocapture
    /// BACKTRACK_TEST_MONITOR=<index> picks the monitor (default 0).
    #[test]
    #[ignore = "needs a graphics card and a screen"]
    fn own_recorder_saves_a_clip_and_survives_a_crash() {
        let tools = crate::ffmpeg::locate().expect("ffmpeg");
        let monitor = std::env::var("BACKTRACK_TEST_MONITOR").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let (_, r) = colour_test::monitors()[monitor as usize];
        let size = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
        let cfg = RecorderSettings { own_recorder: true, monitor, mic_enabled: false, chat_app: String::new(), ..Default::default() };
        let rec = Recorder::new();
        let wait_until_on = || {
            let began = Instant::now();
            while rec.state() != "on" {
                assert!(began.elapsed().as_secs() < 15, "still {:?}", rec.status());
                std::thread::sleep(Duration::from_millis(50));
            }
            let s = rec.status();
            println!("on after {:.1} s: {} {}x{}@{}", began.elapsed().as_secs_f64(), s.encoder, s.width, s.height, s.fps);
            assert!(s.own_recorder && s.own_recorder_error.is_none(), "{s:?}");
        };
        rec.start(&tools, &cfg, size, Arc::new(|| {})).unwrap();
        wait_until_on();
        std::thread::sleep(Duration::from_secs(7));

        let dir = std::env::temp_dir().join(format!("backtrack-own-recorder-{}", std::process::id()));
        let clip = rec.save(&tools, 5.0, "Test", &dir).unwrap();
        let ask = |what: &str, stream: &str| {
            let o = tools.ffprobe_cmd().args(["-v", "error", "-select_streams", stream, "-show_entries", what, "-of", "csv=p=0"]).arg(&clip.path).output().unwrap();
            assert!(o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).lines().map(|l| l.trim_end_matches(',').to_string()).collect::<Vec<_>>()
        };
        println!("{:?}", ask("stream=codec_name,width,height,r_frame_rate,start_time,duration:stream_tags=handler_name", "v"));
        let audio = ask("stream=codec_name,sample_rate,channels,start_time,duration:stream_tags=handler_name", "a");
        println!("{audio:?}");
        assert_eq!(audio.len(), 3);
        let times = |stream| ask("packet=pts_time", stream).iter().map(|t| t.parse::<f64>().unwrap()).collect::<Vec<_>>();
        let video = times("v");
        let odd = video.windows(2).filter(|w| (w[1] - w[0] - 1.0 / 60.0).abs() > 0.002).count();
        println!("{} frames over {:.2} s, {odd} out of step", video.len(), video.last().unwrap() - video[0]);
        assert!(video.len() >= 290 && odd == 0);
        for track in ["a:0", "a:1", "a:2"] {
            let sound = times(track);
            assert!((sound[0] - video[0]).abs() < 0.05, "{track} starts at {}, the video at {}", sound[0], video[0]);
            assert!((sound.last().unwrap() - video.last().unwrap()).abs() < 0.25, "{track} ends at {:?}, the video at {:?}", sound.last(), video.last());
            assert!(sound.windows(2).all(|w| (w[1] - w[0] - 1024.0 / 48000.0).abs() < 0.001), "{track} has gaps");
        }
        let decoded = tools.ffmpeg_cmd().args(["-v", "warning", "-i"]).arg(&clip.path).args(["-f", "null", "-"]).output().unwrap();
        assert!(decoded.stderr.is_empty(), "{}", String::from_utf8_lossy(&decoded.stderr));
        if std::env::var("BACKTRACK_TEST_KEEP").is_err() {
            let _ = std::fs::remove_dir_all(&dir);
        }

        rec.session.lock().unwrap().as_mut().unwrap().child.as_mut().unwrap().kill().unwrap();
        std::thread::sleep(Duration::from_secs(1));
        wait_until_on();
        rec.stop();
    }

    /// Hardware test: after a graphics driver crash Backtrack's own recorder is back within seconds, and people in a game
    /// are told, as with ffmpeg. Whether it notices the crash itself and stops (the usual case), or hangs and gpu.rs
    /// notices. The crash is made up; for a real one, see DEVELOPMENT.md.
    ///   cargo test own_recorder -- --ignored --nocapture
    #[test]
    #[ignore = "needs a graphics card and a screen"]
    fn own_recorder_comes_back_after_a_driver_crash() {
        let tools = crate::ffmpeg::locate().expect("ffmpeg");
        let (_, r) = colour_test::monitors()[0];
        let size = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
        let cfg = RecorderSettings { own_recorder: true, mic_enabled: false, chat_app: String::new(), ..Default::default() };
        let rec = Recorder::new();
        let wait_for = |state: &str| {
            let began = Instant::now();
            while rec.state() != state {
                assert!(began.elapsed().as_secs() < 15, "still {:?}", rec.status());
                std::thread::sleep(Duration::from_millis(20));
            }
            println!("{state} after {:.1} s", began.elapsed().as_secs_f64());
        };
        let session = || rec.session.lock().unwrap().as_ref().unwrap().id;
        let told = || rec.take_notice().map(|n| n.1).unwrap_or_default();
        crate::capture::tests::FAILS.set(Some(crate::capture::tests::Fails::DriverReset));
        rec.start(&tools, &cfg, size, Arc::new(|| {})).unwrap();
        crate::capture::tests::FAILS.set(None);
        wait_for("on");
        let first = session();
        wait_for("starting");
        assert_eq!(rec.status().error.as_deref(), Some("Graphics driver reset · restarting"));
        assert_eq!(told(), "Graphics driver reset");
        // gpu.rs looks every 2 s, so it finds out later: before the restart, or just after. Neither starts it over.
        std::thread::sleep(Duration::from_secs(1));
        assert!(rec.on_gpu_reset());
        wait_for("on");
        assert_eq!(told(), "Replay buffer back on");
        std::thread::sleep(Duration::from_secs(4));
        assert!(rec.state() == "on" && rec.status().own_recorder && session() == first + 1, "{:?}", rec.status());

        println!("one that hangs:");
        *rec.last_reset.lock().unwrap() = None;
        assert!(rec.on_gpu_reset());
        wait_for("starting");
        assert_eq!(told(), "Graphics driver reset");
        wait_for("on");
        assert_eq!(told(), "Replay buffer back on");
        assert!(rec.status().own_recorder && session() == first + 2, "{:?}", rec.status());
        rec.stop();
    }

    /// Hardware test: on a PC where Backtrack's own recorder can't work, ffmpeg takes over at once, and turning the
    /// setting off and on again gives it another go.
    ///   cargo test own_recorder -- --ignored --nocapture
    #[test]
    #[ignore = "needs a graphics card and a screen"]
    fn own_recorder_that_doesnt_work_hands_over_to_ffmpeg() {
        let tools = crate::ffmpeg::locate().expect("ffmpeg");
        let (_, r) = colour_test::monitors()[0];
        let size = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
        let cfg = RecorderSettings { own_recorder: true, mic_enabled: false, chat_app: String::new(), ..Default::default() };
        let rec = Recorder::new();
        let wait_until_on = || {
            let began = Instant::now();
            while rec.state() != "on" {
                assert!(began.elapsed().as_secs() < 15, "still {:?}", rec.status());
                std::thread::sleep(Duration::from_millis(50));
            }
            println!("on after {:.1} s: {:?}", began.elapsed().as_secs_f64(), rec.status().encoder);
            rec.status()
        };
        crate::capture::tests::FAILS.set(Some(crate::capture::tests::Fails::AtOnce));
        rec.start(&tools, &cfg, size, Arc::new(|| {})).unwrap();
        crate::capture::tests::FAILS.set(None);
        let s = wait_until_on();
        assert!(!s.own_recorder && s.own_recorder_error.as_deref().is_some_and(|e| e.contains("wrong arguments")), "{s:?}");
        assert_eq!(rec.take_notice().map(|n| n.1), Some("Recording with FFmpeg".to_string()));
        // Something else is changed: still ffmpeg.
        rec.start(&tools, &RecorderSettings { fps: 30, ..cfg.clone() }, size, Arc::new(|| {})).unwrap();
        assert!(!wait_until_on().own_recorder);
        rec.start(&tools, &RecorderSettings { own_recorder: false, ..cfg.clone() }, size, Arc::new(|| {})).unwrap();
        assert!(!rec.status().own_recorder);
        rec.retry_own();
        assert!(rec.status().own_recorder_error.is_none());
        rec.start(&tools, &cfg, size, Arc::new(|| {})).unwrap();
        assert!(wait_until_on().own_recorder);
        rec.stop();
    }

    #[test]
    fn restarts_wait_longer_each_time_then_give_up_after_a_few_minutes() {
        let waits: Vec<u64> = (0..50).map_while(retry_delay).map(|d| d.as_secs()).collect();
        // A hiccup (a game changing the display mode) is back within seconds, as before.
        assert_eq!(waits[0], 2);
        assert!(waits.windows(2).all(|w| w[1] >= w[0]), "waits never get shorter: {waits:?}");
        // A crashed graphics driver can take a minute or two to come back: keep trying that long, but not forever.
        let total: u64 = waits.iter().sum();
        assert!((180..=600).contains(&total), "{total} s of retries: {waits:?}");
        assert!(retry_delay(waits.len() as u32).is_none());
    }

    #[test]
    fn a_gpu_reset_with_nothing_recording_asks_for_a_fresh_start() {
        let r = Recorder::new();
        // No ffmpeg to stop: rec_app starts the recorder itself.
        assert!(!r.on_gpu_reset());
        assert!(!r.gpu_reset.load(Ordering::SeqCst));
        assert!(r.take_notice().is_none());
    }

    #[test]
    fn a_notice_pops_up_once_and_turning_off_drops_it() {
        let r = Recorder::new();
        r.set_notice("warn", "Graphics driver reset", "Restarting the replay buffer…");
        assert_eq!(r.take_notice().map(|n| n.1), Some("Graphics driver reset".to_string()));
        assert!(r.take_notice().is_none());
        // Turned off meanwhile: nothing left to say, and no "back on" later.
        r.set_notice("warn", "Recording stopped", "Restarting the replay buffer…");
        r.troubled.store(true, Ordering::SeqCst);
        r.failures.store(3, Ordering::SeqCst);
        r.stop();
        assert!(r.take_notice().is_none());
        assert!(!r.troubled.load(Ordering::SeqCst));
        assert_eq!(r.failures.load(Ordering::SeqCst), 0);
    }

    const AUDIO_PID: u16 = 0x101;

    /// A TS packet starting a PES (stream id `sid`) with this PTS; `key` marks a video keyframe like ffmpeg does.
    fn pes(pid: u16, sid: u8, pts: u64, key: bool) -> [u8; TS] {
        let mut p = [0xffu8; TS];
        p[0] = 0x47;
        p[1] = 0x40 | ((pid >> 8) as u8 & 0x1f);
        p[2] = pid as u8;
        let off = if key {
            p[3] = 0x30; // adaptation field + payload
            p[4] = 1;
            p[5] = 0x40; // random access
            6
        } else {
            p[3] = 0x10;
            4
        };
        let pts_bytes = [
            0x21 | ((pts >> 29) as u8 & 0x0e),
            (pts >> 22) as u8,
            0x01 | ((pts >> 14) as u8 & 0xfe),
            (pts >> 7) as u8,
            0x01 | ((pts << 1) as u8 & 0xfe),
        ];
        p[off..off + 9].copy_from_slice(&[0, 0, 1, sid, 0, 0, 0x80, 0x80, 5]);
        p[off + 9..off + 14].copy_from_slice(&pts_bytes);
        p
    }

    #[test]
    fn pts_are_read_from_pes_headers_and_compared_across_the_wrap() {
        for pts in [0u64, 90_000, (1 << 33) - 1, 0x1_2345_6789] {
            assert_eq!(pes_pts(&pes(VIDEO_PID, 0xE0, pts, true)), Some((0xE0, pts)));
            assert_eq!(pes_pts(&pes(AUDIO_PID, 0xC0, pts, false)), Some((0xC0, pts)));
        }
        let mut cont = pes(VIDEO_PID, 0xE0, 5, false);
        cont[1] &= !0x40; // the rest of a frame: no PES header
        assert_eq!(pes_pts(&cont), None);
        assert_eq!(pts_diff(90_000, 0), 90_000);
        assert_eq!(pts_diff(0, 90_000), -90_000);
        assert_eq!(pts_diff(45_000, (1 << 33) - 45_000), 90_000, "just past the 26.5 h wrap");
    }

    /// `secs` of recording from `from_s` on: 60 fps video (a keyframe a second) and audio, as ffmpeg interleaves them.
    fn record(ring: &mut Ring, from_s: u64, secs: u64, wall0: u64) {
        for f in from_s * 60..(from_s + secs) * 60 {
            let pts = f * 1500;
            let now = wall0 + f * 1000 / 60;
            ring.push_packet(&pes(VIDEO_PID, 0xE0, pts, f % 60 == 0), now);
            if f % 12 == 0 {
                ring.push_packet(&pes(AUDIO_PID, 0xC0, pts, false), now);
            }
        }
    }

    /// What happened on 28 Nov: the monitor switched off, its capture ended and ffmpeg carried on with the audio for
    /// 4 h 49 min, all of it kept (chunks only ended at keyframes) and saved as one clip. Now the audio leaves the ring
    /// in chunks of at most MAX_CHUNK_MS, a clip is at most that much longer than asked for, and the video is missed
    /// within VIDEO_GONE_SECS.
    #[test]
    fn audio_without_video_is_noticed_and_never_piles_up() {
        let wall0 = 1_000_000;
        let mut ring = Ring { keep_ms: 61_500, ..Ring::default() };
        record(&mut ring, 0, 60, wall0);
        assert!(ring.video_lag_secs() < 0.5, "{}", ring.video_lag_secs());
        let (bytes_before, chunks_before) = (ring.bytes, ring.chunks.len());
        // Then only audio, five packets a second, for five hours.
        let mut gone_after = None;
        for i in 0..5 * 3600 * 5u64 {
            let t_ms = 60_000 + i * 200;
            ring.push_packet(&pes(AUDIO_PID, 0xC0, t_ms * 90, false), wall0 + t_ms);
            if gone_after.is_none() && ring.video_lag_secs() > VIDEO_GONE_SECS {
                gone_after = Some(i * 200);
            }
        }
        let gone_after = gone_after.expect("the missing video is noticed");
        assert!(gone_after <= (VIDEO_GONE_SECS * 1000.0) as u64 + 500, "noticed after {gone_after} ms");
        assert!(ring.bytes <= bytes_before, "the ring didn't grow: {} > {bytes_before} bytes", ring.bytes);
        assert!(ring.chunks.len() <= chunks_before, "{} chunks", ring.chunks.len());
        let now = wall0 + 60_000 + 5 * 3600 * 1000;
        let (_, first) = ring.parts_from(now - 60_000).unwrap();
        let clip_ms = now - first;
        assert!((60_000..=60_000 + MAX_CHUNK_MS + 200).contains(&clip_ms), "a 60 s clip spans {clip_ms} ms");
    }

    /// Normal recording: chunks start at keyframes, a 60 s clip is 60–61 s, and the video is never missed.
    #[test]
    fn steady_recording_keeps_keyframe_chunks_and_its_video() {
        let wall0 = 5_000_000;
        let mut ring = Ring { keep_ms: 61_500, ..Ring::default() };
        record(&mut ring, 0, 180, wall0);
        assert!(ring.video_lag_secs().abs() < 0.5);
        assert!(ring.chunks.iter().all(|c| c.data[0] == 0x47 && c.data[3] == 0x30), "every chunk starts at a keyframe");
        assert!((61..=63).contains(&ring.chunks.len()), "{} chunks of a second", ring.chunks.len());
        let now = wall0 + 180_000;
        let (parts, first) = ring.parts_from(now - 60_000).unwrap();
        assert!((60_000..=61_000).contains(&(now - first)), "{} ms", now - first);
        assert_eq!(parts.len(), 60, "a chunk a second, the last one still filling");
    }

    /// Run ffmpeg with an MPEG-TS on stdout through a Ring as the recorder does; the largest audio lead seen. None
    /// without ffmpeg (CI runs the tests before FFmpeg is staged).
    fn largest_lead(args: &str) -> Option<f64> {
        let Some(tools) = crate::ffmpeg::locate() else {
            eprintln!("no ffmpeg here: skipped");
            return None;
        };
        let mut child = tools
            .ffmpeg_cmd()
            .args(["-v", "error"])
            .args(args.split(' '))
            .args(["-f", "mpegts", "pipe:1"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let mut ring = Ring { keep_ms: 61_500, ..Ring::default() };
        let (mut buf, mut carry, mut worst) = (vec![0u8; TS * 64], Vec::new(), f64::MIN);
        loop {
            let n = match out.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            carry.extend_from_slice(&buf[..n]);
            let whole = carry.len() / TS * TS;
            for p in carry[..whole].chunks(TS) {
                ring.push_packet(p, util::now_ms());
            }
            carry.drain(..whole);
            worst = worst.max(ring.video_lag_secs());
        }
        let _ = child.wait();
        Some(worst)
    }

    /// Real-time audio and encoders every ffmpeg build has, after a video input given first.
    const LIVE_AUDIO: &str = "-re -f lavfi -i sine=r=48000 -map 0:v -map 1:a -c:v mpeg2video -g 30 -c:a aac -copyts";

    /// The real thing, with ffmpeg: when the video ends (a capture whose monitor switched off), ffmpeg carries on with
    /// the audio, which pulls ahead.
    #[test]
    fn ffmpeg_pulls_the_audio_ahead_when_the_video_ends() {
        let Some(lead) = largest_lead(&format!("-f lavfi -i testsrc2=s=160x90:r=30:d=2 {LIVE_AUDIO} -t 9")) else { return };
        assert!(lead > VIDEO_GONE_SECS + 1.0, "audio only {lead:.2} s ahead after the video ended");
    }

    /// When the video only pauses (a still screen: Windows sends no frames; here for 8 s, longer than VIDEO_GONE_SECS),
    /// ffmpeg holds the audio back to wait for it, so a still screen is never taken for an ended capture.
    #[test]
    fn ffmpeg_holds_the_audio_back_while_the_video_pauses() {
        let paused = "-f lavfi -i testsrc2=s=160x90:r=30:d=5,setpts=PTS+if(gte(T\\,3)\\,8/TB\\,0),realtime";
        let Some(lead) = largest_lead(&format!("{paused} {LIVE_AUDIO} -t 13")) else { return };
        assert!(lead < 1.0, "audio {lead:.2} s ahead during a still screen");
    }
}
