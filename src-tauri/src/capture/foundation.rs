//! Media Foundation: Windows' own encoders (sound for every recording; video on Intel's graphics).
//!
//! Its functions are looked up when they're needed, not linked: the N editions of Windows come without it, and
//! Backtrack has to start there all the same.

use super::device::system_function;
use super::{context, Res};
use std::ffi::{c_void, CStr};
use std::ptr::null_mut;
use std::sync::OnceLock;
use windows::core::{Interface, BOOL, GUID, HRESULT};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoIncrementMTAUsage, CoTaskMemFree};

type Function = unsafe extern "system" fn() -> isize;

fn function(name: &CStr) -> Res<Function> {
    system_function("mfplat.dll", name).ok_or_else(|| "Windows' media features aren't installed (Settings > System > Optional features > Media Feature Pack)".into())
}

/// Start Media Foundation, once. Also lets every thread of this process use COM without setting it up first.
pub fn start() -> Res<()> {
    static STARTED: OnceLock<Res<()>> = OnceLock::new();
    STARTED
        .get_or_init(|| unsafe {
            CoIncrementMTAUsage().map_err(context("Couldn't start COM"))?;
            let f: unsafe extern "system" fn(u32, u32) -> HRESULT = std::mem::transmute(function(c"MFStartup")?);
            // 1: without its network part.
            f(MF_VERSION, 1).ok().map_err(context("Couldn't start Media Foundation"))
        })
        .clone()
}

/// Call one of its functions that makes something: the arguments, then a place for the new object.
macro_rules! make {
    ($name:literal, ($($t:ty),*), $($a:expr),*) => {{
        let mut made: *mut c_void = null_mut();
        let f: unsafe extern "system" fn($($t,)* *mut *mut c_void) -> HRESULT = std::mem::transmute(function($name)?);
        f($($a,)* &mut made).ok().map_err(context("Media Foundation"))?;
        Ok(Interface::from_raw(made))
    }};
}

pub fn media_type() -> Res<IMFMediaType> {
    unsafe { make!(c"MFCreateMediaType", (),) }
}

pub fn sample() -> Res<IMFSample> {
    unsafe { make!(c"MFCreateSample", (),) }
}

pub fn memory(size: u32) -> Res<IMFMediaBuffer> {
    unsafe { make!(c"MFCreateMemoryBuffer", (u32), size) }
}

/// A texture as a buffer an encoder takes.
pub fn texture(t: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D) -> Res<IMFMediaBuffer> {
    let id = windows::Win32::Graphics::Direct3D11::ID3D11Texture2D::IID;
    unsafe { make!(c"MFCreateDXGISurfaceBuffer", (*const GUID, *mut c_void, u32, BOOL), &id, t.as_raw(), 0, false.into()) }
}

/// Shares a Direct3D device with an encoder.
pub fn device_manager(on: &super::device::Device) -> Res<IMFDXGIDeviceManager> {
    unsafe {
        let mut token = 0u32;
        let manager: Res<IMFDXGIDeviceManager> = make!(c"MFCreateDXGIDeviceManager", (*mut u32), &mut token);
        let manager = manager?;
        manager.ResetDevice(&on.device, token).map_err(context("Media Foundation"))?;
        Ok(manager)
    }
}

/// The hardware encoders from NV12 to H.264 on one graphics card (by its LUID), the best first.
pub fn hardware_encoders(luid: i64) -> Res<Vec<IMFActivate>> {
    unsafe {
        let only: Res<IMFAttributes> = (|| {
            let mut made: *mut c_void = null_mut();
            let f: unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT = std::mem::transmute(function(c"MFCreateAttributes")?);
            f(&mut made, 1).ok().map_err(context("Media Foundation"))?;
            Ok(Interface::from_raw(made))
        })();
        let only = only?;
        only.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid.to_ne_bytes()).map_err(context("Media Foundation"))?;
        let kind = |sub| MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: sub };
        let (from, to) = (kind(MFVideoFormat_NV12), kind(MFVideoFormat_H264));
        type Enum = unsafe extern "system" fn(GUID, i32, *const MFT_REGISTER_TYPE_INFO, *const MFT_REGISTER_TYPE_INFO, *mut c_void, *mut *mut Option<IMFActivate>, *mut u32) -> HRESULT;
        let f: Enum = std::mem::transmute(function(c"MFTEnum2")?);
        let (mut list, mut count) = (null_mut(), 0);
        let flags = MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0;
        f(MFT_CATEGORY_VIDEO_ENCODER, flags, &from, &to, only.as_raw(), &mut list, &mut count).ok().map_err(context("Couldn't list the video encoders"))?;
        let found = (0..count as usize).filter_map(|i| std::ptr::read(list.add(i))).collect();
        CoTaskMemFree(Some(list as *const c_void));
        Ok(found)
    }
}

/// The bytes in a sample.
pub fn bytes(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let (mut at, mut len) = (null_mut(), 0);
        buffer.Lock(&mut at, None, Some(&mut len))?;
        let data = std::slice::from_raw_parts(at, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(data)
    }
}
