//! H.264 on the graphics card, from pictures that are already on it.
//!
//! AMD and NVIDIA cards are used through the makers' own interfaces, which their drivers bring along. Intel's (and
//! anything else) through Windows' Media Foundation, which is also the second try for the other two.

mod amf;
mod mf;
mod nvenc;

use super::device::{Adapter, Device, Vendor};
use super::Res;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

/// What to encode. The bitrate may go up to one and a half times the average, over a buffer of two seconds, and there's
/// a keyframe every second: what the recorder has always asked ffmpeg for.
#[derive(Clone, Copy)]
pub struct Video {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Bits a second.
    pub bitrate: u32,
}

impl Video {
    fn peak(&self) -> u32 {
        self.bitrate / 2 * 3
    }

    /// In bits.
    fn buffer(&self) -> u32 {
        self.bitrate * 2
    }

    fn level(&self) -> u32 {
        super::h264::level(self.width, self.height, self.fps, self.peak(), self.buffer())
    }

    /// When a slot starts, in 100 ns, and back.
    fn time(&self, slot: u64) -> i64 {
        (slot * 10_000_000 / self.fps as u64) as i64
    }

    fn slot(&self, time: i64) -> u64 {
        (time as u64 * self.fps as u64 + 5_000_000) / 10_000_000
    }
}

/// An encoded picture (Annex B).
pub struct Picture {
    pub slot: u64,
    pub data: Vec<u8>,
}

/// Pictures come out in the order they went in: there are no B-frames.
pub trait Encoder: Send {
    /// Encode texture number `texture` (of those the encoder was opened with). It mustn't change until the picture is out.
    fn submit(&mut self, texture: usize, slot: u64) -> Res<()>;
    /// The next picture that's done. May wait for it, so only call this with one or more on the way.
    fn next(&mut self) -> Res<Option<Picture>>;
}

