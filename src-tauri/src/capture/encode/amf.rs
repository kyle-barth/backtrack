//! AMD's encoder, through AMF (amfrt64.dll, part of the driver).
//!
//! AMF's objects are COM-like: a pointer to a table of functions. Only the few used here are described, by their place
//! in the table. Those places, the property names and the numbers are from AMD's headers (AMF 1.5.3, MIT licence:
//! github.com/GPUOpen-LibrariesAndSDKs/AMF); AMD keeps them the same in later versions.

use super::{Encoder, Picture, Video};
use crate::capture::device::{system_function, Device};
use crate::capture::Res;
use std::ffi::c_void;
use std::ptr::null_mut;
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

/// The version the numbers here are from (1.5.3).
const VERSION: u64 = 1 << 48 | 5 << 32 | 3 << 16;

const OK: i32 = 0;
const REPEAT: i32 = 24;
const INPUT_FULL: i32 = 25;
const NEED_MORE_INPUT: i32 = 44;

const NV12: i32 = 1;
const DX11_0: i32 = 110;
const IID_BUFFER: GUID = GUID::from_u128(0xb04b7248_b6f0_4321_b691_baa4740f9fcb);

/// Where each function is in its object's table.
mod at {
    pub const RELEASE: usize = 1;
    pub const QUERY_INTERFACE: usize = 2;
    pub const SET_PROPERTY: usize = 3;
    pub const FACTORY_CREATE_CONTEXT: usize = 0;
    pub const FACTORY_CREATE_COMPONENT: usize = 1;
    pub const CONTEXT_TERMINATE: usize = 13;
    pub const CONTEXT_INIT_DX11: usize = 18;
    pub const CONTEXT_SURFACE_FROM_DX11: usize = 49;
    pub const COMPONENT_INIT: usize = 17;
    pub const COMPONENT_TERMINATE: usize = 19;
    pub const COMPONENT_SUBMIT_INPUT: usize = 22;
    pub const COMPONENT_QUERY_OUTPUT: usize = 23;
    pub const DATA_SET_PTS: usize = 19;
    pub const DATA_GET_PTS: usize = 20;
    pub const BUFFER_GET_SIZE: usize = 24;
    pub const BUFFER_GET_NATIVE: usize = 25;
}

type Raw = *mut *const *const c_void;

/// AMF's variant: a kind, then up to 16 bytes of value.
#[repr(C)]
#[derive(Clone, Copy)]
struct Variant {
    kind: i32,
    value: [u64; 2],
}
const _: () = assert!(size_of::<Variant>() == 24 && std::mem::offset_of!(Variant, value) == 8);

impl Variant {
    fn bool(v: bool) -> Variant {
        Variant { kind: 1, value: [v as u64, 0] }
    }
    fn int(v: i64) -> Variant {
        Variant { kind: 2, value: [v as u64, 0] }
    }
    fn size(w: u32, h: u32) -> Variant {
        Variant { kind: 5, value: [w as u64 | (h as u64) << 32, 0] }
    }
    fn rate(num: u32, den: u32) -> Variant {
        Variant { kind: 7, value: [num as u64 | (den as u64) << 32, 0] }
    }
}

/// Function number `$i` of an AMF object, called with that object first.
macro_rules! call {
    ($obj:expr, $i:expr, ($($t:ty),*) -> $r:ty, $($a:expr),*) => {{
        let obj: Raw = $obj;
        let f: unsafe extern "system" fn(Raw $(, $t)*) -> $r = std::mem::transmute(*(*obj).add($i));
        f(obj $(, $a)*)
    }};
}

/// A reference to an AMF object, released when it's dropped.
struct Ref(Raw);
impl Drop for Ref {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { call!(self.0, at::RELEASE, () -> i32,) };
        }
    }
}

