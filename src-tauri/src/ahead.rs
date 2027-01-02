//! An export's first pass, made before anyone presses Export (experimental: Settings > Experimental > Faster exports).
//!
//! x264 goes through a selection twice, and the first time it only looks: about a third of an export's time. What it
//! finds depends on the selection, not on when it's done, so the editor asks for it once the selection has settled
//! (`prepare_export`), and the export then has only the second pass left. It's the same pass with the same settings, so
//! it finds the same.
//!
//! It must never get in the way. It runs at the lowest priority, and stops when the selection changes, when a game
//! comes to the front, and before anything moves or deletes a clip's file. There's one at a time. If it stopped or
//! failed, the export makes its own.

use crate::export::{self, Job, PassLogs, Way};
use crate::ffmpeg::Tools;
use crate::library::Clip;
use crate::{util, winutil};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Everything a first pass depends on: two that are equal find the same.
#[derive(Clone, PartialEq, Debug)]
pub struct FirstPass {
    way: Way,
    path: String,
    /// The file's size and time: a trimmed or restored clip keeps its name.
    version: (u64, u64),
    start: f64,
    dur: f64,
    /// The crop, size and frame rate, as FFmpeg's filters.
    chain: String,
    kbps: f64,
}

impl FirstPass {
    pub fn new(way: Way, clip: &Clip, start: f64, dur: f64, chain: String, kbps: f64) -> FirstPass {
        FirstPass { way, path: clip.path.clone(), version: (clip.size_bytes, clip.modified), start, dur, chain, kbps }
    }

    pub(crate) fn args(&self, logs: &PassLogs) -> Vec<String> {
        let mut a: Vec<String> = vec!["-y".into(), "-ss".into(), format!("{:.3}", self.start), "-i".into(), self.path.clone()];
        a.extend(["-t".into(), format!("{:.3}", self.dur), "-filter_complex".into(), self.chain.clone()]);
        a.extend(["-map", "[vout]", "-an"].map(String::from));
        a.extend(export::x264(self.way, self.kbps, logs));
        if self.way == Way::Faster {
            // This pass mostly waits for x264's look-ahead (deciding frame types), which gets few threads by default: 6
            // to 10% of its time on 16 threads. 16 is x264's most.
            let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(16);
            a.extend(["-x264-params".into(), format!("lookahead-threads={threads}")]);
        }
        a.extend(["-pass", "1", "-f", "null", "NUL"].map(String::from));
        a
    }

    pub fn run(&self, cmd: impl Fn() -> Command, logs: &PassLogs, job: &Job, on_frac: impl FnMut(f64)) -> Result<(), String> {
        export::run_pass(self.way, cmd, &self.args(logs), self.dur, job, on_frac)
    }
}

/// One first pass being made, or made. Its logs are deleted when nobody has it any more.
pub struct Work {
    of: FirstPass,
    logs: PassLogs,
    job: Job,
    /// An export is waiting for it, so it's no longer something to do quietly.
    wanted: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    fraction: f64,
    /// Set at its end: whether it can be used.
    made: Option<bool>,
}

impl Work {
    pub fn logs(&self) -> &PassLogs {
        &self.logs
    }

    /// How much of it is done, 0..1.
    pub fn fraction(&self) -> f64 {
        self.state.lock().unwrap().fraction
    }

    fn made(&self) -> Option<bool> {
        self.state.lock().unwrap().made
    }

    fn run(&self, tools: &Tools) {
        let started = Instant::now();
        let r = self.of.run(|| tools.ffmpeg_idle_cmd(), &self.logs, &self.job, |f| {
            self.state.lock().unwrap().fraction = f;
            self.changed.notify_all();
            if self.wanted.load(Ordering::SeqCst) {
                self.hurry();   // again: FFmpeg may not have been there yet when the export asked for it
            } else if !cfg!(test) && winutil::game_in_front() {
                self.job.cancel();
            }
        });
        match &r {
            Ok(()) => util::log("info", &format!("first pass of {:.1} s made ahead in {:.1}s", self.of.dur, started.elapsed().as_secs_f64())),
            Err(e) if e != "cancelled" => util::log("warn", "the first pass couldn't be made ahead"),
            Err(_) => {}
        }
        let mut s = self.state.lock().unwrap();
        s.made = Some(r.is_ok());
        if r.is_ok() {
            s.fraction = 1.0;
        }
        self.changed.notify_all();
    }

