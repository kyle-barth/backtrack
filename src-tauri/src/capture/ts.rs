//! The recorder's output: H.264 and three AAC tracks as an MPEG-TS stream, laid out the way ffmpeg writes it, so the
//! ring buffer and saving a clip (recorder.rs) work the same whichever recorder made it.

use std::io::{self, Write};

const PACKET: usize = 188;
const PMT_PID: u16 = 0x1000;
pub const VIDEO_PID: u16 = 0x100;
/// Everything starts this far into the stream's clock (90 kHz), so the clock reference can run behind it.
const START: u64 = 90_000;
/// How far the clock reference runs behind the pictures: the time a player has to receive one.
const PCR_LEAD: u64 = 45_000;

pub struct Muxer<W: Write> {
    out: W,
    tracks: usize,
    /// Continuity counters: the video, then each audio track, then the two tables.
    counters: Vec<u8>,
    buf: Vec<u8>,
    pes: Vec<u8>,
}

/// CRC-32/MPEG-2, which ends each table.
fn crc32(data: &[u8]) -> u32 {
    data.iter().fold(0xFFFF_FFFF, |mut crc, b| {
        crc ^= (*b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 { crc << 1 ^ 0x04C1_1DB7 } else { crc << 1 };
        }
        crc
    })
}

/// A 33-bit PTS as the five bytes a PES header holds.
fn pts_bytes(pts: u64) -> [u8; 5] {
    let p = pts & ((1 << 33) - 1);
    [0x21 | (p >> 29) as u8 & 0x0E, (p >> 22) as u8, (p >> 14) as u8 | 1, (p >> 7) as u8, (p << 1) as u8 | 1]
}

impl<W: Write> Muxer<W> {
    pub fn new(out: W, audio_tracks: usize) -> Muxer<W> {
        Muxer { out, tracks: audio_tracks, counters: vec![0; audio_tracks + 3], buf: Vec::with_capacity(1 << 20), pes: Vec::with_capacity(1 << 20) }
    }

    /// One H.264 picture (Annex B), `pts` in 90 kHz ticks from the start of the recording.
    pub fn video(&mut self, pts: u64, key: bool, data: &[u8]) -> io::Result<()> {
        self.buf.clear();
        if key {
            self.tables();
        }
        let pts = pts + START;
        self.pes.clear();
        self.pes.extend([0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5]);
        self.pes.extend(pts_bytes(pts));
        // A picture in a transport stream starts with an access unit delimiter.
        if !starts_with_delimiter(data) {
            self.pes.extend([0, 0, 0, 1, 9, 0xF0]);
        }
        self.pes.extend(data);
        self.packets(VIDEO_PID, 0, key, Some(pts - PCR_LEAD));
        self.out.write_all(&self.buf)?;
        self.out.flush()
    }

    /// One AAC frame with its ADTS header, for audio track `track`.
    pub fn audio(&mut self, track: usize, pts: u64, adts: &[u8]) -> io::Result<()> {
        self.buf.clear();
        self.pes.clear();
        let len = adts.len() + 8;
        self.pes.extend([0, 0, 1, 0xC0 + track as u8, (len >> 8) as u8, len as u8, 0x80, 0x80, 5]);
        self.pes.extend(pts_bytes(pts + START));
        self.pes.extend(adts);
        self.packets(VIDEO_PID + 1 + track as u16, 1 + track, true, None);
        self.out.write_all(&self.buf)?;
        self.out.flush()
    }

    /// Split `pes` into packets. `entry`: a player can start here. `pcr`: the clock reference to put in the first.
    fn packets(&mut self, pid: u16, counter: usize, entry: bool, pcr: Option<u64>) {
        let pes = std::mem::take(&mut self.pes);
        let mut rest = &pes[..];
        let mut first = true;
        while !rest.is_empty() {
            // The adaptation field: flags and clock on the first packet, padding on the last.
            let mut field: Vec<u8> = Vec::new();
            if first && (entry || pcr.is_some()) {
                field.push((entry as u8) << 6 | (pcr.is_some() as u8) << 4);
                if let Some(p) = pcr {
                    let p = p & ((1 << 33) - 1);
                    field.extend([(p >> 25) as u8, (p >> 17) as u8, (p >> 9) as u8, (p >> 1) as u8, (p << 7) as u8 | 0x7E, 0]);
                }
            }
            let mut head = if field.is_empty() { 0 } else { 1 + field.len() };
            let room = PACKET - 4 - head;
            if rest.len() < room {
                let pad = room - rest.len();
                if head == 0 {
                    head = pad;
                    if pad > 1 {
                        field.push(0);
                        field.resize(pad - 1, 0xFF);
                    }
                } else {
                    head += pad;
                    field.resize(head - 1, 0xFF);
                }
            }
            let take = PACKET - 4 - head;
            self.header(pid, first, if head > 0 { 0x30 } else { 0x10 }, counter);
            if head > 0 {
                self.buf.push(field.len() as u8);
                self.buf.extend(&field);
            }
            self.buf.extend(&rest[..take]);
            rest = &rest[take..];
            first = false;
        }
        self.pes = pes;
    }

