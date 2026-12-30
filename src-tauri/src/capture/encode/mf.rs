//! The graphics card's encoder through Media Foundation: Intel Quick Sync, and the second try for AMD and NVIDIA.

use super::{Encoder, Picture, Video};
use crate::capture::device::{Adapter, Device};
use crate::capture::h264::ParameterSets;
use crate::capture::{context, foundation, Res};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::VARIANT;

pub struct Mf {
    encoder: IMFTransform,
    events: IMFMediaEventGenerator,
    activate: IMFActivate,
    _manager: IMFDXGIDeviceManager,
    textures: Vec<ID3D11Texture2D>,
    video: Video,
    /// How many pictures it has asked for, and those it has finished.
    wants: u32,
    done: VecDeque<Picture>,
    sets: ParameterSets,
}

// Hardware encoders are free-threaded; this one is only used by one thread at a time.
unsafe impl Send for Mf {}

fn both(high: u32, low: u32) -> u64 {
    (high as u64) << 32 | low as u64
}

impl Mf {
    pub fn open(adapter: &Adapter, on: &Device, video: Video, textures: &[ID3D11Texture2D]) -> Res<Mf> {
        foundation::start()?;
        let mut last = String::from("This graphics card has no H.264 encoder that Windows knows of");
        for activate in foundation::hardware_encoders(adapter.luid)? {
            match Mf::with(activate, on, video, textures) {
                Ok(e) => return Ok(e),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn with(activate: IMFActivate, on: &Device, video: Video, textures: &[ID3D11Texture2D]) -> Res<Mf> {
        let manager = foundation::device_manager(on)?;
        let (out, input) = (foundation::media_type()?, foundation::media_type()?);
        let set_up = || unsafe {
            let encoder: IMFTransform = activate.ActivateObject()?;
            encoder.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            encoder.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

            for t in [&out, &input] {
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, both(video.width, video.height))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, both(video.fps, 1))?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, both(1, 1))?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
                t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            }
            out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, video.bitrate)?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            // No level: Microsoft's advice is to let the encoder choose, and one it disagrees with is refused.
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;

            // Each maker's encoder knows its own part of these. The bitrate is in the type above too.
            let api: ICodecAPI = encoder.cast()?;
            let set = |id: &GUID, v: VARIANT| {
                let _ = api.SetValue(id, &v);
            };
            set(&CODECAPI_AVEncCommonRateControlMode, (eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32).into());
            set(&CODECAPI_AVEncCommonMeanBitRate, video.bitrate.into());
            set(&CODECAPI_AVEncCommonMaxBitRate, video.peak().into());
            set(&CODECAPI_AVEncCommonBufferSize, (video.buffer() / 8).into()); // in bytes, unlike the bitrates
            set(&CODECAPI_AVEncMPVGOPSize, video.fps.into());
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            set(&CODECAPI_AVLowLatencyMode, true.into());

            encoder.SetOutputType(0, &out, 0)?;
            encoder.SetInputType(0, &input, 0)?;
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok((encoder.cast::<IMFMediaEventGenerator>()?, encoder))
        };
        let (events, encoder) = set_up().map_err(context("Windows' video encoder refused these settings"))?;
        let mut me = Mf { encoder, events, activate, _manager: manager, textures: textures.to_vec(), video, wants: 0, done: VecDeque::new(), sets: ParameterSets::default() };
        me.learn_header();
        Ok(me)
    }

    /// The parameter sets, which some encoders only give with the type of their output.
    fn learn_header(&mut self) {
        unsafe {
            let Ok(t) = self.encoder.GetOutputCurrentType(0) else { return };
            let Ok(size) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else { return };
            let mut header = vec![0; size as usize];
            if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None).is_ok() {
                self.sets.learn(&header);
            }
        }
    }

    /// See what it has asked for since the last look, and collect what it has finished.
    fn look(&mut self) -> Res<()> {
        unsafe {
            loop {
                let event = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(e) => e,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                    Err(e) => return Err(context("Windows' video encoder stopped")(e)),
                };
                event.GetStatus().and_then(|s| s.ok()).map_err(context("Windows' video encoder failed"))?;
                match event.GetType().unwrap_or(0) {
                    t if t == METransformNeedInput.0 as u32 => self.wants += 1,
                    t if t == METransformHaveOutput.0 as u32 => self.collect()?,
                    _ => {}
                }
            }
        }
    }

    /// Take the picture it says is ready.
    fn collect(&mut self) -> Res<()> {
        unsafe {
            let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0;
            let done = self.encoder.ProcessOutput(0, &mut out, &mut status);
            let sample = ManuallyDrop::take(&mut out[0].pSample);
            drop(ManuallyDrop::take(&mut out[0].pEvents));
            match done {
                Ok(()) => {}
                // It has settled on the details of its output: agree, and it says the picture is ready again.
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let agree = || self.encoder.SetOutputType(0, &self.encoder.GetOutputAvailableType(0, 0)?, 0);
                    agree().map_err(context("Windows' video encoder changed its output"))?;
                    self.learn_header();
                    return Ok(());
                }
                Err(e) => return Err(context("Windows' video encoder failed")(e)),
            }
            let Some(sample) = sample else { return Ok(()) };
            let read = || Ok((sample.GetSampleTime()?, foundation::bytes(&sample)?));
            let (time, mut data) = read().map_err(context("Couldn't read an encoded picture"))?;
            if crate::capture::h264::is_key(&data) {
                self.sets.complete(&mut data);
            }
            self.done.push_back(Picture { slot: self.video.slot(time), data });
            Ok(())
        }
    }
}

impl Encoder for Mf {
    fn submit(&mut self, texture: usize, slot: u64) -> Res<()> {
        // It may want what it has finished collected before it takes another: looking does that too.
        let since = Instant::now();
        self.look()?;
        while self.wants == 0 {
            if since.elapsed() > Duration::from_secs(3) {
                return Err("Windows' video encoder stopped taking pictures".into());
            }
            std::thread::sleep(Duration::from_millis(1));
            self.look()?;
        }
        self.wants -= 1;
        let buffer = foundation::texture(&self.textures[texture])?;
        let sample = foundation::sample()?;
        unsafe {
            (|| {
                buffer.SetCurrentLength(buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(self.video.time(slot))?;
                sample.SetSampleDuration(self.video.time(1))?;
                self.encoder.ProcessInput(0, &sample, 0)
            })()
        }
        .map_err(context("Windows' video encoder refused a picture"))
    }

    fn next(&mut self) -> Res<Option<Picture>> {
        self.look()?;
        Ok(self.done.pop_front())
    }
}

impl Drop for Mf {
    fn drop(&mut self) {
        unsafe {
            let _ = self.encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.encoder.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            // NVIDIA's still has a thread of its own at work then, and crashes if it's gone before that's done.
            std::thread::sleep(Duration::from_millis(100));
            let _ = self.activate.ShutdownObject();
        }
    }
}
