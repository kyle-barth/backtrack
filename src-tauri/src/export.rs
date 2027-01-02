//! Export a trimmed range so it fits a size limit (Discord's free 20 MB by default), entirely locally with ffmpeg.
//!
//! Maths mirror the UI's `estimate()`: target = limit × 0.95, audio 128 kbps (96 when tight), video gets the
//! rest, and the resolution/fps tier comes from the ladder. Encoding is two-pass libx264, which lands very
//! close to the requested size. Every non-muted audio track is mixed into one AAC track, because Discord
//! only plays the first audio track of a file.
//!
//! There's a faster way too, experimental and off by default (`Way::Faster`, Settings > Experimental). The first pass
//! only looks at the video, so ahead.rs makes it while the selection is still being chosen, when it can.
//!
//! A selection that already fits is copied instead, video untouched. Whether it fits is counted from the bytes that
//! part of the file really holds (`copy_bytes`), not the clip's average bitrate, and checked again once it's written.

use crate::ahead::{Ahead, FirstPass};
use crate::ffmpeg::Tools;
use crate::library::Clip;
use crate::media::{self, Keyframes};
use crate::util;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// Discord's upload limit without Nitro (10 MB until August 2026), used when a request names no limit. app.js has
/// the same number as DISCORD_FREE_MB.
pub const DISCORD_FREE_MB: f64 = 20.0;

/// How exports that have to fit a limit are made.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Way {
    /// As always.
    Usual,
    /// Experimental: the graphics card reads the clip, x264 works a little less hard, and its first pass is made ahead.
    /// What that would cost in quality comes back by using more of the limit.
    Faster,
}

impl Way {
    pub fn of(faster_exports: bool) -> Way {
        if faster_exports { Way::Faster } else { Way::Usual }
    }

    /// The bytes in a megabyte. Discord's limits are 20, 50 and 500 MiB by its own documentation, so the faster way
    /// counts as Discord and Windows do. app.js counts the same way, and shows every size in that unit (mbBytes).
    pub fn mb(self) -> f64 {
        match self { Way::Usual => 1e6, Way::Faster => 1_048_576.0 }
    }

    /// How much of a limit an export aims for. Two passes land close to their target (0.8% over at most in tests), and
    /// a file that comes out over the limit is encoded again. app.js has the same numbers.
    fn fill(self) -> f64 {
        match self { Way::Usual => 0.95, Way::Faster => 0.98 }
    }

    /// x264's preset, for both passes. With `fast` the second pass is about 15% less work than with `medium`, and that
    /// costs less quality than aiming for 0.98 × 20 MiB instead of 0.95 × 20,000,000 bytes gives back (VMAF, four
    /// clips: 0.1 to 1.6 points up in all).
    fn x264_preset(self) -> &'static str {
        match self { Way::Usual => "medium", Way::Faster => "fast" }
    }

    /// The limit of `mb` megabytes in bytes. A custom size can be for somewhere that counts 1,000,000 bytes to the
    /// megabyte, so it's always taken as that, the smaller of the two.
    fn limit_bytes(self, preset: &str, mb: f64) -> f64 {
        mb * if preset == "custom" { 1e6 } else { self.mb() }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TrackMix {
    pub index: usize,
    pub volume: f64,
    pub muted: bool,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    pub clip_id: String,
    pub start: f64,
    pub end: f64,
    pub preset: String,
    pub limit_mb: Option<f64>,
    #[serde(default = "default_canvas")]
    pub canvas: String,
    #[serde(default = "half")]
    pub crop_x: f64,
    #[serde(default = "half")]
    pub crop_y: f64,
    #[serde(default = "whole")]
    pub crop_h: f64,
    #[serde(default)]
    pub tracks: Vec<TrackMix>,
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub copy_to_clipboard: bool,
}
fn default_canvas() -> String {
    "original".into()
}
fn half() -> f64 {
    0.5
}
fn whole() -> f64 {
    1.0
}

/// A crop's size and place: `h` is how much of the clip's height it keeps (1 = all of it; smaller frames a game in
/// a window), `x` and `y` where it sits in the room left over, across and down (0..1). Its shape is the Frame's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Crop {
    pub x: f64,
    pub y: f64,
    pub h: f64,
}

/// The smallest crop, as a share of the clip's height (the editor's limit too).
pub const MIN_CROP_H: f64 = 0.3;

impl Crop {
    pub fn new(x: f64, y: f64, h: f64) -> Crop {
        let unit = |v: f64, d: f64| if v.is_finite() { v.clamp(0.0, 1.0) } else { d };
        Crop { x: unit(x, 0.5), y: unit(y, 0.5), h: if h.is_finite() { h.clamp(MIN_CROP_H, 1.0) } else { 1.0 } }
    }
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub path: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_kbps: f64,
    pub audio_kbps: f64,
    pub duration_sec: f64,
    pub elapsed_sec: f64,
    pub mode: String,
    pub copied: bool,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub stage: String,
    pub percent: f64,
    pub eta_sec: Option<f64>,
}

/// The one running export: a cancel flag and the live ffmpeg process.
#[derive(Default)]
pub struct Job {
    pub running: AtomicBool,
    pub cancel: AtomicBool,
    pub child: Mutex<Option<Child>>,
}

impl Job {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.kill();
    }

    fn kill(&self) {
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    Copy,
    Encode,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub mode: Mode,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_kbps: f64,
    pub audio_kbps: f64,
    pub target_bytes: Option<f64>,
    pub limit_bytes: Option<f64>,
}

const LADDER: [(f64, u32, u32); 6] = [
    (6000.0, 1080, 60),
    (3500.0, 1080, 30),
    (2000.0, 720, 60),
    (1500.0, 720, 30),
    (1000.0, 480, 30),
    (0.0, 480, 30),
];

fn even(x: f64) -> u32 {
    ((x / 2.0).round() as u32).max(1) * 2
}

/// The part of the clip an export keeps: the editor's Canvas.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Frame {
    /// The whole frame, in its own shape.
    Original,
    /// A 16:9 crop of a wider clip (an ultrawide one), `crop_x` across.
    Wide,
    /// A 9:16 crop for phones, `crop_x` across.
    Vertical,
}

impl Frame {
    /// The frame `canvas` asks for: "9:16", "16:9" (only for a clip wider than that; any other is 16:9 already, or
    /// narrower) or the original ("original", and "16:9" from versions before 0.4.9, where it meant the original).
    pub fn of(canvas: &str, clip: &Clip) -> Frame {
        match canvas {
            "9:16" => Frame::Vertical,
            "16:9" if wider_than_16_9(clip.width, clip.height) => Frame::Wide,
            _ => Frame::Original,
        }
    }
}