    fn header(&mut self, pid: u16, start: bool, control: u8, counter: usize) {
        let c = self.counters[counter];
        self.counters[counter] = (c + 1) & 15;
        self.buf.extend([0x47, (start as u8) << 6 | (pid >> 8) as u8, pid as u8, control | c]);
    }

    /// The two tables that say what's in the stream, before every keyframe.
    fn tables(&mut self) {
        let pat = [0, 1, 0xC1, 0, 0, 0, 1, 0xE0 | (PMT_PID >> 8) as u8, PMT_PID as u8];
        self.table(0, 0, &pat, self.tracks + 1);
        let mut pmt = vec![0, 1, 0xC1, 0, 0, 0xE0 | (VIDEO_PID >> 8) as u8, VIDEO_PID as u8, 0xF0, 0];
        for i in 0..=self.tracks as u16 {
            let pid = VIDEO_PID + i;
            // 0x1B: H.264. 0x0F: AAC with ADTS headers.
            pmt.extend([if i == 0 { 0x1B } else { 0x0F }, 0xE0 | (pid >> 8) as u8, pid as u8, 0xF0, 0]);
        }
        self.table(PMT_PID, 2, &pmt, self.tracks + 2);
    }

    fn table(&mut self, pid: u16, id: u8, body: &[u8], counter: usize) {
        self.header(pid, true, 0x10, counter);
        let at = self.buf.len();
        let len = body.len() + 4;
        self.buf.extend([0, id, 0xB0 | (len >> 8) as u8, len as u8]);
        self.buf.extend(body);
        let crc = crc32(&self.buf[at + 1..]);
        self.buf.extend(crc.to_be_bytes());
        self.buf.resize(at + PACKET - 4, 0xFF);
    }
}

fn starts_with_delimiter(data: &[u8]) -> bool {
    super::h264::nals(data).next().is_some_and(|n| n[0] & 31 == 9)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(f: impl FnOnce(&mut Muxer<&mut Vec<u8>>)) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        f(&mut Muxer::new(&mut out, 3));
        assert_eq!(out.len() % PACKET, 0);
        out.chunks(PACKET).map(<[u8]>::to_vec).collect()
    }

    fn pid(p: &[u8]) -> u16 {
        ((p[1] & 0x1F) as u16) << 8 | p[2] as u16
    }

    /// What a packet carries after its header and adaptation field.
    fn payload(p: &[u8]) -> &[u8] {
        if p[3] & 0x20 != 0 { &p[5 + p[4] as usize..] } else { &p[4..] }
    }

    /// Whatever its size, a picture comes back whole, in packets that are all in step.
    #[test]
    fn pictures_of_any_size_come_back_whole() {
        for size in (1..600).chain([10_000, 200_001]) {
            let data: Vec<u8> = [0, 0, 0, 1, 9, 0xF0].into_iter().chain((0..size).map(|i| (i % 251) as u8)).collect();
            let packets = stream(|m| m.video(3000, false, &data).unwrap());
            assert!(packets.iter().all(|p| p[0] == 0x47 && pid(p) == VIDEO_PID));
            assert!(packets.iter().enumerate().all(|(i, p)| p[3] & 15 == (i % 16) as u8), "counters in order");
            let pes: Vec<u8> = packets.iter().flat_map(|p| payload(p).to_vec()).collect();
            assert_eq!(&pes[14..], &data[..], "{size} bytes");
        }
    }

    #[test]
    fn keyframes_are_marked_and_come_after_the_tables() {
        let packets = stream(|m| m.video(0, true, &[0, 0, 0, 1, 0x65, 1]).unwrap());
        assert_eq!(packets.iter().map(|p| pid(p)).collect::<Vec<_>>(), [0, PMT_PID, VIDEO_PID]);
        assert!(packets[2][5] & 0x40 != 0, "random access");
        // A table with its checksum appended has a checksum of zero.
        for t in &packets[..2] {
            let len = ((t[6] & 15) as usize) << 8 | t[7] as usize;
            assert_eq!(crc32(&t[5..8 + len]), 0);
        }
        let packets = stream(|m| m.video(0, false, &[0, 0, 0, 1, 0x41, 1]).unwrap());
        assert_eq!(packets.len(), 1);
        assert!(packets[0][5] & 0x40 == 0);
    }

    #[test]
    fn audio_goes_out_on_its_own_track() {
        for track in 0..3 {
            let packets = stream(|m| m.audio(track, 90_000, &[7; 500]).unwrap());
            assert!(packets.iter().all(|p| pid(p) == VIDEO_PID + 1 + track as u16));
            let pes: Vec<u8> = packets.iter().flat_map(|p| payload(p).to_vec()).collect();
            assert_eq!((pes[3], pes.len()), (0xC0 + track as u8, 514));
        }
    }
}
