//! Backtrack's own screen recorder (experimental: Settings > Experimental).
//!
//! It does what recorder.rs otherwise has ffmpeg do, and only that: capture a monitor, encode it as H.264 on the
//! graphics card, encode the three audio pipes as AAC, and write it all to stdout as an MPEG-TS stream. The stream is
//! the same kind, so everything after it (the ring buffer, saving, restarting) doesn't know the difference.
//!
//! It runs as a process of its own, like ffmpeg: Backtrack starts its own program again with [`FLAG`]. A graphics
//! driver that crashes takes the recording down, not the app.
//!
//! screen.rs → convert.rs → encode/ → mixer.rs → ts.rs, with pace.rs choosing the frames and aac.rs doing the sound.

mod aac;
mod convert;
mod device;
mod encode;
mod foundation;
mod h264;
mod mixer;
mod pace;
mod screen;
mod ts;

use convert::Converter;
use device::{Adapter, Device, Vendor};
use encode::{Encoder, Video};
use mixer::Mixer;
use pace::{Fill, Gate, Pacer, PAIR};
use screen::{Frame, Screen};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, SetThreadPriority, TerminateProcess, THREAD_PRIORITY_HIGHEST};

/// The argument that makes backtrack.exe the recorder, instead of the app.
pub const FLAG: &str = "--record-screen";
/// What the recorder says, before anything else, once it's working: this, then what it's recording with.
pub const READY: &str = "ready: ";

/// Why the recorder stopped, when that may not be its own fault (recorder.rs, give_up_on_own).
pub const MONITOR_GONE: &str = "The monitor isn't there (switched off or unplugged)";
pub const DRIVER_RESET: &str = "The graphics driver was reset";
pub const NO_CARD: &str = "Couldn't use the graphics card";
pub const CLOCK_CHANGED: &str = "The PC's clock was changed";

type Res<T> = Result<T, String>;

/// Turns a Windows error into one that says what went wrong.
fn context(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {} ({:#010X})", e.message().trim(), e.code().0)
}

/// What to record. Goes to the recorder process as arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    /// The monitor's device name (`\\.\DISPLAY1`).
    pub monitor: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    /// "auto", "amf" or "nvenc": which maker's graphics card to use.
    pub encoder: String,
    /// When the recording starts, on the wall clock: the first audio sample's time (see audio.rs).
    pub t0: SystemTime,
    /// The audio pipes: 32-bit float, stereo.
    pub audio: Vec<String>,
}

impl Job {
    pub fn to_args(&self) -> Vec<String> {
        let t0 = self.t0.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let numbers = [self.width, self.height, self.fps, self.bitrate_mbps].map(|n| n.to_string());
        [vec![FLAG.into(), self.monitor.clone()], numbers.to_vec(), vec![self.encoder.clone(), t0.to_string()], self.audio.clone()].concat()
    }

    fn from_args(args: &[String]) -> Option<Job> {
        let [flag, monitor, w, h, fps, bitrate, encoder, t0, audio @ ..] = args else { return None };
        let nanos: u64 = t0.parse().ok()?;
        Some(Job {
            monitor: (flag == FLAG).then(|| monitor.clone())?,
            width: w.parse().ok()?,
            height: h.parse().ok()?,
            fps: fps.parse().ok().filter(|f| *f > 0)?,
            bitrate_mbps: bitrate.parse().ok()?,
            encoder: encoder.clone(),
            t0: UNIX_EPOCH + Duration::from_nanos(nanos),
            audio: audio.to_vec(),
        })
    }
}

/// The recorder's process, ready to start.
pub fn command(job: &Job) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // An update replaces the file while Backtrack runs, but only as it quits. Failing that: the name it's installed as.
    let mut c = std::process::Command::new(std::env::current_exe().unwrap_or_else(|_| "backtrack.exe".into()));
    #[cfg(not(test))]
    c.args(job.to_args());
    // Under test this program is the test runner: one of its tests is the recorder then.
    #[cfg(test)]
    c.args(["--exact", "capture::tests::the_recorder_itself", "--ignored", "--nocapture"])
        .env("BACKTRACK_TEST_RECORDER", if tests::FAILS.get() == Some(tests::Fails::AtOnce) { FLAG.to_string() } else { job.to_args().join("\n") });
    #[cfg(test)]
    if tests::FAILS.get() == Some(tests::Fails::DriverReset) {
        c.env("BACKTRACK_TEST_RESET", "4");
    }
    c.creation_flags(CREATE_NO_WINDOW).stdin(std::process::Stdio::null());
    c
}

