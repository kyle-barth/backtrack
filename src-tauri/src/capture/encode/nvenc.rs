//! NVIDIA's encoder, through NVENC (nvEncodeAPI64.dll, part of the driver).
//!
//! The structures and numbers are from NVIDIA's header nvEncodeAPI.h, version 11.1 (MIT licence): old enough for the
//! drivers of every card that can still get one (471.41, July 2021, or newer). Only the fields used here have names.
//! The checks below each structure hold the sizes and places a C compiler gave for that header.

use super::{Encoder, Picture, Video};
use crate::capture::device::{system_function, Device};
use crate::capture::Res;
use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CStr};
use std::mem::offset_of;
use std::ptr::null_mut;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

const API: u32 = 11 | 1 << 24;
/// The version a structure starts with.
const fn version(n: u32) -> u32 {
    API | n << 16 | 7 << 28
}
/// The same, for the structures NVIDIA sets one more bit on.
const fn version_x(n: u32) -> u32 {
    version(n) | 1 << 31
}

const CODEC_H264: GUID = GUID::from_u128(0x6bc82762_4e63_4ca4_aa85_1e50f321f6bf);
const PROFILE_HIGH: GUID = GUID::from_u128(0xe7cbc309_4f7a_4b89_af2a_d537c92be310);
/// The third of seven, from fast to good. The fourth looks no better (VMAF 91.0 instead of 90.8, a game at 3440x1440 and
/// 120 fps), but keeps the encoder just busy enough there for the whole card to clock up: 28 W more for recording, not 6.
const PRESET: GUID = GUID::from_u128(0x36850110_3a07_441f_94d5_3670631f91f6);
const TUNING_LOW_LATENCY: u32 = 2;
const RC_VBR: u32 = 1;
const FORMAT_NV12: u32 = 1;
const NEED_MORE_INPUT: i32 = 17;
const ENCODER_BUSY: i32 = 18;

/// How many pictures are encoded at a time, and one to spare. The driver keeps some 8 MB of memory for each (at
/// 3440x1440), so no more than are used.
const BUFFERS: usize = crate::capture::AT_ONCE + 1;

#[repr(C)]
struct Functions {
    version: u32,
    reserved: u32,
    list: [*const c_void; 318],
}
const _: () = assert!(size_of::<Functions>() == 2552);

/// Where each function is in the list.
mod at {
    pub const INITIALIZE_ENCODER: usize = 11;
    pub const CREATE_BITSTREAM_BUFFER: usize = 14;
    pub const DESTROY_BITSTREAM_BUFFER: usize = 15;
    pub const ENCODE_PICTURE: usize = 16;
    pub const LOCK_BITSTREAM: usize = 17;
    pub const UNLOCK_BITSTREAM: usize = 18;
    pub const MAP_INPUT_RESOURCE: usize = 25;
    pub const UNMAP_INPUT_RESOURCE: usize = 26;
    pub const DESTROY_ENCODER: usize = 27;
    pub const OPEN_ENCODE_SESSION_EX: usize = 29;
    pub const REGISTER_RESOURCE: usize = 30;
    pub const UNREGISTER_RESOURCE: usize = 31;
    pub const GET_LAST_ERROR_STRING: usize = 37;
    pub const GET_ENCODE_PRESET_CONFIG_EX: usize = 39;
}

#[repr(C)]
struct OpenSession {
    version: u32,
    /// 0: DirectX.
    device_type: u32,
    device: *mut c_void,
    reserved: *mut c_void,
    api_version: u32,
    rest: [u32; 381],
}
const _: () = assert!(size_of::<OpenSession>() == 1552 && offset_of!(OpenSession, device) == 8 && offset_of!(OpenSession, api_version) == 24);

#[repr(C)]
struct RateControl {
    version: u32,
    mode: u32,
    const_qp: [u32; 3],
    average: u32,
    max: u32,
    buffer: u32,
    initial_delay: u32,
    rest: [u32; 23],
}
const _: () = assert!(size_of::<RateControl>() == 128 && offset_of!(RateControl, average) == 20 && offset_of!(RateControl, initial_delay) == 32);

/// How to read the picture's colours, as noted down in the stream.
#[repr(C)]
struct Vui {
    overscan: [u32; 2],
    signal_type_present: u32,
    format: u32,
    full_range: u32,
    colours_present: u32,
    primaries: u32,
    transfer: u32,
    matrix: u32,
    chroma_place_present: u32,
    chroma_place: [u32; 2],
    rest: [u32; 16],
}
const _: () = assert!(size_of::<Vui>() == 112 && offset_of!(Vui, matrix) == 32);