fn check(what: &str, result: i32) -> Res<()> {
    let name = match result {
        OK => return Ok(()),
        4 => " (invalid argument)",
        10 => " (not supported)",
        17 => " (no device)",
        18 => " (DirectX failed)",
        30 => " (codec not supported)",
        _ => "",
    };
    Err(format!("AMD's encoder: {what} failed with error {result}{name}"))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

pub struct Amf {
    // In the order they're let go of.
    encoder: Ref,
    context: Ref,
    textures: Vec<ID3D11Texture2D>,
    video: Video,
}

// AMF's objects may be used from any thread; this one is only used by one at a time.
unsafe impl Send for Amf {}

impl Amf {
    pub fn open(on: &Device, video: Video, textures: &[ID3D11Texture2D]) -> Res<Amf> {
        let missing = "AMD's encoder isn't installed (amfrt64.dll)";
        unsafe {
            let version = system_function("amfrt64.dll", c"AMFQueryVersion").ok_or(missing)?;
            let init = system_function("amfrt64.dll", c"AMFInit").ok_or(missing)?;
            let version: unsafe extern "C" fn(*mut u64) -> i32 = std::mem::transmute(version);
            let init: unsafe extern "C" fn(u64, *mut Raw) -> i32 = std::mem::transmute(init);
            let mut theirs = 0;
            check("AMFQueryVersion", version(&mut theirs))?;
            // The factory belongs to the driver: never released.
            let mut factory: Raw = null_mut();
            check("AMFInit", init(VERSION.min(theirs), &mut factory))?;

            let mut context = Ref(null_mut());
            check("CreateContext", call!(factory, at::FACTORY_CREATE_CONTEXT, (*mut Raw) -> i32, &mut context.0))?;
            check("InitDX11", call!(context.0, at::CONTEXT_INIT_DX11, (*mut c_void, i32) -> i32, on.device.as_raw(), DX11_0))?;
            let mut encoder = Ref(null_mut());
            let id = wide("AMFVideoEncoderVCE_AVC");
            check("CreateComponent", call!(factory, at::FACTORY_CREATE_COMPONENT, (Raw, *const u16, *mut Raw) -> i32, context.0, id.as_ptr(), &mut encoder.0))?;

            let set = |name: &str, v: Variant| {
                let wide = wide(name);
                check(name, call!(encoder.0, at::SET_PROPERTY, (*const u16, Variant) -> i32, wide.as_ptr(), v))
            };
            let fps = video.fps;
            // Usage goes first: it sets all the others. 0: transcoding.
            set("Usage", Variant::int(0))?;
            set("Profile", Variant::int(100))?;
            set("FrameSize", Variant::size(video.width, video.height))?;
            set("FrameRate", Variant::rate(fps, 1))?;
            // 2: variable bitrate up to a peak.
            set("RateControlMethod", Variant::int(2))?;
            set("TargetBitrate", Variant::int(video.bitrate as i64))?;
            set("PeakBitrate", Variant::int(video.peak() as i64))?;
            set("VBVBufferSize", Variant::int(video.buffer() as i64))?;
            set("IDRPeriod", Variant::int(fps as i64))?;
            // Not every card knows all of these, and none is needed for a good recording. The colours (1: BT.709) are
            // only noted down in the stream: nothing is converted, in and out are the same.
            for (name, v) in [
                ("ProfileLevel", Variant::int(video.level() as i64)),
                ("QualityPreset", Variant::int(0)), // balanced
                ("BPicturesPattern", Variant::int(0)),
                ("HeaderInsertionSpacing", Variant::int(fps as i64)),
                ("FullRangeColor", Variant::bool(false)),
                ("InColorProfile", Variant::int(1)),
                ("InColorTransferChar", Variant::int(1)),
                ("InColorPrimaries", Variant::int(1)),
                ("OutColorProfile", Variant::int(1)),
                ("OutColorTransferChar", Variant::int(1)),
                ("OutColorPrimaries", Variant::int(1)),
            ] {
                let _ = set(name, v);
            }
            check("Init", call!(encoder.0, at::COMPONENT_INIT, (i32, i32, i32) -> i32, NV12, video.width as i32, video.height as i32))?;
            Ok(Amf { encoder, context, textures: textures.to_vec(), video })
        }
    }
}

impl Encoder for Amf {
    fn submit(&mut self, texture: usize, slot: u64) -> Res<()> {
        unsafe {
            let mut surface = Ref(null_mut());
            let native = self.textures[texture].as_raw();
            check("CreateSurfaceFromDX11Native", call!(self.context.0, at::CONTEXT_SURFACE_FROM_DX11, (*mut c_void, *mut Raw, *mut c_void) -> i32, native, &mut surface.0, null_mut()))?;
            call!(surface.0, at::DATA_SET_PTS, (i64) -> (), self.video.time(slot));
            // Its queue holds far more than there are textures, so full means it has stopped working.
            for _ in 0..1000 {
                match call!(self.encoder.0, at::COMPONENT_SUBMIT_INPUT, (Raw) -> i32, surface.0) {
                    INPUT_FULL => std::thread::sleep(std::time::Duration::from_millis(1)),
                    NEED_MORE_INPUT => return Ok(()),
                    r => return check("SubmitInput", r),
                }
            }
            Err("AMD's encoder stopped taking pictures".into())
        }
    }

    fn next(&mut self) -> Res<Option<Picture>> {
        unsafe {
            let mut data = Ref(null_mut());
            match call!(self.encoder.0, at::COMPONENT_QUERY_OUTPUT, (*mut Raw) -> i32, &mut data.0) {
                REPEAT | NEED_MORE_INPUT => return Ok(None),
                r => check("QueryOutput", r)?,
            }
            if data.0.is_null() {
                return Ok(None);
            }
            let time = call!(data.0, at::DATA_GET_PTS, () -> i64,);
            let mut buffer = Ref(null_mut());
            check("QueryInterface", call!(data.0, at::QUERY_INTERFACE, (*const GUID, *mut Raw) -> i32, &IID_BUFFER, &mut buffer.0))?;
            let size = call!(buffer.0, at::BUFFER_GET_SIZE, () -> usize,);
            let bytes = call!(buffer.0, at::BUFFER_GET_NATIVE, () -> *const u8,);
            if bytes.is_null() {
                return Err("AMD's encoder gave an empty picture".into());
            }
            Ok(Some(Picture { slot: self.video.slot(time), data: std::slice::from_raw_parts(bytes, size).to_vec() }))
        }
    }
}

impl Drop for Amf {
    fn drop(&mut self) {
        unsafe {
            call!(self.encoder.0, at::COMPONENT_TERMINATE, () -> i32,);
            call!(self.context.0, at::CONTEXT_TERMINATE, () -> i32,);
        }
    }
}