/// If this process was started as the recorder, record until it's stopped (this never returns).
pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some(FLAG) {
        record(&args);
    }
}

fn record(args: &[String]) -> ! {
    let result = Job::from_args(args).ok_or_else(|| "The recorder was started with the wrong arguments".into()).and_then(|job| {
        // Not Rust's own stdout, which looks for line breaks in everything that's written.
        use std::os::windows::io::AsHandle;
        let out = std::io::stdout().as_handle().try_clone_to_owned().map_err(|e| format!("No output: {e}"))?;
        run(&job, std::fs::File::from(out))
    });
    give_up(&result.err().unwrap_or_default())
}

/// Say why, and end this process on the spot. Tidying up first could take forever: it would go through the graphics
/// driver, which may be what broke.
fn give_up(why: &str) -> ! {
    let _ = writeln!(std::io::stderr(), "{why}");
    unsafe {
        let _ = TerminateProcess(GetCurrentProcess(), 1);
    }
    std::process::abort()
}

/// Let this thread go before a game's when they all want the processor. It only ever needs it for a moment, but then a
/// frame or a bit of sound is waiting: with every core busy, clips froze for up to a tenth of a second.
fn go_first() {
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
}

/// How many pictures there are to draw on. Some are with the encoder, some are waiting for it.
const PICTURES: usize = 12;
/// How many the encoder works on at a time: with a game keeping the graphics card busy each can take longer than a
/// frame lasts, so they have to overlap.
const AT_ONCE: usize = 3;
/// And how many it may have when it wants more than that before the first one comes out.
const AT_MOST: usize = 8;
/// This long without a sign of life means something is stuck: start over.
const STUCK: Duration = Duration::from_secs(5);
/// Setting up takes well under a second, but goes through the graphics driver, which may never answer.
const SET_UP: Duration = Duration::from_secs(20);

/// The graphics card at work, for one recording.
struct Pipeline {
    device: Device,
    screen: Screen,
    converter: Converter,
    encoder: Box<dyn Encoder>,
    name: String,
}

impl Pipeline {
    fn open(adapter: &Adapter, monitor: HMONITOR, video: Video) -> Res<Pipeline> {
        let device = Device::new(adapter)?;
        let converter = Converter::new(&device, (video.width, video.height), PICTURES)?;
        let (encoder, how) = encode::open(adapter, &device, video, &converter.textures())?;
        // Asking for no more frames than can be of use saves the graphics card copying each one of a fast screen.
        // Several times the recording's rate, so the one nearest to each slot is still there to pick.
        let screen = Screen::new(&device, monitor, video.fps * 4)?;
        Ok(Pipeline { device, screen, converter, encoder, name: format!("{how} · {}", adapter.name) })
    }

    /// On the first graphics card that can do it.
    fn on_any(job: &Job, video: Video) -> Res<Pipeline> {
        let (adapters, monitor) = device::adapters(&job.monitor)?;
        let wanted = |a: &&Adapter| match job.encoder.as_str() {
            "amf" => a.vendor == Vendor::Amd,
            "nvenc" => a.vendor == Vendor::Nvidia,
            _ => true,
        };
        let mut errors = Vec::new();
        for a in adapters.iter().filter(wanted) {
            match Pipeline::open(a, monitor, video) {
                Ok(p) => return Ok(p),
                Err(e) => errors.push(format!("{}: {e}", a.name)),
            }
        }
        Err(if errors.is_empty() { "This PC has no graphics card of the chosen kind".into() } else { errors.join("; ") })
    }
}

