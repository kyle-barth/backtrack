//! Puts the video and the three audio tracks in one stream, in the order of their times.
//!
//! They come from four threads, each a little later than its sound or picture happened. The ring buffer cuts the stream
//! at keyframes, so what belongs with a keyframe has to come after it.

use super::ts::Muxer;
use std::collections::BTreeMap;
use std::io::{self, Write};

/// How far (90 kHz) a track may fall behind before the others stop waiting for it.
const PATIENCE: u64 = 90_000;

enum Unit {
    Video { key: bool, data: Vec<u8> },
    Audio(Vec<u8>),
}

pub struct Mixer<W: Write> {
    out: Muxer<W>,
    /// By time, then track (the video first), then the order they came in.
    waiting: BTreeMap<(u64, usize, u64), Unit>,
    count: u64,
    /// How far each track has got: the video, then the audio.
    reached: Vec<u64>,
}

impl<W: Write> Mixer<W> {
    pub fn new(out: W, audio_tracks: usize) -> Mixer<W> {
        Mixer { out: Muxer::new(out, audio_tracks), waiting: BTreeMap::new(), count: 0, reached: vec![0; audio_tracks + 1] }
    }

    pub fn video(&mut self, pts: u64, key: bool, data: Vec<u8>) -> io::Result<()> {
        self.add(0, pts, Unit::Video { key, data })
    }

    pub fn audio(&mut self, track: usize, pts: u64, adts: Vec<u8>) -> io::Result<()> {
        self.add(track + 1, pts, Unit::Audio(adts))
    }

    fn add(&mut self, track: usize, pts: u64, unit: Unit) -> io::Result<()> {
        self.waiting.insert((pts, track, self.count), unit);
        self.count += 1;
        self.reached[track] = self.reached[track].max(pts);
        let newest = self.reached.iter().max().copied().unwrap_or(0);
        let all = self.reached.iter().min().copied().unwrap_or(0).max(newest.saturating_sub(PATIENCE));
        while let Some(first) = self.waiting.first_entry() {
            let (pts, track, _) = *first.key();
            if pts > all {
                break;
            }
            match first.remove() {
                Unit::Video { key, data } => self.out.video(pts, key, &data)?,
                Unit::Audio(adts) => self.out.audio(track - 1, pts, &adts)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The order the packets' PIDs come in, each packet once, without the tables.
    fn order(out: &[u8]) -> Vec<u16> {
        out.chunks(188).filter(|p| p[1] & 0x40 != 0).map(|p| ((p[1] & 0x1F) as u16) << 8 | p[2] as u16).filter(|p| (0x100..0x200).contains(p)).collect()
    }

    /// The video comes in late, but its keyframe still goes before the sound that belongs with it.
    #[test]
    fn a_keyframe_comes_before_its_sound() {
        let mut out = Vec::new();
        let mut m = Mixer::new(&mut out, 1);
        for i in 0..5 {
            m.audio(0, i * 1920, vec![1; 20]).unwrap();
        }
        m.video(3000, true, vec![0, 0, 1, 0x65]).unwrap();
        m.video(9000, false, vec![0, 0, 1, 0x41]).unwrap();
        // The sound of 0 and 1920, the keyframe, then the sound of 3840, 5760 and 7680.
        assert_eq!(order(&out), [0x101, 0x101, 0x100, 0x101, 0x101, 0x101]);
    }

    #[test]
    fn a_track_that_stops_doesnt_hold_the_others_up_for_long() {
        let mut out = Vec::new();
        let mut m = Mixer::new(&mut out, 1);
        m.audio(0, 0, vec![1; 20]).unwrap();
        for i in 0..120 {
            m.video(i * 1500, i == 0, vec![0, 0, 1, 0x65]).unwrap();
        }
        assert!(order(&out).len() >= 60, "a second behind at most");
    }
}