/// An encoder on this card, and what to call it.
pub fn open(adapter: &Adapter, on: &Device, video: Video, textures: &[ID3D11Texture2D]) -> Res<(Box<dyn Encoder>, &'static str)> {
    let own = match adapter.vendor {
        Vendor::Amd => amf::Amf::open(on, video, textures).map(|e| (Box::new(e) as Box<dyn Encoder>, "AMD AMF")),
        Vendor::Nvidia => nvenc::Nvenc::open(on, video, textures).map(|e| (Box::new(e) as Box<dyn Encoder>, "NVIDIA NVENC")),
        _ => Err(String::new()),
    };
    own.or_else(|first| {
        let name = if adapter.vendor == Vendor::Intel { "Intel Quick Sync" } else { "Media Foundation" };
        match mf::Mf::open(adapter, on, video, textures) {
            Ok(e) => Ok((Box::new(e) as Box<dyn Encoder>, name)),
            Err(second) if first.is_empty() => Err(second),
            Err(second) => Err(format!("{first}; {second}")),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{convert::Converter, h264, mixer::Mixer};
    use windows::core::Interface;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    /// The time an encoder hands back is the only thing that says which slot a picture is for.
    #[test]
    fn slots_survive_the_trip_through_an_encoders_clock() {
        for fps in [30, 60, 120, 144] {
            let v = Video { width: 2, height: 2, fps, bitrate: 1 };
            for slot in (0..2000).chain([10_000_000, 60 * 60 * 24 * 30 * fps as u64]) {
                assert_eq!(v.slot(v.time(slot)), slot, "{fps} fps");
            }
        }
    }

    /// What a game might fill the screen with (as in recorder/colour_test.rs).
    const SWATCHES: [[i32; 3]; 3] = [[230, 120, 30], [40, 110, 220], [200, 150, 120]];
    const FRAMES: usize = 90;

    /// Encode a counter over three colours, off screen, and see that every frame comes back, in order, in the same
    /// colours, with a keyframe a second.
    fn try_encoder(on: &Device, mut encoder: Box<dyn Encoder>, converter: &mut Converter, from: (u32, u32), video: Video) -> Res<String> {
        let tools = crate::ffmpeg::locate().ok_or("no ffmpeg")?;
        let (screen, before) = (Drawing::new(on, from), Drawing::new(on, from));
        let mut out = Vec::new();
        let mut mixer = Mixer::new(&mut out, 0);
        let (mut keys, mut count) = (Vec::new(), 0);
        let began = std::time::Instant::now();
        let mut take = |p: Picture| {
            assert_eq!(p.slot, count, "in order");
            count += 1;
            let key = h264::is_key(&p.data);
            if key {
                keys.push(p.slot);
            }
            mixer.video(p.slot * 90_000 / video.fps as u64, key, p.data).unwrap();
        };
        let mut waiting = 0;
        let (mut told, mut should, mut last) = (Vec::new(), Vec::new(), None);
        for slot in 0..FRAMES + 3 {
            // Every other time the frame that came before is one the clip hasn't had, and has to go first.
            let (left, new) = if slot % 2 == 0 { (slot.saturating_sub(1), slot) } else { (slot, slot + 1) };
            before.draw(left as u32);
            screen.draw(new as u32);
            converter.draw((&screen.texture, from), Some((&before.texture, from)), slot % 8)?;
            // The gate has to be told of each frame once, though they come twice.
            for new in [last.replace(new) != Some(new), false] {
                if !converter.count((&screen.texture, from))? {
                    return Err("the card doesn't say which frames are new".into());
                }
                should.push(new);
            }
            told.extend(std::iter::from_fn(|| converter.counted()));
            encoder.submit(slot % 8, slot as u64)?;
            waiting += 1;
            while waiting > 3 {
                match encoder.next()? {
                    Some(p) => {
                        take(p);
                        waiting -= 1;
                    }
                    None if began.elapsed().as_secs() > 10 => return Err("it stopped".into()),
                    None => std::thread::sleep(std::time::Duration::from_millis(1)),
                }
            }
        }
        let took = began.elapsed().as_secs_f64();
        while told.len() < should.len() && began.elapsed().as_secs() < 20 {
            told.extend(converter.counted());
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        if told != should {
            return Err(format!("new frames: {should:?}, but it said {told:?}"));
        }
        drop(encoder);
        let file = std::env::temp_dir().join(format!("backtrack-encoder-{}.ts", std::process::id()));
        std::fs::write(&file, &out).unwrap();
        // The clip as a player shows it, small: the counter's 8 squares on top, the colours below.
        let filter = "scale=24:9:flags=area,format=rgb24";
        let dec = tools.ffmpeg_cmd().args(["-v", "error", "-i"]).arg(&file).args(["-vf", filter, "-f", "rawvideo", "-"]).output().unwrap();
        let about = tools.ffprobe_cmd().args(["-v", "error", "-show_entries", "stream=profile,level,color_range,color_space,color_primaries,color_transfer,has_b_frames", "-of", "csv=p=0"]).arg(&file).output().unwrap();
        let _ = std::fs::remove_file(&file);
        let said = String::from_utf8_lossy(&dec.stderr).trim().to_string();
        if !said.is_empty() {
            return Err(format!("decoding: {said}"));
        }
        let frames: Vec<&[u8]> = dec.stdout.chunks_exact(24 * 9 * 3).collect();
        let at = |f: &[u8], x: usize, y: usize| [0, 1, 2].map(|c| f[(y * 24 + x) * 3 + c] as i32);
        let counters: Vec<usize> = frames.iter().map(|f| (0..8).map(|b| ((at(f, b * 3 + 1, 0)[1] > 128) as usize) << b).sum()).collect();
        if counters != (0..frames.len()).collect::<Vec<_>>() || frames.len() < FRAMES {
            return Err(format!("{} frames, counting {counters:?}", frames.len()));
        }
        if keys != (0..count).step_by(video.fps as usize).collect::<Vec<_>>() {
            return Err(format!("keyframes at {keys:?}"));
        }
        for f in [frames[0], frames[45], frames[89]] {
            for (i, want) in SWATCHES.iter().enumerate() {
                let got = at(f, i * 8 + 4, 5);
                if (0..3).any(|c| (got[c] - want[c]).abs() > 4) {
                    return Err(format!("drew {want:?}, got {got:?}"));
                }
            }
        }
        let mbps = out.len() as f64 * 8.0 / 1e6 / (count as f64 / video.fps as f64);
        Ok(format!("{:.0} fps, {mbps:.1} Mbit/s, {}", FRAMES as f64 / took, String::from_utf8_lossy(&about.stdout).lines().next().unwrap_or("")))
    }

    struct Drawing {
        context: ID3D11DeviceContext1,
        texture: ID3D11Texture2D,
        view: ID3D11RenderTargetView,
        size: (u32, u32),
    }

    impl Drawing {
        fn new(on: &Device, (w, h): (u32, u32)) -> Drawing {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32, ..Default::default()
            };
            let (mut texture, mut view) = (None, None);
            unsafe {
                on.device.CreateTexture2D(&desc, None, Some(&mut texture)).unwrap();
                on.device.CreateRenderTargetView(texture.as_ref().unwrap(), None, Some(&mut view)).unwrap();
            }
            Drawing { context: on.context.cast().unwrap(), texture: texture.unwrap(), view: view.unwrap(), size: (w, h) }
        }

        fn draw(&self, n: u32) {
            let (w, h) = (self.size.0 as i32, self.size.1 as i32);
            let fill = |c: [f32; 3], left, top, right, bottom| unsafe {
                self.context.ClearView(&self.view, &[c[0], c[1], c[2], 1.0], Some(&[RECT { left, top, right, bottom }]));
            };
            for (i, c) in (0..).zip(SWATCHES) {
                fill(c.map(|v| v as f32 / 255.0), w * i / 3, 0, w * (i + 1) / 3, h);
            }
            for b in 0..8 {
                fill([(n >> b & 1) as f32; 3], w * b / 8, 0, w * (b + 1) / 8, h / 6);
            }
        }
    }

    /// Needs a graphics card, but no screen: nothing is shown. Tries each encoder on each card, at the screen's size and
    /// resized. The one that would be used has to work; the second choice (Media Foundation, except on Intel) is only
    /// reported.
    ///   cargo test every_encoder -- --ignored --nocapture
    /// BACKTRACK_TEST_GPU=<n> tries only one card. AMD's library works with one a process: give a second AMD card its own run.
    #[test]
    #[ignore = "needs a graphics card"]
    fn every_encoder_here_keeps_frames_and_colours() {
        let screen = crate::winutil::monitor_layout().into_iter().next().expect("a monitor").device;
        let (adapters, _) = crate::capture::device::adapters(&screen).unwrap();
        let (mut failed, mut tried) = (Vec::new(), 0);
        let only = std::env::var("BACKTRACK_TEST_GPU").ok().and_then(|v| v.parse::<usize>().ok());
        for adapter in adapters.iter().enumerate().filter(|a| only.is_none_or(|o| o == a.0)).map(|a| a.1) {
            println!("{} ({:?})", adapter.name, adapter.vendor);
            for (from, to, fps) in [((2560, 1440), (2560, 1440), 60), ((2560, 1440), (1920, 1080), 60), ((1920, 1080), (1280, 720), 30)] {
                let video = Video { width: to.0, height: to.1, fps, bitrate: 25_000_000 };
                for own in [true, false] {
                    let what = format!("{}x{} at {fps}, {}", to.0, to.1, if own { "the maker's own" } else { "Media Foundation" });
                    let on = match Device::new(adapter) {
                        Ok(on) => on,
                        Err(e) => {
                            println!("  skip  {what}: {e}");
                            continue;
                        }
                    };
                    let mut converter = Converter::new(&on, to, 8).unwrap();
                    let textures = converter.textures();
                    let opened: Res<Box<dyn Encoder>> = match (adapter.vendor, own) {
                        (Vendor::Amd, true) => amf::Amf::open(&on, video, &textures).map(|e| Box::new(e) as _),
                        (Vendor::Nvidia, true) => nvenc::Nvenc::open(&on, video, &textures).map(|e| Box::new(e) as _),
                        (_, true) => continue,
                        (_, false) => mf::Mf::open(adapter, &on, video, &textures).map(|e| Box::new(e) as _),
                    };
                    let result = opened.and_then(|e| try_encoder(&on, e, &mut converter, from, video));
                    tried += 1;
                    match result {
                        Ok(how) => println!("  ok    {what}: {how}"),
                        Err(e) => {
                            println!("  FAIL  {what}: {e}");
                            if own || adapter.vendor == Vendor::Intel {
                                failed.push(format!("{} {what}: {e}", adapter.name));
                            }
                        }
                    }
                }
            }
        }
        assert!(failed.is_empty(), "{}", failed.join("\n"));
        assert!(tried > 0, "no graphics card could be tried");
    }
}
