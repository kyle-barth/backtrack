//! Sound: one of the recorder's audio pipes (see audio.rs), encoded as AAC by Windows' own encoder.

use super::{context, foundation, Res};
use crate::audio::RATE;
use std::mem::ManuallyDrop;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

/// Samples in an AAC frame.
pub const FRAME: usize = 1024;
/// The most this encoder does (192 kbit/s), and what the recorder has always used.
const BYTES_A_SECOND: u32 = 24_000;

pub struct Aac {
    encoder: IMFTransform,
    /// Samples given to the encoder, and AAC frames it has made of them.
    given: u64,
    made: u64,
    room: u32,
}

unsafe impl Send for Aac {}

impl Aac {
    pub fn new() -> Res<Aac> {
        foundation::start()?;
        let (out, input) = (foundation::media_type()?, foundation::media_type()?);
        let set_up = || unsafe {
            let encoder: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;
            for t in [&out, &input] {
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE as u32)?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            }
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE as u32 * 4)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, BYTES_A_SECOND)?;
            // 1: with ADTS headers, as a transport stream needs them.
            out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 1)?;
            encoder.SetInputType(0, &input, 0)?;
            encoder.SetOutputType(0, &out, 0)?;
            let room = encoder.GetOutputStreamInfo(0)?.cbSize.max(8192);
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok((encoder, room))
        };
        let (encoder, room) = set_up().map_err(context("Windows' AAC encoder didn't start"))?;
        Ok(Aac { encoder, given: 0, made: 0, room })
    }

    /// Encode stereo samples. `each` gets every AAC frame that's done: its number, and its bytes.
    pub fn encode(&mut self, pcm: &[i16], mut each: impl FnMut(u64, &[u8]) -> Res<()>) -> Res<()> {
        let fail = context("Windows' AAC encoder failed");
        let bytes = size_of_val(pcm);
        let (buffer, sample) = (foundation::memory(bytes as u32)?, foundation::sample()?);
        let time = |samples: u64| (samples * 10_000_000 / RATE as u64) as i64;
        let frames = pcm.len() as u64 / 2;
        unsafe {
            (|| {
                let mut at = std::ptr::null_mut();
                buffer.Lock(&mut at, None, None)?;
                std::ptr::copy_nonoverlapping(pcm.as_ptr().cast(), at, bytes);
                buffer.Unlock()?;
                buffer.SetCurrentLength(bytes as u32)?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(time(self.given))?;
                sample.SetSampleDuration(time(frames))?;
                self.encoder.ProcessInput(0, &sample, 0)
            })()
            .map_err(&fail)?;
            self.given += frames;
            loop {
                let (buffer, sample) = (foundation::memory(self.room)?, foundation::sample()?);
                sample.AddBuffer(&buffer).map_err(&fail)?;
                let mut out = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(Some(sample.clone())), ..Default::default() }];
                let mut status = 0;
                let done = self.encoder.ProcessOutput(0, &mut out, &mut status);
                drop(ManuallyDrop::take(&mut out[0].pSample));
                drop(ManuallyDrop::take(&mut out[0].pEvents));
                match done {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(fail(e)),
                }
                for frame in adts_frames(&foundation::bytes(&sample).map_err(&fail)?) {
                    each(self.made, frame)?;
                    self.made += 1;
                }
            }
        }
    }
}

/// The AAC frames in `data`, each with its header.
fn adts_frames(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        if data.len() < 7 || data[0] != 0xFF || data[1] & 0xF0 != 0xF0 {
            return None;
        }
        let len = (data[3] as usize & 3) << 11 | (data[4] as usize) << 3 | data[5] as usize >> 5;
        let frame = data.get(..len).filter(|f| f.len() >= 7)?;
        data = &data[len..];
        Some(frame)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A click has to be heard when it happened. AAC encoders add a frame or two of silence at the start; Windows' own
    /// leaves that out by itself, so its frame number n starts at sample n x 1024.
    #[test]
    fn a_click_comes_out_where_it_went_in() {
        // GitHub's machines may have neither ffmpeg nor (as a Windows server) the encoder.
        let (Some(tools), Ok(mut aac)) = (crate::ffmpeg::locate(), Aac::new()) else {
            println!("skipped: needs ffmpeg and Windows' AAC encoder");
            return;
        };
        const CLICK: usize = 30_000;
        let mut stream = Vec::new();
        for start in (0..96_000).step_by(FRAME) {
            let pcm: Vec<i16> = (start..start + FRAME).flat_map(|i| [if (CLICK..CLICK + 20).contains(&i) { 30_000 } else { 0 }; 2]).collect();
            aac.encode(&pcm, |_, frame| {
                stream.extend_from_slice(frame);
                Ok(())
            })
            .unwrap();
        }
        let file = std::env::temp_dir().join(format!("backtrack-click-{}.aac", std::process::id()));
        std::fs::write(&file, &stream).unwrap();
        let out = tools.ffmpeg_cmd().args(["-v", "error", "-i"]).arg(&file).args(["-f", "s16le", "-ac", "1", "-"]).output().unwrap();
        let _ = std::fs::remove_file(&file);
        let heard: Vec<i32> = out.stdout.chunks_exact(2).map(|b| (i16::from_le_bytes([b[0], b[1]]) as i32).abs()).collect();
        let at = heard.iter().position(|v| *v > 10_000).expect("the click");
        println!("a click at {CLICK} is heard at {at}, of {} samples in {} frames", heard.len(), adts_frames(&stream).count());
        assert!(at.abs_diff(CLICK) < 48, "a click at {CLICK} is heard at {at}");
    }
}