/// Wider than 16:9 by more than rounding: 2560×1080, 3440×1440, 5120×1440. The UI's isWide is the same test.
pub fn wider_than_16_9(w: u32, h: u32) -> bool {
    h > 0 && w as f64 / h as f64 > 16.0 / 9.0 + 0.03
}

/// The mixed audio track of a copy.
const COPY_AUDIO_KBPS: f64 = 192.0;

/// Where an exact copy is cut. Copied video can only begin on a keyframe, up to a second or two before the In point.
/// Those lead-in frames have to be in the file, so the copy takes the sound from the same moment and marks both as
/// "starts `lead` seconds in" (an MP4 edit list). Players then open on the In point (ffmpeg and Chromium, so Discord
/// on a PC, do); one that ignores the mark shows the lead-in too, with its sound. Before 0.5.5 the copy opened on the
/// keyframe, silent until the In point.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CopyCut {
    /// Where ffmpeg starts reading.
    ss: f64,
    /// Seconds from there to the In point: 0 when that's (within half a frame) on a keyframe.
    lead: f64,
}

/// Half a frame: times this close are the same frame (the UI rounds In and Out to the millisecond).
fn half_frame(clip: &Clip) -> f64 {
    0.5 / clip.fps.max(1.0)
}

impl CopyCut {
    fn new(clip: &Clip, start: f64, keys: Option<&Keyframes>) -> CopyCut {
        let slack = half_frame(clip);
        match keys.and_then(|k| k.copy_start(start, slack)) {
            Some(k) if k <= start + slack => {
                let ss = k + 0.001; // a hair after it: rounded to just before, ffmpeg would go back a whole keyframe more
                CopyCut { ss, lead: if start - ss > slack { start - ss } else { 0.0 } }
            }
            // Not known, or the video starts later than this (a recording's first picture can come after its sound).
            _ => CopyCut { ss: start, lead: 0.0 },
        }
    }

    /// ffmpeg's arguments before and after its codec ones.
    fn input(&self, clip: &Clip, end: f64) -> Vec<String> {
        vec!["-y".into(), "-ss".into(), format!("{:.6}", self.ss), "-i".into(), clip.path.clone(), "-t".into(), format!("{:.6}", (end - self.ss).max(0.1))]
    }
    fn output(&self, to: &Path) -> Vec<String> {
        let mut a: Vec<String> = Vec::new();
        if self.lead > 0.0 {
            a.extend(["-output_ts_offset".into(), format!("-{:.6}", self.lead), "-avoid_negative_ts".into(), "disabled".into()]);
        } else {
            a.extend(["-avoid_negative_ts".into(), "make_zero".into()]);
        }
        a.extend(["-movflags".into(), "+faststart".into(), to.to_string_lossy().into_owned()]);
        a
    }
}

/// How big an exact copy of `start`..`end` comes out: the video it takes, lead-in included, plus the mixed audio.
/// Without the keyframes (they couldn't be read), the clip's average bitrate is the best guess.
fn copy_bytes(clip: &Clip, start: f64, end: f64, keys: Option<&Keyframes>) -> f64 {
    let secs = end - CopyCut::new(clip, start, keys).ss;
    let video = match keys {
        Some(k) => k.copy_bytes(start, end, half_frame(clip), clip.duration),
        None => clip.video_kbps * 125.0 * secs,
    };
    video + COPY_AUDIO_KBPS * 125.0 * secs
}

/// `copy_bytes`: how big an exact copy would be. `crop_h`: how much of the clip's height a crop keeps (Crop::h); the
/// export is never taller than that.
pub fn plan(way: Way, clip: &Clip, dur: f64, copy_bytes: f64, preset: &str, limit_mb: Option<f64>, frame: Frame, crop_h: f64) -> Plan {
    let src_fps = clip.fps.round().max(1.0) as u32;
    let limit = way.limit_bytes(preset, limit_mb.filter(|l| *l > 0.0).unwrap_or(DISCORD_FREE_MB));
    if preset == "orig" || (copy_bytes <= limit * way.fill() && frame == Frame::Original) {
        return Plan {
            mode: Mode::Copy,
            width: clip.width,
            height: clip.height,
            fps: src_fps,
            video_kbps: clip.video_kbps,
            audio_kbps: COPY_AUDIO_KBPS,
            target_bytes: None,
            limit_bytes: (preset != "orig").then_some(limit),
        };
    }
    encode_plan(way, clip, dur, limit, frame, crop_h)
}

/// The re-encode that fits `dur` seconds in `limit` bytes.
fn encode_plan(way: Way, clip: &Clip, dur: f64, limit: f64, frame: Frame, crop_h: f64) -> Plan {
    let src_fps = clip.fps.round().max(1.0) as u32;
    let src_h = if frame == Frame::Original { clip.height } else { even(clip.height as f64 * crop_h.clamp(MIN_CROP_H, 1.0)) };
    let target = limit * way.fill();
    let total = target / 125.0 / dur;
    let mut ak = 128.0;
    let mut vk = total - ak;
    if vk < 1500.0 {
        ak = 96.0;
        vk = total - ak;
    }
    vk = vk.min(20_000.0).max(150.0);
    let (_, res, tier_fps) = LADDER.iter().find(|(k, _, _)| vk >= *k).copied().unwrap_or((0.0, 480, 30));
    let fps = tier_fps.min(src_fps);
    let (width, height) = if frame == Frame::Vertical {
        let w = res.min(src_h.max(2));
        (even(w as f64), even(w as f64 * 16.0 / 9.0))
    } else if frame == Frame::Wide {
        let h = res.min(src_h.max(2));
        (even(h as f64 * 16.0 / 9.0), even(h as f64))
    } else {
        let h = res.min(clip.height.max(2));
        (even(clip.width as f64 * h as f64 / clip.height.max(1) as f64), even(h as f64))
    };
    Plan {
        mode: Mode::Encode,
        width,
        height,
        fps,
        // ~1.5% of the budget goes to MP4 container overhead.
        video_kbps: (vk * 0.985).round(),
        audio_kbps: ak,
        target_bytes: Some(target),
        limit_bytes: Some(limit),
    }
}

/// `[0:a:0]volume=1.000[a0];[0:a:1]volume=0.800[a1];[a0][a1]amix=inputs=2:normalize=0[aout]`, or None if silent.
fn audio_graph(clip: &Clip, tracks: &[TrackMix]) -> Option<String> {
    let mixes: Vec<TrackMix> = if tracks.is_empty() {
        clip.audio_tracks.iter().map(|t| TrackMix { index: t.index, volume: 1.0, muted: false }).collect()
    } else {
        tracks.to_vec()
    };
    let active: Vec<&TrackMix> = mixes
        .iter()
        .filter(|t| !t.muted && t.volume > 0.001 && t.index < clip.audio_tracks.len())
        .collect();
    if active.is_empty() {
        return None;
    }
    let mut g = String::new();
    for (k, t) in active.iter().enumerate() {
        g.push_str(&format!("[0:a:{}]volume={:.3}[a{k}];", t.index, t.volume.clamp(0.0, 2.0)));
    }
    if active.len() == 1 {
        g.push_str("[a0]anull[aout]");
    } else {
        for k in 0..active.len() {
            g.push_str(&format!("[a{k}]"));
        }
        g.push_str(&format!("amix=inputs={}:normalize=0:dropout_transition=0[aout]", active.len()));
    }
    Some(g)
}