    /// An export is waiting for it now.
    fn hurry(&self) {
        self.wanted.store(true, Ordering::SeqCst);
        if let Some(child) = self.job.child.lock().unwrap().as_ref() {
            winutil::raise_to_below_normal(child);
        }
    }

    /// Wait for the rest of it, for the export `job`, reporting how far it is. An error means it can't be used: it
    /// failed, or one of the two was cancelled.
    pub fn finish(&self, job: &Job, mut on_frac: impl FnMut(f64)) -> Result<(), String> {
        let mut s = self.state.lock().unwrap();
        loop {
            match s.made {
                Some(true) => return Ok(()),
                Some(false) => return Err("the first pass made ahead can't be used".into()),
                None => {}
            }
            if job.cancel.load(Ordering::SeqCst) {
                drop(s);
                self.job.cancel();
                return Err("cancelled".into());
            }
            let f = s.fraction;
            drop(s);
            on_frac(f);
            s = self.state.lock().unwrap();
            if s.made.is_none() {
                s = self.changed.wait_timeout(s, Duration::from_millis(100)).unwrap().0;
            }
        }
    }

    /// Stop it if it's still going, and wait until FFmpeg has let go of the clip.
    fn stop(&self) {
        if self.made().is_some() {
            return;
        }
        self.job.cancel();
        let s = self.state.lock().unwrap();
        let _ = self.changed.wait_timeout_while(s, Duration::from_secs(5), |s| s.made.is_none());
    }
}

/// The first pass made ahead: the last one asked for.
#[derive(Default)]
pub struct Ahead {
    now: Mutex<Now>,
}

#[derive(Default)]
struct Now {
    work: Option<Arc<Work>>,
    /// How many are about to move or delete clips (`hold`).
    held: usize,
    /// Counts what was asked for, so that an answer that took longer to work out doesn't replace a newer one.
    turn: u64,
}

impl Ahead {
    /// Something else is wanted from now on. Take a turn first, work out what, then `start` it with that turn.
    pub fn turn(&self) -> u64 {
        let mut now = self.now.lock().unwrap();
        now.turn += 1;
        now.turn
    }

