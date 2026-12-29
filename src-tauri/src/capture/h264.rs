//! The little that's needed to know about H.264 streams.

/// The NAL units of an Annex B stream, without their start codes.
pub fn nals(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut at = next_start(data, 0).map(|(_, body)| body);
    std::iter::from_fn(move || loop {
        let from = at?;
        let (end, next) = match next_start(data, from) {
            Some((code, body)) => (code, Some(body)),
            None => (data.len(), None),
        };
        at = next;
        if end > from {
            return Some(&data[from..end]);
        }
    })
}

/// The next start code at or after `from`: where it begins (with its leading zero, if it has one) and where it ends.
fn next_start(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let i = data.get(from..)?.windows(3).position(|w| w == [0, 0, 1])? + from;
    Some((if i > from && data[i - 1] == 0 { i - 1 } else { i }, i + 3))
}

/// Keeps every keyframe playable on its own: a clip can start on any of them, so each needs the stream's parameter
/// sets (SPS and PPS), which some encoders send only once.
#[derive(Default)]
pub struct ParameterSets(Vec<u8>);

impl ParameterSets {
    /// Remember the parameter sets in `data`, if it has any (an encoder's separate stream header, say).
    pub fn learn(&mut self, data: &[u8]) -> bool {
        let sets: Vec<u8> = nals(data).filter(|n| matches!(n[0] & 31, 7 | 8)).flat_map(|n| [&[0, 0, 0, 1], n].concat()).collect();
        let any = nals(data).any(|n| n[0] & 31 == 7);
        if any {
            self.0 = sets;
        }
        any
    }

    /// Give a keyframe the parameter sets if it came without them.
    pub fn complete(&mut self, key: &mut Vec<u8>) {
        if self.learn(key) {
            return;
        }
        // An access unit delimiter stays in front: whatever follows one belongs to the next picture.
        let first = next_start(key, 0).filter(|(_, body)| key.get(*body).is_some_and(|n| n & 31 == 9));
        let at = first.and_then(|(_, body)| next_start(key, body)).map_or(0, |(code, _)| code);
        key.splice(at..at, self.0.iter().copied());
    }
}

/// Whether it's a keyframe (IDR): a player can start here.
pub fn is_key(data: &[u8]) -> bool {
    nals(data).any(|n| n[0] & 31 == 5)
}

/// The lowest H.264 level (×10) whose limits fit this picture size, rate, peak bitrate and rate control buffer (bits).
pub fn level(width: u32, height: u32, fps: u32, peak: u32, buffer: u32) -> u32 {
    // (level, macroblocks a second, macroblocks a picture, and for High profile: peak kbps, buffer kbit)
    const LEVELS: [(u32, u64, u64, u64, u64); 11] = [
        (31, 108_000, 3_600, 17_500, 17_500),
        (32, 216_000, 5_120, 25_000, 25_000),
        (40, 245_760, 8_192, 25_000, 31_250),
        (41, 245_760, 8_192, 62_500, 78_125),
        (42, 522_240, 8_704, 62_500, 78_125),
        (50, 589_824, 22_080, 168_750, 168_750),
        (51, 983_040, 36_864, 300_000, 300_000),
        (52, 2_073_600, 36_864, 300_000, 300_000),
        (60, 4_177_920, 139_264, 300_000, 300_000),
        (61, 8_355_840, 139_264, 600_000, 600_000),
        (62, 16_711_680, 139_264, 1_000_000, 1_000_000),
    ];
    let blocks = width.div_ceil(16) as u64 * height.div_ceil(16) as u64;
    let fits = |l: &&(u32, u64, u64, u64, u64)| {
        blocks * fps as u64 <= l.1 && blocks <= l.2 && peak as u64 <= l.3 * 1000 && buffer as u64 <= l.4 * 1000
    };
    LEVELS.iter().find(fits).map_or(62, |l| l.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nals_are_split_at_both_kinds_of_start_code() {
        let s = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9];
        assert_eq!(nals(&s).map(<[u8]>::to_vec).collect::<Vec<_>>(), [vec![0x67, 1, 2], vec![0x68, 3], vec![0x65, 9, 9]]);
        assert_eq!(nals(&[1, 2, 3]).count(), 0);
        assert_eq!(nals(&[]).count(), 0);
    }

    #[test]
    fn a_keyframe_without_parameter_sets_gets_them() {
        let mut sets = ParameterSets::default();
        let mut first = vec![0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3];
        let whole = first.clone();
        sets.complete(&mut first);
        assert_eq!(first, whole, "one that has them is left alone");
        let mut later = vec![0, 0, 0, 1, 0x65, 3];
        sets.complete(&mut later);
        assert_eq!(later, whole);
        let mut delimited = vec![0, 0, 0, 1, 9, 0xF0, 0, 0, 0, 1, 0x65, 3];
        sets.complete(&mut delimited);
        assert_eq!(delimited, [&[0, 0, 0, 1, 9, 0xF0], &whole[..]].concat(), "the delimiter stays first");
        let mut unknown = vec![0, 0, 0, 1, 0x65, 3];
        ParameterSets::default().complete(&mut unknown);
        assert_eq!(unknown, [0, 0, 0, 1, 0x65, 3]);
    }

    #[test]
    fn levels_fit_the_sizes_backtrack_records() {
        let at = |w, h, fps, mbps: u32| level(w, h, fps, mbps * 1_500_000, mbps * 2_000_000);
        assert_eq!(at(1920, 1080, 60, 25), 42);
        assert_eq!(at(1920, 1080, 60, 40), 50, "4.2 has no room for its buffer");
        assert_eq!(at(1280, 720, 30, 4), 31);
        assert_eq!(at(2560, 1440, 60, 25), 51);
        assert_eq!(at(2560, 1440, 144, 25), 52);
        assert_eq!(at(3840, 2160, 60, 40), 52);
        assert_eq!(at(3840, 2160, 120, 100), 60);
    }
}