/// Record until something goes wrong, or this process is stopped. Says what it's recording with once it has begun.
fn run(job: &Job, out: impl Write + Send) -> Res<()> {
    let (ready, set_up) = channel::<()>();
    std::thread::spawn(move || {
        if set_up.recv_timeout(SET_UP) == Err(RecvTimeoutError::Timeout) {
            give_up("The graphics driver didn't answer");
        }
    });
    foundation::start()?;
    let video = Video { width: job.width, height: job.height, fps: job.fps, bitrate: job.bitrate_mbps * 1_000_000 };
    let Pipeline { device, screen, converter, encoder, name } = Pipeline::on_any(job, video)?;
    let audio = job.audio.iter().map(|_| aac::Aac::new()).collect::<Res<Vec<_>>>()?;
    #[cfg(test)]
    let encoder = tests::slowed_down(encoder);
    let _ = ready.send(());
    let mixer = Mutex::new(Mixer::new(out, audio.len()));
    let (work, todo) = channel();
    let (done, free) = channel();
    // The first thing to go wrong, in any of these, ends the recording. They only borrow what they work with: letting go
    // of it before saying why goes through the driver, and another thread would notice and give its own reason first.
    std::thread::scope(|s| {
        let mixer = &mixer;
        for (track, (pipe, encoder)) in job.audio.iter().zip(audio).enumerate() {
            s.spawn(move || record_sound(pipe, encoder, track, mixer).unwrap_or_else(|e| give_up(&e)));
        }
        // After a driver crash everything fails, in its own words: say what really happened.
        let (card, card2) = (device.clone(), device.clone());
        s.spawn(move || {
            let (mut encoder, todo, done) = (encoder, todo, done);
            encode_pictures(&mut *encoder, &todo, &done, mixer, video).unwrap_or_else(|e| give_up(&card.check().err().unwrap_or(e)))
        });
        let gate = Gate::new(job.fps);
        let mut camera = Camera { job, device, screen, converter, work, free, idle: (0..PICTURES).collect(), held: VecDeque::new(), gate };
        camera.film(&name).unwrap_or_else(|e| give_up(&card2.check().err().unwrap_or(e)));
    });
    Ok(())
}

/// Follows the screen, and hands the encoder a picture for each slot.
struct Camera<'a> {
    job: &'a Job,
    device: Device,
    screen: Screen,
    converter: Converter,
    work: Sender<(usize, u64)>,
    free: Receiver<usize>,
    /// Pictures nobody's using, the one used longest ago first.
    idle: VecDeque<usize>,
    /// Frames that aren't closed, the one that came last at the end.
    held: VecDeque<Frame>,
    gate: Gate,
}

impl Camera<'_> {
    /// Ends only when something goes wrong. `name`: what it's recording with.
    fn film(&mut self, name: &str) -> Res<()> {
        go_first();
        let mut pacer = Pacer::new(self.job.fps);
        let mut started = false;
        let began = Instant::now();
        let mut clock = Clock::new();
        let nap = (1.0 / self.job.fps as f64).max(0.004);
        loop {
            let now = clock.seconds_since(self.job.t0, screen::counter())?;
            self.screen.wait(self.gate.opens().map_or(nap, |at| (at - now).clamp(0.0, nap)));
            let now = clock.seconds_since(self.job.t0, screen::counter())?;
            // After the PC has slept, say: filling hours with one picture helps no one.
            if pacer.behind(now) > STUCK.as_secs_f64() {
                return Err(format!("No pictures for {:.0} s (the PC was asleep, or too busy)", pacer.behind(now)));
            }
            self.give_back(now, pacer.next());
            let mut came = Vec::new();
            self.collect(&mut clock, &mut came)?;
            if !came.is_empty() && !self.gate.one_each() {
                self.screen.wait(PAIR);
                self.collect(&mut clock, &mut came)?;
            }
            let any = !came.is_empty();
            let mut came = came.into_iter().peekable();
            while let Some((t, frame)) = came.next() {
                if came.peek().is_some_and(|next| pacer.first_of_a_pair(t, next.0)) {
                    continue;
                }
                let mut slots = Vec::new();
                pacer.arrived(t, |slot, fill| slots.push((slot, fill)));
                for (slot, fill) in slots {
                    // Looked at each time: each one may have to wait for the encoder.
                    let late = pacer.late(slot, clock.seconds_since(self.job.t0, screen::counter())?);
                    self.fill(slot, fill, Some(&frame), late)?;
                }
                // The gate goes by how many new ones there are. When the card is too busy to say, it counts as one.
                if !self.gate.one_each() && !self.converter.count(frame.shot())? {
                    self.gate.new_frame();
                }
                self.held.push_back(frame);
                if !std::mem::replace(&mut started, true) {
                    eprintln!("{READY}{name}");
                }
            }
            let mut slots = Vec::new();
            pacer.tick(now, |slot, fill| slots.push((slot, fill)));
            for (slot, fill) in slots {
                let late = pacer.late(slot, clock.seconds_since(self.job.t0, screen::counter())?);
                self.fill(slot, fill, None, late)?;
            }
            while let Some(new) = self.converter.counted() {
                if new {
                    self.gate.new_frame();
                }
            }
            while let Some(new) = self.converter.news() {
                if !new {
                    self.gate.nothing_new();
                }
            }
            self.give_back(now, pacer.next());
            if !any {
                self.device.check()?;
                if !started && began.elapsed() > STUCK {
                    return Err("Windows sent no pictures of the screen".into());
                }
            }
        }
    }

    /// The frames that have come, each with the time (seconds in) it's from.
    fn collect(&mut self, clock: &mut Clock, came: &mut Vec<(f64, Frame)>) -> Res<()> {
        while let Some(frame) = self.screen.next()? {
            let t = match self.gate.frame() {
                Some(slot) => slot as f64 / self.job.fps as f64,
                // By Windows' clock, when the screen was next refreshed. It can get here sooner, and then that's closer to
                // when the game made it.
                None => clock.seconds_since(self.job.t0, frame.at.min(screen::counter()))?,
            };
            if frame.last_of_its_size {
                self.gate.start_over();
            }
            came.push((t, frame));
        }
        Ok(())
    }

    /// Close the frames that aren't needed any more, so Windows has room for new ones.
    fn give_back(&mut self, now: f64, next: u64) {
        for _ in 0..self.gate.give_back(self.held.len(), now, next) {
            self.held.pop_front();
        }
    }

    /// Send the encoder the picture for `slot`.
    fn fill(&mut self, slot: u64, fill: Fill, arrived: Option<&Frame>, late: bool) -> Res<()> {
        self.gate.settled();
        self.idle.extend(self.free.try_iter());
        if self.idle.is_empty() && !late {
            // The encoder is behind. A moment is fine, but not for every picture: when it can't keep up, waiting would
            // put the recording further and further behind. The clip misses a frame instead.
            self.idle.extend(self.free.recv_timeout(Duration::from_millis(30)));
        }
        let Some(picture) = self.idle.pop_front() else { return Ok(()) };
        match (fill, arrived, self.held.back().map(Frame::shot)) {
            (Fill::New, Some(new), _) if self.gate.one_each() => self.converter.draw_and_ask(new.shot(), picture)?,
            (Fill::New, Some(new), left) => self.converter.draw(new.shot(), left, picture)?,
            // There's always one, from the first frame on.
            (_, _, latest) => self.converter.draw(latest.ok_or("There's no frame to show")?, None, picture)?,
        }
        self.work.send((picture, slot)).map_err(|_| "The encoder stopped".into())
    }
}