#[repr(C)]
struct H264 {
    flags: u32,
    level: u32,
    idr_period: u32,
    rest1: [u32; 15],
    vui: Vui,
    rest2: [u32; 402],
}
/// Parameter sets with every keyframe.
const REPEAT_PARAMETER_SETS: u32 = 1 << 12;
const _: () = assert!(size_of::<H264>() == 1792 && offset_of!(H264, idr_period) == 8 && offset_of!(H264, vui) == 72);

#[repr(C)]
struct Config {
    version: u32,
    profile: GUID,
    gop: u32,
    /// 1: no B-frames.
    p_interval: u32,
    mono: u32,
    /// 1: whole frames, not fields.
    field_mode: u32,
    mv_precision: u32,
    rate: RateControl,
    h264: H264,
    rest: [u64; 203],
}
const _: () = assert!(size_of::<Config>() == 3584 && offset_of!(Config, gop) == 20 && offset_of!(Config, field_mode) == 32);
const _: () = assert!(offset_of!(Config, rate) == 40 && offset_of!(Config, h264) == 168);

#[repr(C)]
struct PresetConfig {
    version: u32,
    config: PresetAligned,
    rest: [u64; 192],
}
/// The preset's settings start on a multiple of eight.
#[repr(C, align(8))]
struct PresetAligned(Config);
const _: () = assert!(size_of::<PresetConfig>() == 5128 && offset_of!(PresetConfig, config) == 8);

#[repr(C)]
struct Initialize {
    version: u32,
    codec: GUID,
    preset: GUID,
    width: u32,
    height: u32,
    shown_width: u32,
    shown_height: u32,
    fps_num: u32,
    fps_den: u32,
    asynchronous: u32,
    /// The encoder decides which pictures are keyframes.
    picks_types: u32,
    flags: u32,
    private_size: u32,
    private: *mut c_void,
    config: *mut Config,
    max_width: u32,
    max_height: u32,
    hints: [u32; 8],
    tuning: u32,
    rest: [u64; 208],
}
const _: () = assert!(size_of::<Initialize>() == 1808 && offset_of!(Initialize, width) == 36 && offset_of!(Initialize, fps_num) == 52);
const _: () = assert!(offset_of!(Initialize, picks_types) == 64 && offset_of!(Initialize, config) == 88 && offset_of!(Initialize, tuning) == 136);

#[repr(C)]
struct CreateBitstream {
    version: u32,
    unused: [u32; 3],
    buffer: *mut c_void,
    rest: [u64; 94],
}
const _: () = assert!(size_of::<CreateBitstream>() == 776 && offset_of!(CreateBitstream, buffer) == 16);

#[repr(C)]
struct Register {
    version: u32,
    /// 0: a DirectX texture.
    kind: u32,
    width: u32,
    height: u32,
    pitch: u32,
    sub_resource: u32,
    resource: *mut c_void,
    registered: *mut c_void,
    format: u32,
    /// 0: a picture to encode.
    usage: u32,
    rest: [u64; 186],
}
const _: () = assert!(size_of::<Register>() == 1536 && offset_of!(Register, resource) == 24 && offset_of!(Register, usage) == 44);

#[repr(C)]
struct Map {
    version: u32,
    sub_resource: u32,
    unused: *mut c_void,
    registered: *mut c_void,
    mapped: *mut c_void,
    format: u32,
    rest: [u64; 188],
}
const _: () = assert!(size_of::<Map>() == 1544 && offset_of!(Map, registered) == 16 && offset_of!(Map, format) == 32);

#[repr(C)]
struct Encode {
    version: u32,
    width: u32,
    height: u32,
    pitch: u32,
    flags: u32,
    index: u32,
    time: u64,
    duration: u64,
    input: *mut c_void,
    output: *mut c_void,
    event: *mut c_void,
    format: u32,
    /// 1: a whole frame.
    structure: u32,
    kind: u32,
    rest: [u64; 408],
}
const _: () = assert!(size_of::<Encode>() == 3344 && offset_of!(Encode, time) == 24 && offset_of!(Encode, input) == 40);
const _: () = assert!(offset_of!(Encode, format) == 64 && offset_of!(Encode, kind) == 72);

#[repr(C)]
struct Lock {
    version: u32,
    flags: u32,
    output: *mut c_void,
    slices: *mut u32,
    index: u32,
    status: u32,
    slice_count: u32,
    size: u32,
    time: u64,
    duration: u64,
    bytes: *const u8,
    rest: [u64; 185],
}
const _: () = assert!(size_of::<Lock>() == 1544 && offset_of!(Lock, output) == 8 && offset_of!(Lock, size) == 36);
const _: () = assert!(offset_of!(Lock, time) == 40 && offset_of!(Lock, bytes) == 56);

/// Everything zero (what the header asks of every field that isn't used), and the version.
macro_rules! new {
    ($t:ident, $version:expr) => {{
        // All of these are plain numbers and pointers.
        #[allow(unused_unsafe)]
        let mut s: Box<$t> = unsafe { Box::new(std::mem::zeroed()) };
        s.version = $version;
        s
    }};
}