    /// Make `of` now, in the background, unless someone took a turn since. If it's the one there already, that goes on;
    /// any other stops. None: just stop.
    pub fn start(&self, turn: u64, tools: &Tools, of: Option<FirstPass>) {
        let mut now = self.now.lock().unwrap();
        if now.turn != turn {
            return;
        }
        if let (Some(w), Some(of)) = (&now.work, &of) {
            if w.of == *of && w.made() != Some(false) {
                return;
            }
        }
        if let Some(w) = now.work.take() {
            w.job.cancel();
        }
        let Some(of) = of.filter(|_| now.held == 0) else { return };
        let work = Arc::new(Work {
            of,
            logs: PassLogs::new(),
            job: Job::default(),
            wanted: AtomicBool::new(false),
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        now.work = Some(work.clone());
        let tools = tools.clone();
        std::thread::spawn(move || work.run(&tools));
    }

    /// The first pass `of`, made or on its way, for an export that needs it now. Any other stops: the export needs the CPU.
    pub fn take(&self, of: &FirstPass) -> Option<Arc<Work>> {
        let mut now = self.now.lock().unwrap();
        now.turn += 1;
        match &now.work {
            Some(w) if w.of == *of && w.made() != Some(false) => {
                w.hurry();
                Some(w.clone())
            }
            Some(w) => {
                w.job.cancel();
                now.work = None;
                None
            }
            None => None,
        }
    }

    /// Stop, and start nothing while the returned Hold is there: a file FFmpeg is reading can't be moved or deleted.
    pub fn hold(&self) -> Hold<'_> {
        let work = {
            let mut now = self.now.lock().unwrap();
            now.held += 1;
            now.work.clone()
        };
        if let Some(w) = work {
            w.stop();
        }
        Hold(self)
    }

    /// The app is ending: stop for good, and leave no logs behind.
    pub fn quit(&self) {
        std::mem::forget(self.hold());
        self.now.lock().unwrap().work = None;
    }
}

pub struct Hold<'a>(&'a Ahead);

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.0.now.lock().unwrap().held -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::export::{export, first_pass, ExportCtx, ExportRequest};
    use crate::library::AudioTrack;
    use std::path::{Path, PathBuf};

    /// A made-up clip, 1280×720 at 60 fps and busy, so that a first pass of it takes a moment.
    fn clip(tools: &Tools, dir: &Path, secs: u32) -> Clip {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("src.mp4");
        let made = tools
            .ffmpeg_cmd()
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=s=1280x720:r=60:d={secs},noise=alls=20:allf=t")])
            .args(["-f", "lavfi", "-i", &format!("sine=f=440:r=48000:d={secs}"), "-c:v", "libx264", "-preset", "ultrafast", "-b:v", "20M"])
            .args(["-pix_fmt", "yuv420p", "-c:a", "aac"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let size_bytes = std::fs::metadata(&path).unwrap().len();
        Clip {
            id: path.to_string_lossy().into_owned(), path: path.to_string_lossy().into_owned(), file_name: "src.mp4".into(), game: "G".into(),
            game_id: "g".into(), game_icon: None, recorded_at: 0, duration: secs as f64, size_bytes, width: 1280, height: 720, fps: 60.0,
            video_kbps: size_bytes as f64 * 8.0 / 1000.0 / secs as f64, audio_tracks: vec![AudioTrack { index: 0, name: "T".into(), channels: 1 }],
            thumb: None, name: None, fav: false, edits: None, exports: vec![], source: "gg".into(), modified: 0, trimmed: None,
        }
    }

    fn request(c: &Clip, start: f64, end: f64, limit: f64) -> ExportRequest {
        ExportRequest {
            clip_id: c.id.clone(), start, end, preset: "custom".into(), limit_mb: Some(limit), canvas: "original".into(), crop_x: 0.5, crop_y: 0.5,
            crop_h: 1.0, tracks: vec![], file_name: String::new(), copy_to_clipboard: false,
        }
    }

    fn folder(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("bt-ahead-{name}-{}-{}", std::process::id(), util::now_ms()))
    }

    fn log_files(w: &Work) -> usize {
        let p = PathBuf::from(w.args_prefix());
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        std::fs::read_dir(p.parent().unwrap()).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with(&name)).count()
    }

    impl Work {
        /// Where its logs are, from the arguments FFmpeg gets.
        fn args_prefix(&self) -> String {
            let a = self.of.args(&self.logs);
            a[a.iter().position(|x| x == "-passlogfile").unwrap() + 1].clone()
        }
    }

    /// The same export with and without its first pass made ahead: every frame gets the same type (which the first pass
    /// decides), and only the second pass is left to do. Exporting it again uses it again. The files themselves are never
    /// the same to the byte: with a maximum bitrate and more than one thread, x264 makes another one every time.
    #[test]
    fn an_export_uses_it_and_comes_out_the_same() {
        let Some(tools) = crate::ffmpeg::locate() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let dir = folder("same");
        let c = clip(&tools, &dir, 4);
        let req = request(&c, 0.5, 3.5, 1.5);
        let (ahead, job) = (Ahead::default(), Job::default());
        let run = |ahead: Option<&Ahead>| {
            let mut seen = Vec::new();
            let r = export(&ExportCtx { tools: &tools, clip: &c, out_dir: dir.clone(), job: &job, way: Way::Faster, ahead }, &req, |p| seen.push(p)).unwrap().0;
            assert_eq!(r.mode, "encode");
            assert!(r.size_bytes <= 1_500_000, "{} bytes", r.size_bytes);
            let v = tools.ffprobe_cmd().args(["-v", "error", "-select_streams", "v", "-show_entries", "frame=pict_type", "-of", "csv=p=0", &r.path]).output().unwrap();
            let types: String = String::from_utf8_lossy(&v.stdout).chars().filter(|c| "IPB".contains(*c)).collect();
            (types, seen)
        };
        let (plain, seen) = run(None);
        assert!(plain.len() == 90 && plain.contains('B') && seen[0].percent == 0.0, "3 s at 30 fps: {plain}");

        let first = first_pass(&tools, &c, &req).expect("too big to copy");
        ahead.start(ahead.turn(), &tools, Some(first.clone()));
        ahead.take(&first).unwrap().finish(&job, |_| {}).unwrap();
        for _ in 0..2 {
            let (types, seen) = run(Some(&ahead));
            assert_eq!(types, plain);
            assert!(seen.iter().all(|p| p.percent >= 30.0), "the first pass was made again: {:?}", seen[0]);
        }

        // Another selection: nothing was made for it, so the export makes its own, and the old one is dropped.
        let w = ahead.take(&first).unwrap();
        assert!(log_files(&w) >= 2);
        let other = first_pass(&tools, &c, &request(&c, 0.0, 3.0, 1.5)).unwrap();
        assert!(ahead.take(&other).is_none() && ahead.take(&first).is_none());
        let gone = w.args_prefix();
        drop(w);
        assert!(!Path::new(&format!("{gone}-0.log")).exists(), "its logs are deleted with it");
        // What's copied as it is has no first pass.
        assert!(first_pass(&tools, &c, &request(&c, 0.0, 1.0, 100.0)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new selection stops the last one's. Before a clip is moved or deleted, FFmpeg lets go of it, and nothing starts
    /// until that's done. An export that was waiting for a stopped one makes its own.
    #[test]
    fn it_stops_for_a_new_selection_and_lets_go_of_the_clip() {
        let Some(tools) = crate::ffmpeg::locate() else {
            eprintln!("skipped: no ffmpeg");
            return;
        };
        let dir = folder("stop");
        let c = clip(&tools, &dir, 20);
        let (ahead, job) = (Ahead::default(), Job::default());
        let of = |start: f64| first_pass(&tools, &c, &request(&c, start, 20.0, 5.0));
        let started = |w: &Work| {
            for _ in 0..200 {
                if w.job.child.lock().unwrap().is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("it didn't start");
        };
        ahead.start(ahead.turn(), &tools, of(0.0));
        let a = ahead.now.lock().unwrap().work.clone().unwrap();
        started(&a);
        ahead.start(ahead.turn(), &tools, of(0.0));
        assert!(Arc::ptr_eq(&a, ahead.now.lock().unwrap().work.as_ref().unwrap()), "the same selection goes on");
        let late = ahead.turn();
        ahead.turn();
        ahead.start(late, &tools, None);
        assert!(a.made().is_none() && !a.job.cancel.load(Ordering::SeqCst), "someone asked for something newer");
        ahead.start(ahead.turn(), &tools, of(0.1));
        assert!(a.finish(&job, |_| {}).is_err(), "a new selection stops the old one");

        let b = ahead.now.lock().unwrap().work.clone().unwrap();
        started(&b);
        let hold = ahead.hold();
        assert!(b.made() == Some(false) && b.job.child.lock().unwrap().is_none());
        let moved = dir.join("moved.mp4");
        std::fs::rename(&c.path, &moved).expect("the clip is free");
        std::fs::rename(&moved, &c.path).unwrap();
        ahead.start(ahead.turn(), &tools, of(0.2));
        assert!(ahead.now.lock().unwrap().work.is_none(), "nothing starts while it's held");
        drop(hold);
        ahead.start(ahead.turn(), &tools, of(0.2));
        let w = ahead.take(&of(0.2).unwrap()).expect("and then it does");
        // Cancelling the export that waits for it stops it too.
        started(&w);
        job.cancel();
        assert_eq!(w.finish(&job, |_| {}), Err("cancelled".into()));
        w.stop();
        drop((a, b, w, ahead));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