/// The wall clock, which the sound goes by too, for times on the performance counter's clock.
struct Clock {
    offset: Option<f64>,
}

impl Clock {
    fn new() -> Clock {
        Clock { offset: None }
    }

    /// How long after `t0` it was at `counter` (100 ns). Err when the clock has been changed: times before and after
    /// don't go together.
    fn seconds_since(&mut self, t0: SystemTime, counter: i64) -> Res<f64> {
        let wall = match SystemTime::now().duration_since(t0) {
            Ok(d) => d.as_secs_f64(),
            Err(e) => -e.duration().as_secs_f64(),
        };
        let offset = wall - screen::counter() as f64 / 1e7;
        if self.offset.is_some_and(|o| (o - offset).abs() > 1.0) {
            return Err(CLOCK_CHANGED.into());
        }
        self.offset = Some(offset);
        Ok(counter as f64 / 1e7 + offset)
    }
}

/// The encoder's thread: pictures in, the finished video out.
fn encode_pictures(encoder: &mut dyn Encoder, todo: &Receiver<(usize, u64)>, done: &Sender<usize>, out: &Mutex<Mixer<impl Write>>, video: Video) -> Res<()> {
    go_first();
    let mut busy: VecDeque<(usize, u64)> = VecDeque::new();
    let mut since = Instant::now();
    loop {
        match todo.recv_timeout(Duration::from_millis(100)) {
            Ok((picture, slot)) => {
                encoder.submit(picture, slot)?;
                busy.push_back((picture, slot));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        while busy.len() >= AT_ONCE {
            let Some(p) = encoder.next()? else {
                if since.elapsed() > STUCK {
                    return Err("The graphics card's encoder stopped".into());
                }
                // Some want a few more before the first one comes out.
                match if busy.len() < AT_MOST { todo.try_recv() } else { Err(TryRecvError::Empty) } {
                    Ok((picture, slot)) => {
                        encoder.submit(picture, slot)?;
                        busy.push_back((picture, slot));
                    }
                    Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(1)),
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
                continue;
            };
            since = Instant::now();
            // Up to and with this one: an encoder may leave one out.
            while busy.front().is_some_and(|b| b.1 <= p.slot) {
                let _ = done.send(busy.pop_front().unwrap().0);
            }
            let key = h264::is_key(&p.data);
            let pts = p.slot * 90_000 / video.fps as u64;
            out.lock().unwrap().video(pts, key, p.data).map_err(|e| format!("Couldn't pass the video on: {e}"))?;
        }
        if busy.len() < AT_ONCE {
            since = Instant::now();
        }
    }
}

/// A track's thread: samples from its pipe in, AAC out.
fn record_sound(pipe: &str, mut encoder: aac::Aac, track: usize, out: &Mutex<Mixer<impl Write>>) -> Res<()> {
    go_first();
    let mut pipe = std::fs::File::open(pipe).map_err(|e| format!("Couldn't open an audio pipe: {e}"))?;
    let mut bytes = vec![0u8; aac::FRAME * 8];
    let mut have = 0;
    loop {
        have += match pipe.read(&mut bytes[have..]) {
            Ok(0) | Err(_) => return Err("The sound stopped coming".into()),
            Ok(n) => n,
        };
        if have < bytes.len() {
            continue;
        }
        have = 0;
        let pcm: Vec<i16> = bytes.chunks_exact(4).map(|b| (f32::from_le_bytes([b[0], b[1], b[2], b[3]]) * 32767.0).round() as i16).collect();
        encoder.encode(&pcm, |n, frame| {
            let pts = n * aac::FRAME as u64 * 90_000 / crate::audio::RATE as u64;
            out.lock().unwrap().audio(track, pts, frame.to_vec()).map_err(|e| format!("Couldn't pass the sound on: {e}"))
        })?;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// How the recorders this thread starts go wrong.
    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum Fails {
        AtOnce,
        /// After a few seconds, as they do when the graphics driver crashes.
        DriverReset,
    }

    thread_local! {
        pub(crate) static FAILS: std::cell::Cell<Option<Fails>> = const { std::cell::Cell::new(None) };
    }

    /// Not a test: the recorder's process, when a test of the whole recorder starts one (see `command`).
    #[test]
    #[ignore = "run by other tests"]
    fn the_recorder_itself() {
        if let Ok(args) = std::env::var("BACKTRACK_TEST_RECORDER") {
            record(&args.split('\n').map(String::from).collect::<Vec<_>>());
        }
    }

    /// Records `secs` s into a file, for the hardware tests in recorder/.
    pub(crate) fn record_to(job: &Job, secs: u32, file: &std::path::Path) -> Res<()> {
        record_to_with(job, secs, file, |_| ())
    }

    fn record_to_with(job: &Job, secs: u32, file: &std::path::Path, change: impl FnOnce(&mut std::process::Command)) -> Res<()> {
        use std::io::BufRead;
        use std::process::Stdio;
        let out = std::fs::File::create(file).map_err(|e| e.to_string())?;
        let mut command = command(job);
        change(&mut command);
        let mut child = command.stdout(out).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
        let mut said = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        while said.read_line(&mut line).is_ok_and(|n| n > 0) && !line.starts_with(READY) {
            line.clear();
        }
        // Not that it began, so what's left is that it ended.
        if line.starts_with(READY) {
            std::thread::sleep(Duration::from_secs(secs as u64));
        }
        let ended = child.try_wait().map_err(|e| e.to_string())?.is_some() || !line.starts_with(READY);
        let _ = child.kill();
        let _ = child.wait();
        let mut rest = String::new();
        let _ = said.read_to_string(&mut rest);
        if ended {
            return Err(format!("the recorder stopped: {rest}"));
        }
        // The test runner has its say first, on the same output.
        let bytes = std::fs::read(file).map_err(|e| e.to_string())?;
        let start = (0..bytes.len().saturating_sub(376)).find(|i| [0, 188, 376].iter().all(|n| bytes[i + n] == 0x47)).ok_or("nothing was recorded")?;
        std::fs::write(file, &bytes[start..]).map_err(|e| e.to_string())
    }

    /// An encoder that takes its time, as one does on a graphics card busy with a game, or whose driver crashes.
    struct Slow {
        real: Box<dyn Encoder>,
        each: Duration,
        crash: Option<Instant>,
    }

    impl Encoder for Slow {
        fn submit(&mut self, texture: usize, slot: u64) -> Res<()> {
            self.real.submit(texture, slot)
        }

        fn next(&mut self) -> Res<Option<encode::Picture>> {
            if self.crash.is_some_and(|at| Instant::now() > at) {
                return Err(DRIVER_RESET.into());
            }
            let p = self.real.next()?;
            if p.is_some() && !self.each.is_zero() {
                std::thread::sleep(self.each);
            }
            Ok(p)
        }
    }

    /// In a recorder started with BACKTRACK_TEST_SLOW: each picture takes that many ms. With BACKTRACK_TEST_RESET: the
    /// graphics driver crashes after that many seconds.
    pub(super) fn slowed_down(real: Box<dyn Encoder>) -> Box<dyn Encoder> {
        let number = |name| std::env::var(name).ok().and_then(|v| v.parse().ok());
        let (slow, crash) = (number("BACKTRACK_TEST_SLOW"), number("BACKTRACK_TEST_RESET"));
        Box::new(Slow { real, each: Duration::from_millis(slow.unwrap_or(0)), crash: crash.map(|s| Instant::now() + Duration::from_secs(s)) })
    }

    /// Hardware test: with an encoder that manages about 50 frames a second instead of 60, the clip misses frames but
    /// stays on time. (Waiting for the encoder each time put it further and further behind, until it had to give up.)
    ///   cargo test slow_encoder -- --ignored --nocapture
    #[test]
    #[ignore = "needs a graphics card and a screen"]
    fn a_slow_encoder_costs_frames_not_the_recording() {
        let tools = crate::ffmpeg::locate().expect("ffmpeg");
        let monitor = crate::rec_app::device_at(&crate::winutil::monitor_layout(), 0).unwrap();
        let job = Job { monitor, width: 1920, height: 1080, fps: 60, bitrate_mbps: 25, encoder: "auto".into(), t0: SystemTime::now(), audio: vec![] };
        let file = std::env::temp_dir().join(format!("backtrack-slow-{}.ts", std::process::id()));
        let recorded = record_to_with(&job, 45, &file, |c| {
            c.env("BACKTRACK_TEST_SLOW", "20");
        });
        let o = tools.ffprobe_cmd().args(["-v", "error", "-show_entries", "packet=pts_time", "-of", "csv=p=0"]).arg(&file).output().unwrap();
        let _ = std::fs::remove_file(&file);
        recorded.unwrap();
        let times: Vec<f64> = String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| l.trim_end_matches(',').parse().ok()).collect();
        let secs = times.last().unwrap() - times[0];
        let gap = times.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max);
        println!("{} frames in {secs:.1} s ({:.0} a second), longest gap {:.0} ms", times.len(), times.len() as f64 / secs, gap * 1000.0);
        assert!(secs > 44.0 && gap < 0.1);
    }

    /// Hands out nothing until it has more than `keeps`, like some encoders do.
    struct Keeps {
        keeps: usize,
        has: VecDeque<u64>,
    }

    impl Encoder for Keeps {
        fn submit(&mut self, _: usize, slot: u64) -> Res<()> {
            self.has.push_back(slot);
            Ok(())
        }

        fn next(&mut self) -> Res<Option<encode::Picture>> {
            Ok(if self.has.len() > self.keeps { self.has.pop_front().map(|slot| encode::Picture { slot, data: vec![0, 0, 0, 1, 0x65, 1] }) } else { None })
        }
    }

    #[test]
    fn an_encoder_may_want_some_pictures_before_it_gives_one() {
        for keeps in 0..AT_MOST {
            let (work, todo) = channel();
            let (done, free) = channel();
            for slot in 0..50 {
                work.send((slot % PICTURES, slot as u64)).unwrap();
            }
            drop(work);
            let out = Mutex::new(Mixer::new(Vec::new(), 0));
            let video = Video { width: 1920, height: 1080, fps: 60, bitrate: 25_000_000 };
            encode_pictures(&mut Keeps { keeps, has: VecDeque::new() }, &todo, &done, &out, video).unwrap();
            drop(done);
            let back: Vec<usize> = free.iter().collect();
            assert_eq!(back, (0..50 - keeps.max(AT_ONCE - 1)).map(|s| s % PICTURES).collect::<Vec<_>>(), "keeping {keeps}");
        }
    }

    #[test]
    fn a_job_survives_the_command_line() {
        let job = Job {
            monitor: r"\\.\DISPLAY2".into(),
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_mbps: 25,
            encoder: "auto".into(),
            t0: UNIX_EPOCH + Duration::from_nanos(1_798_500_000_123_456_700),
            audio: vec![r"\\.\pipe\a".into(), r"\\.\pipe\b".into()],
        };
        assert_eq!(Job::from_args(&job.to_args()), Some(job.clone()));
        assert_eq!(Job::from_args(&job.to_args()[..5]), None);
        assert_eq!(Job::from_args(&["--background".into()]), None);
    }
}