/// Function number `$i`, called with the session first.
macro_rules! call {
    ($me:expr, $i:expr, ($($t:ty),*), $($a:expr),*) => {{
        let f: unsafe extern "system" fn(*mut c_void $(, $t)*) -> i32 = std::mem::transmute($me.functions.list[$i]);
        f($me.session $(, $a)*)
    }};
}

/// A picture being encoded.
struct Busy {
    mapped: *mut c_void,
    output: *mut c_void,
}

pub struct Nvenc {
    functions: Box<Functions>,
    session: *mut c_void,
    registered: Vec<*mut c_void>,
    outputs: Vec<*mut c_void>,
    free: Vec<*mut c_void>,
    busy: VecDeque<Busy>,
    _textures: Vec<ID3D11Texture2D>,
}

// The session may be used from any thread; this one is only used by one at a time.
unsafe impl Send for Nvenc {}

impl Nvenc {
    pub fn open(on: &Device, video: Video, textures: &[ID3D11Texture2D]) -> Res<Nvenc> {
        let missing = "NVIDIA's encoder isn't installed (nvEncodeAPI64.dll)";
        let mut functions = new!(Functions, version(2));
        unsafe {
            let newest = system_function("nvEncodeAPI64.dll", c"NvEncodeAPIGetMaxSupportedVersion").ok_or(missing)?;
            let create = system_function("nvEncodeAPI64.dll", c"NvEncodeAPICreateInstance").ok_or(missing)?;
            let newest: unsafe extern "system" fn(*mut u32) -> i32 = std::mem::transmute(newest);
            let create: unsafe extern "system" fn(*mut Functions) -> i32 = std::mem::transmute(create);
            let mut has = 0;
            if newest(&mut has) != 0 || has < (11 << 4 | 1) {
                return Err(format!("The NVIDIA driver is too old for this recorder (it has NVENC {}.{}, 11.1 is needed)", has >> 4, has & 15));
            }
            let r = create(&mut *functions);
            if r != 0 {
                return Err(format!("NVIDIA's encoder: NvEncodeAPICreateInstance failed with error {r}"));
            }
        }
        // From here on dropping it closes the session.
        let mut me = Nvenc { functions, session: null_mut(), registered: vec![], outputs: vec![], free: vec![], busy: VecDeque::new(), _textures: textures.to_vec() };
        unsafe {
            let mut open = new!(OpenSession, version(1));
            open.device = on.device.as_raw();
            open.api_version = API;
            let f: unsafe extern "system" fn(*mut OpenSession, *mut *mut c_void) -> i32 = std::mem::transmute(me.functions.list[at::OPEN_ENCODE_SESSION_EX]);
            let r = f(&mut *open, &mut me.session);
            me.check("opening a session", r)?;

            // Start from NVIDIA's own settings for this preset, and change what a recording needs.
            let mut preset = new!(PresetConfig, version_x(4));
            preset.config.0.version = version_x(7);
            let r = call!(me, at::GET_ENCODE_PRESET_CONFIG_EX, (GUID, GUID, u32, *mut PresetConfig), CODEC_H264, PRESET, TUNING_LOW_LATENCY, &mut *preset);
            me.check("reading the preset", r)?;
            let config = &mut preset.config.0;
            config.version = version_x(7);
            config.profile = PROFILE_HIGH;
            config.gop = video.fps;
            config.p_interval = 1;
            config.field_mode = 1;
            config.rate.version = version(1);
            config.rate.mode = RC_VBR;
            config.rate.average = video.bitrate;
            config.rate.max = video.peak();
            config.rate.buffer = video.buffer();
            config.rate.initial_delay = 0;
            config.h264.flags |= REPEAT_PARAMETER_SETS;
            config.h264.level = 0; // the lowest that fits, as NVIDIA advises
            config.h264.idr_period = video.fps;
            let vui = &mut config.h264.vui;
            vui.signal_type_present = 1;
            vui.format = 5; // unspecified
            vui.full_range = 0;
            vui.colours_present = 1;
            (vui.primaries, vui.transfer, vui.matrix) = (1, 1, 1); // BT.709

            let mut init = new!(Initialize, version_x(5));
            init.codec = CODEC_H264;
            init.preset = PRESET;
            (init.width, init.height) = (video.width, video.height);
            (init.shown_width, init.shown_height) = (video.width, video.height);
            (init.fps_num, init.fps_den) = (video.fps, 1);
            init.picks_types = 1;
            init.config = config;
            init.tuning = TUNING_LOW_LATENCY;
            let r = call!(me, at::INITIALIZE_ENCODER, (*mut Initialize), &mut *init);
            me.check("starting", r)?;

            for t in textures {
                let mut reg = new!(Register, version(3));
                (reg.width, reg.height) = (video.width, video.height);
                reg.resource = t.as_raw();
                reg.format = FORMAT_NV12;
                let r = call!(me, at::REGISTER_RESOURCE, (*mut Register), &mut *reg);
                me.check("registering a texture", r)?;
                me.registered.push(reg.registered);
            }
            for _ in 0..BUFFERS {
                let mut new = new!(CreateBitstream, version(1));
                let r = call!(me, at::CREATE_BITSTREAM_BUFFER, (*mut CreateBitstream), &mut *new);
                me.check("making room for its output", r)?;
                me.outputs.push(new.buffer);
            }
            me.free = me.outputs.clone();
        }
        Ok(me)
    }