fn video_chain(clip: &Clip, plan: &Plan, frame: Frame, crop: Crop) -> String {
    let mut f = Vec::new();
    // A crop keeps `h` of the height, in the Frame's shape, `x` across and `y` down the room it leaves. The editor's
    // crop window and the thumbnails (thumbHTML) place it the same way.
    let ratio = match frame {
        Frame::Vertical => Some("9/16"),
        Frame::Wide => Some("16/9"),
        Frame::Original => None,
    };
    if let Some(r) = ratio {
        let Crop { x, y, h } = Crop::new(crop.x, crop.y, crop.h);
        f.push(format!("crop=w=trunc(ih*{h:.4}*{r}/2)*2:h=trunc(ih*{h:.4}/2)*2:x=(iw-ow)*{x:.4}:y=(ih-oh)*{y:.4}"));
    }
    if frame != Frame::Original || plan.width != clip.width || plan.height != clip.height {
        f.push(format!("scale={}:{}:flags=lanczos", plan.width, plan.height));
    }
    if (plan.fps as f64) < clip.fps.round() {
        f.push(format!("fps={}", plan.fps));
    }
    f.push("format=yuv420p".into());
    format!("[0:v:0]{}[vout]", f.join(","))
}

/// x264's two-pass log files for one export (`-passlogfile` prefix), deleted when this is dropped: when the export
/// finishes, fails or is cancelled. Before, only a finished export cleaned up, and the rest piled up.
pub(crate) struct PassLogs(String);

impl PassLogs {
    /// A name for a new export's logs. Nothing is written yet.
    pub(crate) fn new() -> PassLogs {
        static N: AtomicU64 = AtomicU64::new(0);
        let name = format!("job{}-{}", util::now_ms(), N.fetch_add(1, Ordering::SeqCst));
        PassLogs(util::cache_sub("passlog").join(name).to_string_lossy().into_owned())
    }

    fn prefix(&self) -> &str {
        &self.0
    }
}

const PASSLOG_SUFFIXES: [&str; 4] = ["-0.log", "-0.log.mbtree", "-0.log.temp", "-0.log.mbtree.temp"];

impl Drop for PassLogs {
    fn drop(&mut self) {
        for suffix in PASSLOG_SUFFIXES {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0));
        }
    }
}

/// Delete two-pass logs left by older versions or a crash: anything over an hour old (no export runs that long).
pub fn clean_stale_passlogs() {
    remove_stale(&util::cache_sub("passlog"), 3600);
}

/// Delete the files in `dir` last changed more than `max_secs` ago (a test runs it on a folder of its own).
fn remove_stale(dir: &Path, max_secs: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > max_secs);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Run ffmpeg with `-progress pipe:1`, reporting the fraction of `dur` encoded so far.
fn run_ffmpeg(tools: &Tools, args: &[String], dur: f64, job: &Job, on_frac: impl FnMut(f64)) -> Result<(), String> {
    run(tools.ffmpeg_cmd(), args, dur, job, on_frac)
}