    fn check(&self, what: &str, r: i32) -> Res<()> {
        let name = match r {
            0 => return Ok(()),
            1 => " (this card can't encode)",
            2 => " (this card isn't supported)",
            8 => " (invalid parameter)",
            10 => " (out of memory, or too many programs are recording at once)",
            12 => " (unsupported setting)",
            15 => " (the driver is too old)",
            _ => "",
        };
        let mut said = String::new();
        if !self.session.is_null() {
            unsafe {
                let f: unsafe extern "system" fn(*mut c_void) -> *const c_char = std::mem::transmute(self.functions.list[at::GET_LAST_ERROR_STRING]);
                let text = f(self.session);
                if !text.is_null() {
                    said = CStr::from_ptr(text).to_string_lossy().trim().to_string();
                }
            }
        }
        let said = if said.is_empty() { said } else { format!(": {said}") };
        Err(format!("NVIDIA's encoder: {what} failed with error {r}{name}{said}"))
    }
}

impl Encoder for Nvenc {
    fn submit(&mut self, texture: usize, slot: u64) -> Res<()> {
        let output = self.free.pop().ok_or("NVIDIA's encoder has no room for another picture")?;
        unsafe {
            let mut map = new!(Map, version(4));
            map.registered = self.registered[texture];
            let r = call!(self, at::MAP_INPUT_RESOURCE, (*mut Map), &mut *map);
            self.check("reading a texture", r)?;
            // On the list before anything can fail, so it's let go of whatever happens.
            self.busy.push_back(Busy { mapped: map.mapped, output });
            let desc = &self._textures[texture];
            let mut size = Default::default();
            desc.GetDesc(&mut size);
            let mut pic = new!(Encode, version_x(4));
            (pic.width, pic.height, pic.pitch) = (size.Width, size.Height, size.Width);
            pic.time = slot;
            pic.input = map.mapped;
            pic.output = output;
            pic.format = map.format;
            pic.structure = 1;
            let since = Instant::now();
            loop {
                match call!(self, at::ENCODE_PICTURE, (*mut Encode), &mut *pic) {
                    // Only happens with B-frames or lookahead, and then it's no mistake either.
                    NEED_MORE_INPUT => return Ok(()),
                    // "Try again in a few milliseconds."
                    ENCODER_BUSY if since.elapsed() < Duration::from_secs(1) => std::thread::sleep(Duration::from_millis(1)),
                    r => return self.check("encoding a picture", r),
                }
            }
        }
    }

    fn next(&mut self) -> Res<Option<Picture>> {
        let Some(Busy { mapped, output }) = self.busy.front().map(|b| Busy { ..*b }) else { return Ok(None) };
        unsafe {
            // Waits until the picture is done.
            let mut lock = new!(Lock, version(1));
            lock.output = output;
            let r = call!(self, at::LOCK_BITSTREAM, (*mut Lock), &mut *lock);
            self.check("waiting for a picture", r)?;
            let data = std::slice::from_raw_parts(lock.bytes, lock.size as usize).to_vec();
            let slot = lock.time;
            let r = call!(self, at::UNLOCK_BITSTREAM, (*mut c_void), output);
            self.check("letting go of a picture", r)?;
            let r = call!(self, at::UNMAP_INPUT_RESOURCE, (*mut c_void), mapped);
            self.check("letting go of a texture", r)?;
            self.busy.pop_front();
            self.free.push(output);
            Ok(Some(Picture { slot, data }))
        }
    }
}

impl Drop for Nvenc {
    fn drop(&mut self) {
        if self.session.is_null() {
            return;
        }
        unsafe {
            for b in &self.busy {
                call!(self, at::UNMAP_INPUT_RESOURCE, (*mut c_void), b.mapped);
            }
            for r in &self.registered {
                call!(self, at::UNREGISTER_RESOURCE, (*mut c_void), *r);
            }
            for o in &self.outputs {
                call!(self, at::DESTROY_BITSTREAM_BUFFER, (*mut c_void), *o);
            }
            call!(self, at::DESTROY_ENCODER, (),);
        }
    }
}