fn run(mut cmd: Command, args: &[String], dur: f64, job: &Job, mut on_frac: impl FnMut(f64)) -> Result<(), String> {
    if job.cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    cmd.args(["-v", "error", "-nostats", "-progress", "pipe:1"]).args(args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    util::log("info", &format!("ffmpeg {}", args.join(" ")));
    let mut child = cmd.spawn().map_err(|e| format!("Couldn't start ffmpeg: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    *job.child.lock().unwrap() = Some(child);
    // Cancelled while it was starting, when there was nothing to stop yet.
    if job.cancel.load(Ordering::SeqCst) {
        job.kill();
    }

    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if let Some(v) = line.strip_prefix("out_time_us=").or_else(|| line.strip_prefix("out_time_ms=")) {
            if let Ok(us) = v.trim().parse::<f64>() {
                on_frac((us / 1e6 / dur).clamp(0.0, 1.0));
            }
        }
    }
    let status = job.child.lock().unwrap().take().map(|mut c| c.wait());
    let err = err_thread.join().unwrap_or_default();
    if job.cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    match status {
        Some(Ok(s)) if s.success() => Ok(()),
        _ => {
            let tail: String = err.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
            util::log("error", &format!("ffmpeg failed: {tail}"));
            Err(format!("Export failed: {}", if tail.is_empty() { "ffmpeg exited unexpectedly".into() } else { tail }))
        }
    }
}

/// Set once it turns out that the graphics card can't read clips on this PC: the CPU does from then on.
static CPU_READS: AtomicBool = AtomicBool::new(false);

/// Run one of x264's passes. The faster way has the graphics card read the clip: the same picture, bit for bit, with
/// less for the CPU to do (12% less time for a minute that's made smaller, 3% for a few seconds at full size). FFmpeg
/// reads on the CPU by itself when the card doesn't know this kind of video. If the pass fails, it's run again that way,
/// in case the card or its driver was why.
pub(crate) fn run_pass(way: Way, cmd: impl Fn() -> Command, args: &[String], dur: f64, job: &Job, on_frac: impl FnMut(f64)) -> Result<(), String> {
    match way {
        Way::Usual => run(cmd(), args, dur, job, on_frac),
        Way::Faster => pass_or_again(&CPU_READS, cmd, args, dur, job, on_frac),
    }
}

fn pass_or_again(cpu_reads: &AtomicBool, cmd: impl Fn() -> Command, args: &[String], dur: f64, job: &Job, mut on_frac: impl FnMut(f64)) -> Result<(), String> {
    if cpu_reads.load(Ordering::SeqCst) {
        return run(cmd(), args, dur, job, on_frac);
    }
    let gpu: Vec<String> = ["-hwaccel", "d3d11va"].into_iter().map(String::from).chain(args.iter().cloned()).collect();
    match run(cmd(), &gpu, dur, job, &mut on_frac) {
        Err(e) if e != "cancelled" => util::log("warn", "trying again with the CPU reading the clip"),
        done => return done,
    }
    run(cmd(), args, dur, job, on_frac)?;
    cpu_reads.store(true, Ordering::SeqCst);
    Ok(())
}

/// x264's settings at `kbps`, the same for both passes (the second refuses a first one made with other ones).
pub(crate) fn x264(way: Way, kbps: f64, logs: &PassLogs) -> Vec<String> {
    let mut a: Vec<String> = ["-c:v", "libx264", "-preset", way.x264_preset(), "-profile:v", "high"].map(String::from).into();
    a.extend(["-b:v".into(), format!("{}k", kbps.round()), "-maxrate".into(), format!("{}k", (kbps * 1.6).round())]);
    a.extend(["-bufsize".into(), format!("{}k", (kbps * 2.0).round()), "-passlogfile".into(), logs.prefix().into()]);
    a
}

pub struct ExportCtx<'a> {
    pub tools: &'a Tools,
    pub clip: &'a Clip,
    pub out_dir: PathBuf,
    pub job: &'a Job,
    pub way: Way,
    /// Where the first pass may have been made already (the faster way only).
    pub ahead: Option<&'a Ahead>,
}

/// The clip's keyframes, if they can be read (the editor has usually read them already).
fn clip_keys(tools: &Tools, clip: &Clip) -> Option<std::sync::Arc<Keyframes>> {
    media::keyframes(tools, clip)
        .map_err(|e| util::log("warn", &format!("{e}; guessing the export's size from the clip's bitrate")))
        .ok()
        .filter(|k| !k.times.is_empty())
}

/// The first pass this export would need, the faster way. None when it's an exact copy, or too short to export.
pub fn first_pass(tools: &Tools, clip: &Clip, req: &ExportRequest) -> Option<FirstPass> {
    let way = Way::Faster;
    let start = req.start.clamp(0.0, clip.duration);
    let end = req.end.clamp(start, clip.duration);
    if end - start < 0.2 {
        return None;
    }
    let frame = Frame::of(&req.canvas, clip);
    let crop = Crop::new(req.crop_x, req.crop_y, req.crop_h);
    let bytes = copy_bytes(clip, start, end, clip_keys(tools, clip).as_deref());
    let plan = plan(way, clip, end - start, bytes, &req.preset, req.limit_mb, frame, crop.h);
    (plan.mode == Mode::Encode).then(|| FirstPass::new(way, clip, start, end - start, video_chain(clip, &plan, frame, crop), plan.video_kbps))
}

pub fn export(ctx: &ExportCtx, req: &ExportRequest, mut progress: impl FnMut(Progress)) -> Result<(ExportResult, Plan), String> {
    let clip = ctx.clip;
    let start = req.start.clamp(0.0, clip.duration);
    let end = req.end.clamp(start, clip.duration);
    let dur = end - start;
    if dur < 0.2 {
        return Err("The selection is too short to export.".into());
    }
    let frame = Frame::of(&req.canvas, clip);
    let crop = Crop::new(req.crop_x, req.crop_y, req.crop_h);
    let keys = clip_keys(ctx.tools, clip);
    let cut = CopyCut::new(clip, start, keys.as_deref());
    let way = ctx.way;
    let mut plan = plan(way, clip, dur, copy_bytes(clip, start, end, keys.as_deref()), &req.preset, req.limit_mb, frame, crop.h);
    std::fs::create_dir_all(&ctx.out_dir).map_err(|e| format!("Couldn't create the export folder: {e}"))?;

    let default_stem = format!("{}_discord", Path::new(&clip.file_name).file_stem().unwrap_or_default().to_string_lossy());
    let stem = util::sanitize_stem(if req.file_name.trim().is_empty() { &default_stem } else { &req.file_name });
    let final_path = util::unique_path(&ctx.out_dir, &stem, "mp4");
    let part = final_path.with_extension("part.mp4");
    let started = Instant::now();
    let ss = format!("{start:.3}");
    let t = format!("{dur:.3}");
    let audio = audio_graph(clip, &req.tracks);

    // How far along it was when it started: what was made ahead took none of this export's time.
    let had = std::cell::Cell::new(0.0);
    let mut report = |stage: &str, pct: f64| {
        let el = started.elapsed().as_secs_f64();
        let made = pct - had.get();
        let eta = if made > 3.0 && pct < 100.0 { Some(el * (100.0 - pct) / made) } else { None };
        progress(Progress { stage: stage.into(), percent: (pct * 10.0).round() / 10.0, eta_sec: eta });
    };

    let s = |x: &str| x.to_string();
    let result = (|| -> Result<(), String> {
        if plan.mode == Mode::Copy {
            let mut args = cut.input(clip, end);
            args.extend([s("-map"), s("0:v:0"), s("-c:v"), s("copy")]);
            match &audio {
                Some(g) => args.extend([s("-filter_complex"), g.clone(), s("-map"), s("[aout]"), s("-c:a"), s("aac"), s("-b:a"), s("192k")]),
                None => args.push(s("-an")),
            }
            args.extend(cut.output(&part));
            report("copy", 0.0);
            run_ffmpeg(ctx.tools, &args, end - cut.ss, ctx.job, |f| report("copy", f * 97.0))?;
            let size = std::fs::metadata(&part).map(|m| m.len() as f64).unwrap_or(0.0);
            match plan.limit_bytes {
                // Never hand over a file that's too big to send: make it fit instead.
                Some(limit) if size > limit => {
                    util::log("warn", &format!("copy came out over the limit ({size} > {limit}); re-encoding"));
                    plan = encode_plan(way, clip, dur, limit, frame, crop.h);
                }
                _ => return Ok(()),
            }
        }
        let vchain = video_chain(clip, &plan, frame, crop);
        // Pass 1: video only, analysis. If it was made ahead it's there; if it's being made, wait for the rest of it.
        let first = FirstPass::new(way, clip, start, dur, vchain.clone(), plan.video_kbps);
        let ahead = ctx.ahead.and_then(|a| a.take(&first)).filter(|w| {
            had.set(w.fraction() * 30.0);
            report("analyse", had.get());
            w.finish(ctx.job, |f| report("analyse", f * 30.0)).is_ok()
        });
        if ctx.job.cancel.load(Ordering::SeqCst) {
            return Err("cancelled".into());
        }
        let own;
        let logs = match &ahead {
            Some(w) => w.logs(),
            None => {
                had.set(0.0);
                report("analyse", 0.0);
                own = PassLogs::new();
                first.run(|| ctx.tools.ffmpeg_cmd(), &own, ctx.job, |f| report("analyse", f * 30.0))?;
                &own
            }
        };

        // Pass 2 (repeated once at a lower bitrate if it overshoots the limit).
        let mut vk = plan.video_kbps;
        for attempt in 0..2 {
            let graph = match &audio { Some(a) => format!("{vchain};{a}"), None => vchain.clone() };
            let mut p2 = vec![s("-y"), s("-ss"), ss.clone(), s("-i"), clip.path.clone(), s("-t"), t.clone()];
            p2.extend([s("-filter_complex"), graph, s("-map"), s("[vout]")]);
            if audio.is_some() {
                p2.extend([s("-map"), s("[aout]"), s("-c:a"), s("aac"), s("-b:a"), format!("{}k", plan.audio_kbps), s("-ar"), s("48000")]);
            } else {
                p2.push(s("-an"));
            }
            p2.extend(x264(way, vk, logs));
            p2.extend([s("-pass"), s("2"), s("-movflags"), s("+faststart")]);
            p2.push(part.to_string_lossy().into_owned());
            let (lo, span) = if attempt == 0 { (30.0, 67.0) } else { (90.0, 8.0) };
            run_pass(way, || ctx.tools.ffmpeg_cmd(), &p2, dur, ctx.job, |f| report("encode", lo + f * span))?;
            let size = std::fs::metadata(&part).map(|m| m.len() as f64).unwrap_or(0.0);
            match (plan.limit_bytes, plan.target_bytes) {
                (Some(limit), Some(target)) if size > limit && attempt == 0 => {
                    util::log("warn", &format!("export overshot ({size} > {limit}); re-encoding"));
                    vk = (vk * target / size * 0.97).max(100.0);
                }
                _ => break,
            }
        }
        Ok(())
    })();

    if let Err(e) = result {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    std::fs::rename(&part, &final_path).map_err(|e| format!("Couldn't save the file: {e}"))?;
    report("finish", 100.0);

    let size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
    // A copy holds its lead-in as well as the selection.
    let secs = if plan.mode == Mode::Copy { end - cut.ss } else { dur };
    let total_kbps = size as f64 * 8.0 / 1000.0 / secs;
    let audio_kbps = if audio.is_some() { plan.audio_kbps } else { 0.0 };
    let copied = req.copy_to_clipboard && crate::sys::copy_file(&final_path.to_string_lossy()).is_ok();
    Ok((
        ExportResult {
            path: final_path.to_string_lossy().into_owned(),
            file_name: final_path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            size_bytes: size,
            width: plan.width,
            height: plan.height,
            fps: plan.fps,
            video_kbps: (total_kbps - audio_kbps).max(0.0).round(),
            audio_kbps,
            duration_sec: dur,
            elapsed_sec: started.elapsed().as_secs_f64(),
            mode: if plan.mode == Mode::Copy { "copy".into() } else { "encode".into() },
            copied,
        },
        plan,
    ))
}

/// Lossless trim: every stream copied as-is, from the keyframe at or before `start`, marked to open on `start` (CopyCut).
pub fn save_trimmed_copy(tools: &Tools, clip: &Clip, start: f64, end: f64, out_dir: &Path, job: &Job) -> Result<PathBuf, String> {
    let start = start.clamp(0.0, clip.duration);
    let end = end.clamp(start, clip.duration);
    let cut = CopyCut::new(clip, start, clip_keys(tools, clip).as_deref());
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let stem = format!("{}_trim", Path::new(&clip.file_name).file_stem().unwrap_or_default().to_string_lossy());
    let out = util::unique_path(out_dir, &util::sanitize_stem(&stem), "mp4");
    let part = out.with_extension("part.mp4");
    let mut args = cut.input(clip, end);
    args.extend(["-map", "0", "-c", "copy"].map(String::from));
    args.extend(cut.output(&part));
    if let Err(e) = run_ffmpeg(tools, &args, (end - cut.ss).max(0.1), job, |_| {}) {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    std::fs::rename(&part, &out).map_err(|e| e.to_string())?;
    Ok(out)
}

/// The same cut for a clip that's trimmed itself (trim_bin.rs): a file of its own kind, with its metadata kept.
pub struct Trim {
    cut: CopyCut,
    end: f64,
    /// MP4 and MOV can say "opens `lead` seconds in". Other kinds (MKV) can't, so those keep the lead-in, up to a
    /// second or two before the In point, and the selection starts after it.
    marks: bool,
}

impl Trim {
    pub fn new(tools: &Tools, clip: &Clip, start: f64, end: f64) -> Result<Trim, String> {
        let keys = clip_keys(tools, clip).ok_or("The video's keyframes couldn't be read")?;
        let ext = Path::new(&clip.path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        Ok(Trim { cut: CopyCut::new(clip, start, Some(&keys)), end, marks: ext != "mkv" })
    }

    /// Where the In point is in the new file.
    pub fn in_t(&self) -> f64 {
        if self.marks { 0.0 } else { self.cut.lead }
    }

    /// Write it to `out`. `meta`: its BACKTRACK_META.
    pub fn run(&self, tools: &Tools, clip: &Clip, meta: &str, out: &Path, job: &Job) -> Result<(), String> {
        let mut args = self.cut.input(clip, self.end);
        args.extend(["-map", "0", "-ignore_unknown", "-c", "copy", "-metadata"].map(String::from));
        args.push(format!("BACKTRACK_META={meta}"));
        if self.marks {
            // The file's own type fields come back as metadata when a clip is copied; without this they'd pile up.
            args.extend(["-metadata", "major_brand=", "-metadata", "minor_version=", "-metadata", "compatible_brands="].map(String::from));
            args.extend(self.cut.output(out));
            if let Some(flags) = args.iter_mut().find(|a| *a == "+faststart") {
                *flags = "+faststart+use_metadata_tags".into();
            }
        } else {
            args.extend(["-avoid_negative_ts".into(), "make_zero".into(), out.to_string_lossy().into_owned()]);
        }
        run_ffmpeg(tools, &args, (self.end - self.cut.ss).max(0.1), job, |_| {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::AudioTrack;

    fn rl_clip() -> Clip {
        Clip {
            id: "x".into(), path: "x.mp4".into(), file_name: "x.mp4".into(), game: "Rocket League".into(),
            game_id: "rocket-league".into(), game_icon: None, recorded_at: 0, duration: 58.333, size_bytes: 194_674_943,
            width: 1920, height: 1080, fps: 60.0, video_kbps: 26104.0,
            audio_tracks: (0..3).map(|i| AudioTrack { index: i, name: format!("T{i}"), channels: 2 }).collect(),
            thumb: None, fav: false, edits: None, exports: vec![], source: "gg".into(), modified: 0, trimmed: None,
        }
    }

    /// The plan when all that's known is the clip's average bitrate.
    fn plan_avg(c: &Clip, dur: f64, preset: &str, limit: Option<f64>, frame: Frame, crop_h: f64) -> Plan {
        plan(Way::Usual, c, dur, copy_bytes(c, 0.0, dur, None), preset, limit, frame, crop_h)
    }

    #[test]
    fn ladder_matches_the_ui() {
        let c = rl_clip();
        let p = plan_avg(&c, 24.0, "custom", Some(10.0), Frame::Original, 1.0);
        assert_eq!(p.mode, Mode::Encode);
        assert_eq!((p.width, p.height, p.fps), (1280, 720, 60)); // 24 s → ≈3.0 Mbps → 720p60
        let p = plan_avg(&c, 58.0, "custom", Some(10.0), Frame::Original, 1.0);
        assert_eq!((p.width, p.height, p.fps), (854, 480, 30)); // 58 s → ≈1.2 Mbps → 480p30
        assert_eq!(p.audio_kbps, 96.0);
        let p = plan_avg(&c, 10.0, "custom", Some(10.0), Frame::Original, 1.0);
        assert_eq!((p.width, p.height, p.fps), (1920, 1080, 60));
        let p = plan_avg(&c, 24.0, "custom", Some(10.0), Frame::Vertical, 1.0);
        assert_eq!((p.width, p.height), (720, 1280));
        let p = plan_avg(&c, 2.0, "custom", Some(10.0), Frame::Original, 1.0);
        assert_eq!(p.mode, Mode::Copy);
        let p = plan_avg(&c, 24.0, "orig", None, Frame::Original, 1.0);
        assert_eq!(p.mode, Mode::Copy);
    }

    /// Discord's free tier (the d20 preset, and any request without a limit) is 20 MB: the same 24 s gets twice the
    /// budget it had at 10 MB, which lifts it from 720p60 to 1080p60.
    #[test]
    fn discord_free_is_20_mb() {
        let c = rl_clip();
        for p in [plan_avg(&c, 24.0, "d20", Some(20.0), Frame::Original, 1.0), plan_avg(&c, 24.0, "d20", None, Frame::Original, 1.0)] {
            assert_eq!(p.target_bytes, Some(20.0 * 0.95 * 1e6));
            assert_eq!(p.limit_bytes, Some(20e6));
            assert_eq!((p.width, p.height, p.fps), (1920, 1080, 60)); // 24 s → ≈6.2 Mbps → 1080p60
        }
    }

    /// The faster way (experimental) counts Discord's limits in MiB and uses more of them. A custom size may be for a
    /// site that counts 1,000,000 bytes to the megabyte, so it never goes over that. The UI's capOf is the same rule.
    #[test]
    fn the_faster_way_uses_discords_whole_limit() {
        let (c, f) = (rl_clip(), Way::Faster);
        let p = |preset, mb| plan(f, &c, 24.0, copy_bytes(&c, 0.0, 24.0, None), preset, Some(mb), Frame::Original, 1.0);
        assert_eq!((p("d20", 20.0).limit_bytes, p("d20", 20.0).target_bytes), (Some(20_971_520.0), Some(20_971_520.0 * 0.98)));
        assert_eq!((p("custom", 20.0).limit_bytes, p("custom", 20.0).target_bytes), (Some(20e6), Some(19.6e6)));
        assert_eq!((f.limit_bytes("d50", 50.0), f.limit_bytes("d500", 500.0)), (52_428_800.0, 524_288_000.0));
        assert_eq!(Way::Usual.limit_bytes("d50", 50.0), 50e6);
    }

    /// The usual way runs exactly what 0.7.1 ran: nothing of the experiment gets in while it's off.
    #[test]
    fn the_usual_way_has_not_changed() {
        let logs = PassLogs("L".into());
        let usual = "-c:v libx264 -preset medium -profile:v high -b:v 5000k -maxrate 8000k -bufsize 10000k -passlogfile L";
        assert_eq!(x264(Way::Usual, 5000.0, &logs).join(" "), usual);
        let args = |way| FirstPass::new(way, &rl_clip(), 1.0, 2.0, "[0:v]null[vout]".into(), 5000.0).args(&logs).join(" ");
        assert_eq!(args(Way::Usual), format!("-y -ss 1.000 -i x.mp4 -t 2.000 -filter_complex [0:v]null[vout] -map [vout] -an {usual} -pass 1 -f null NUL"));
        assert!(args(Way::Faster).contains("-preset fast") && args(Way::Faster).contains("lookahead-threads="));
        // cmd.exe stands in for ffmpeg, and fails: the usual way doesn't try a second time.
        let ran = std::cell::Cell::new(0);
        let make = || {
            ran.set(ran.get() + 1);
            let mut c = Command::new("cmd.exe");
            c.args(["/C", "exit 1", "&"]);
            c
        };
        assert!(run_pass(Way::Usual, make, &[], 1.0, &Job::default(), |_| {}).is_err() && ran.get() == 1);
    }

    /// If a pass fails while the graphics card reads the clip, it's run again with the CPU reading it, and that's how
    /// it stays. A pass that was cancelled isn't run again.
    #[test]
    fn a_pass_that_fails_is_run_again_without_the_graphics_card() {
        let cmd = PathBuf::from(std::env::var_os("ComSpec").unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".into()));
        let (ran, cpu) = (std::cell::RefCell::new(Vec::new()), AtomicBool::new(false));
        // cmd.exe stands in for ffmpeg: `/C exit N` ends at once, and ignores the arguments that follow.
        let go = |codes: &[i32], job: &Job| {
            ran.borrow_mut().clear();
            let make = || {
                let mut c = Command::new(&cmd);
                let code = codes[ran.borrow().len()];
                ran.borrow_mut().push(code);
                c.args(["/C", &format!("exit {code}"), "&"]);
                c
            };
            pass_or_again(&cpu, make, &[], 1.0, job, |_| {})
        };
        assert!(go(&[1, 1], &Job::default()).is_err(), "both failed: it wasn't the graphics card");
        assert!(ran.borrow().len() == 2 && !cpu.load(Ordering::SeqCst));
        assert!(go(&[1, 0], &Job::default()).is_ok());
        assert!(ran.borrow().len() == 2 && cpu.load(Ordering::SeqCst));
        assert!(go(&[0], &Job::default()).is_ok(), "the CPU straight away");
        cpu.store(false, Ordering::SeqCst);
        let job = Job::default();
        job.cancel();
        assert_eq!(go(&[1, 0], &job), Err("cancelled".into()));
        assert!(ran.borrow().len() <= 1);
    }

    /// An ultrawide clip (3440×1440) exports whole in its own 21:9 shape, or as a 16:9 crop placed over the
    /// game (here a quarter of the way across), which is never a plain copy. A 16:9 clip has nothing to crop.
    #[test]
    fn ultrawide_clips_export_whole_or_as_a_16_9_crop() {
        let uw = Clip { width: 3440, height: 1440, ..rl_clip() };
        assert_eq!(Frame::of("16:9", &uw), Frame::Wide);
        assert_eq!(Frame::of("original", &uw), Frame::Original);
        assert_eq!(Frame::of("9:16", &uw), Frame::Vertical);
        assert_eq!(Frame::of("16:9", &rl_clip()), Frame::Original, "a 16:9 clip is 16:9 already");
        assert_eq!(Frame::of("16:9", &Clip { width: 2560, height: 1080, ..rl_clip() }), Frame::Wide);

        let p = plan_avg(&uw, 24.0, "custom", Some(10.0), Frame::Original, 1.0);
        assert_eq!((p.width, p.height), (1720, 720));
        let p = plan_avg(&uw, 24.0, "custom", Some(10.0), Frame::Wide, 1.0);
        assert_eq!((p.width, p.height, p.mode), (1280, 720, Mode::Encode));
        let p = plan_avg(&uw, 2.0, "custom", Some(10.0), Frame::Wide, 1.0);
        assert_eq!(p.mode, Mode::Encode, "small enough to copy, but a crop has to be encoded");
        let chain = video_chain(&uw, &p, Frame::Wide, Crop::new(0.25, 0.5, 1.0));
        assert!(
            chain.starts_with("[0:v:0]crop=w=trunc(ih*1.0000*16/9/2)*2:h=trunc(ih*1.0000/2)*2:x=(iw-ow)*0.2500:y=(ih-oh)*0.5000,scale="),
            "{chain}"
        );
        let chain = video_chain(&uw, &plan_avg(&uw, 24.0, "custom", Some(10.0), Frame::Original, 1.0), Frame::Original, Crop::new(0.25, 0.5, 1.0));
        assert!(!chain.contains("crop"), "{chain}");
    }

    /// A game in a window on half an ultrawide screen (1720 of 3440 px) is framed by a smaller crop, which can sit
    /// anywhere. The export is never taller than the part it keeps (no upscaling), and a crop never gets smaller
    /// than 30% of the height or outside the frame.
    #[test]
    fn a_smaller_crop_frames_a_game_in_a_window() {
        let uw = Clip { width: 3440, height: 1440, ..rl_clip() };
        // 1720 px wide at 16:9 is 967.5 px tall: 0.672 of 1440
        let p = plan_avg(&uw, 10.0, "custom", Some(10.0), Frame::Wide, 0.672);
        assert_eq!((p.width, p.height), (1720, 968), "1080p tier, but only 968 px tall to keep");
        let p = plan_avg(&uw, 24.0, "custom", Some(10.0), Frame::Wide, 0.672);
        assert_eq!((p.width, p.height), (1280, 720));
        let chain = video_chain(&uw, &p, Frame::Wide, Crop::new(0.0, 0.5, 0.672));
        assert!(chain.contains("crop=w=trunc(ih*0.6720*16/9/2)*2:h=trunc(ih*0.6720/2)*2:x=(iw-ow)*0.0000:y=(ih-oh)*0.5000"), "{chain}");
        assert_eq!(Crop::new(-1.0, 7.0, 0.05), Crop { x: 0.0, y: 1.0, h: MIN_CROP_H });
        assert_eq!(Crop::new(f64::NAN, 0.2, f64::NAN), Crop { x: 0.5, y: 0.2, h: 1.0 });
    }

    /// The clip that showed it: 61 s averaging 11.3 Mbps, quiet for 30 s and then 20 Mbps. 7.4 s of the action was
    /// taken for 10.7 MB and copied, at 21.5 MB. The quiet half was taken for 43 MB and encoded for nothing.
    #[test]
    fn a_part_is_sized_by_its_own_bytes_not_the_clips_average() {
        let c = Clip { duration: 61.0, size_bytes: 89_000_000, video_kbps: 11_300.0, ..rl_clip() };
        let times: Vec<f64> = (0..61).map(|s| s as f64 + 0.309).collect();
        let bytes: Vec<u64> = (0..61).map(|s| if s < 30 { 375_000 } else { 2_560_000 }).collect();
        let keys = Keyframes { times, bytes };
        let planned = |start: f64, end: f64| plan(Way::Usual, &c, end - start, copy_bytes(&c, start, end, Some(&keys)), "d20", Some(20.0), Frame::Original, 1.0);

        let mb = copy_bytes(&c, 49.218, 56.633, Some(&keys)) / 1e6;
        assert!((21.3..21.7).contains(&mb), "{mb}");
        let p = planned(49.218, 56.633);
        assert_eq!((p.mode, p.width, p.height, p.fps), (Mode::Encode, 1920, 1080, 60));
        assert_eq!(planned(0.0, 29.0).mode, Mode::Copy, "12 MB of quiet fits as it is");
        assert_eq!(plan_avg(&c, 7.4, "d20", Some(20.0), Frame::Original, 1.0).mode, Mode::Copy, "the average got it wrong");
    }

    #[test]
    fn a_copy_is_cut_on_a_keyframe_and_opens_on_the_in_point() {
        let c = rl_clip();
        let keys = Keyframes { times: vec![0.309333, 1.309333, 2.309333], bytes: vec![1, 1, 1] };
        let cut = CopyCut::new(&c, 2.2, Some(&keys));
        assert!((cut.ss - 1.310333).abs() < 1e-9 && (cut.lead - 0.889667).abs() < 1e-9, "{cut:?}");
        assert_eq!(cut.input(&c, 5.0)[1..3], ["-ss", "1.310333"]);
        assert_eq!(cut.output(Path::new("o.mp4"))[..4], ["-output_ts_offset", "-0.889667", "-avoid_negative_ts", "disabled"]);
        // On a keyframe (rounded to the millisecond, so a hair before it): no lead-in, nothing to mark.
        let cut = CopyCut::new(&c, 2.309, Some(&keys));
        assert!((cut.ss - 2.310333).abs() < 1e-9 && cut.lead == 0.0, "{cut:?}");
        assert_eq!(cut.output(Path::new("o.mp4"))[..2], ["-avoid_negative_ts", "make_zero"]);
        // Before the first picture, or with no keyframes to go by: from the In point itself.
        assert_eq!(CopyCut::new(&c, 0.0, Some(&keys)), CopyCut { ss: 0.0, lead: 0.0 });
        assert_eq!(CopyCut::new(&c, 2.2, None), CopyCut { ss: 2.2, lead: 0.0 });
    }

    /// Real exports of a real (made up) clip: still for 6 s, then 6 s of noise. The picture's brightness is the time.
    #[test]
    fn exports_fit_and_open_on_the_in_point() {
        let Some(tools) = crate::ffmpeg::locate() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let dir = temp_dir("export");
        let src = dir.join("src.mp4");
        let made = tools
            .ffmpeg_cmd()
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("color=c=black:s=320x180:r=60:d=12,format=yuv420p,geq=lum='16+floor(T*10)*1.5':cb=128:cr=128,noise=alls=40:allf=t:enable='gte(t,6)'")
            .args(["-f", "lavfi", "-i", "sine=f=440:r=48000:d=12", "-map", "0:v", "-map", "1:a", "-map", "1:a"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-crf", "20", "-g", "60", "-keyint_min", "60", "-sc_threshold", "0", "-c:a", "aac"])
            .arg(&src)
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let size = std::fs::metadata(&src).unwrap().len();
        let clip = |id: &str| Clip {
            id: format!("{id}-{}", std::process::id()), path: src.to_string_lossy().into_owned(), file_name: "src.mp4".into(), duration: 12.0,
            size_bytes: size, width: 320, height: 180, fps: 60.0, video_kbps: size as f64 * 8.0 / 12_000.0 - 140.0,
            audio_tracks: (0..2).map(|i| AudioTrack { index: i, name: format!("T{i}"), channels: 1 }).collect(), ..rl_clip()
        };
        let job = Job::default();
        let run = |tools: &Tools, clip: &Clip, start: f64, end: f64, limit: f64| {
            let req = ExportRequest {
                clip_id: clip.id.clone(), start, end, preset: "custom".into(), limit_mb: Some(limit), canvas: "original".into(),
                crop_x: 0.5, crop_y: 0.5, crop_h: 1.0, tracks: vec![], file_name: String::new(), copy_to_clipboard: false,
            };
            export(&ExportCtx { tools, clip, out_dir: dir.clone(), job: &job, way: Way::Usual, ahead: None }, &req, |_| {}).unwrap().0
        };
        // Opens on `start`: the first picture is that moment's, and picture and sound both last as long as the selection.
        let opens_on = |path: &str, start: f64, dur: f64| {
            let f = tools.ffmpeg_cmd().args(["-v", "error", "-i", path, "-map", "0:v:0", "-frames:v", "1", "-pix_fmt", "yuv420p", "-f", "rawvideo", "-"]).output().unwrap();
            let luma = f.stdout[..320 * 180].iter().map(|b| *b as f64).sum::<f64>() / (320.0 * 180.0);
            assert!((luma - (16.0 + (start * 10.0).floor() * 1.5)).abs() < 1.0, "first picture is from {:.1} s, not {start}", (luma - 16.0) / 15.0);
            let p = tools.ffprobe_cmd().args(["-v", "error", "-show_entries", "stream=start_time,duration", "-of", "csv=p=0", path]).output().unwrap();
            let text = String::from_utf8_lossy(&p.stdout).into_owned();
            assert!(text.lines().count() >= 2, "{text}");
            for l in text.lines() {
                let (s, d) = l.trim().split_once(',').unwrap();
                assert!(s.parse::<f64>().unwrap().abs() < 0.04 && (d.parse::<f64>().unwrap() - dur).abs() < 0.08, "start,duration {l} for {dur} s");
            }
        };

        // The limit sits between what the average says 3.3 s of the busy half takes and what it really takes.
        let c = clip("sized");
        let guess = copy_bytes(&c, 7.75, 11.05, None) / 1e6;
        let limit = guess * 1.25;
        let r = run(&tools, &c, 7.75, 11.05, limit);
        assert_eq!(r.mode, "encode");
        assert!(r.size_bytes as f64 <= limit * 1e6, "{} bytes, over {limit} MB", r.size_bytes);
        let r = run(&tools, &c, 1.75, 5.05, limit);
        assert_eq!(r.mode, "copy", "the quiet half fits as it is");
        assert!(r.size_bytes as f64 <= limit * 1e6);
        opens_on(&r.path, 1.75, 3.3);
        let trimmed = save_trimmed_copy(&tools, &c, 1.75, 5.05, &dir, &job).unwrap();
        opens_on(&trimmed.to_string_lossy(), 1.75, 3.3);

        // Keyframes that can't be read leave only the average, which picks a copy. It comes out too big, so it's encoded.
        let no_probe = Tools { ffmpeg: tools.ffmpeg.clone(), ffprobe: dir.join("missing.exe") };
        let r = run(&no_probe, &clip("guessed"), 7.75, 11.05, limit);
        assert_eq!(r.mode, "encode");
        assert!(r.size_bytes as f64 <= limit * 1e6, "{} bytes, over {limit} MB", r.size_bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mix_graph() {
        let c = rl_clip();
        let g = audio_graph(&c, &[
            TrackMix { index: 0, volume: 1.0, muted: false },
            TrackMix { index: 1, volume: 0.8, muted: false },
            TrackMix { index: 2, volume: 0.7, muted: true },
        ]).unwrap();
        assert_eq!(g, "[0:a:0]volume=1.000[a0];[0:a:1]volume=0.800[a1];[a0][a1]amix=inputs=2:normalize=0:dropout_transition=0[aout]");
        assert!(audio_graph(&c, &[TrackMix { index: 0, volume: 0.0, muted: false }]).is_none());
    }

    /// A throwaway folder for one test, under the system temp folder.
    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bt-{name}-{}-{}", std::process::id(), util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// An export's two-pass logs (several MB each) go when it ends, however it ends: before, a cancelled or failed
    /// export left them in the cache for good. Another export's logs stay.
    #[test]
    fn pass_logs_are_deleted_when_the_export_ends() {
        let dir = temp_dir("passlog");
        let prefix = dir.join("job1").to_string_lossy().into_owned();
        for suffix in PASSLOG_SUFFIXES {
            std::fs::write(format!("{prefix}{suffix}"), b"x").unwrap();
        }
        let other = dir.join("job2-0.log");
        std::fs::write(&other, b"x").unwrap();
        // Ended early, e.g. cancelled in pass 1, which writes only some of them.
        let early = dir.join("job3").to_string_lossy().into_owned();
        std::fs::write(format!("{early}-0.log.temp"), b"x").unwrap();
        // Like export's encode step, returning early with an error.
        fn cancelled(prefixes: [&str; 2]) -> Result<(), String> {
            let _logs = prefixes.map(|p| PassLogs(p.to_string()));
            Err("cancelled".into())
        }
        assert!(cancelled([&prefix, &early]).is_err());
        for suffix in PASSLOG_SUFFIXES {
            assert!(!Path::new(&format!("{prefix}{suffix}")).exists(), "{suffix} left behind");
        }
        assert!(!Path::new(&format!("{early}-0.log.temp")).exists());
        assert!(other.exists(), "another export's log was deleted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two-pass logs left by older versions or a crash are deleted at startup once they're old; a running export's
    /// fresh ones are kept.
    #[test]
    fn stale_pass_logs_are_cleaned_and_fresh_ones_kept() {
        let dir = temp_dir("stale");
        let (old, fresh) = (dir.join("job1-0.log.mbtree"), dir.join("job2-0.log"));
        std::fs::write(&old, b"x").unwrap();
        std::fs::write(&fresh, b"x").unwrap();
        let two_hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(two_hours_ago).unwrap();
        remove_stale(&dir, 3600);
        assert!(!old.exists(), "a two-hour-old log was kept");
        assert!(fresh.exists(), "a fresh log was deleted");
        remove_stale(&dir.join("missing"), 3600); // no folder yet: nothing to do
        let _ = std::fs::remove_dir_all(&dir);
    }
}
