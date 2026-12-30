//! The graphics cards in this PC, and a Direct3D device on one of them.

use super::{context, Res};
use std::ffi::CStr;
use windows::core::{Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Vendor {
    Amd,
    Nvidia,
    Intel,
    Other,
}

pub struct Adapter {
    adapter: IDXGIAdapter1,
    pub name: String,
    pub vendor: Vendor,
    /// What Windows knows it by, until the next start.
    pub luid: i64,
}

/// The graphics cards, the one the monitor is plugged into first (recording on it needs no copy between cards), then
/// the ones with the most memory. And the monitor itself, by its device name (`\\.\DISPLAY1`).
pub fn adapters(monitor: &str) -> Res<(Vec<Adapter>, HMONITOR)> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(context("Couldn't list the graphics cards"))?;
    let mut found = Vec::new();
    let mut screen = None;
    let mut i = 0;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(i) } {
        i += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else { continue };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let mut drives = false;
        let mut o = 0;
        while let Ok(output) = unsafe { adapter.EnumOutputs(o) } {
            o += 1;
            let Ok(d) = (unsafe { output.GetDesc() }) else { continue };
            if text(&d.DeviceName) == monitor {
                drives = true;
                screen = Some(d.Monitor);
            }
        }
        let vendor = match desc.VendorId {
            0x1002 | 0x1022 => Vendor::Amd,
            0x10DE => Vendor::Nvidia,
            0x8086 => Vendor::Intel,
            _ => Vendor::Other,
        };
        let luid = (desc.AdapterLuid.HighPart as i64) << 32 | desc.AdapterLuid.LowPart as i64;
        found.push((!drives, std::cmp::Reverse(desc.DedicatedVideoMemory), Adapter { adapter, name: text(&desc.Description), vendor, luid }));
    }
    found.sort_by_key(|(elsewhere, memory, _)| (*elsewhere, *memory));
    let screen = screen.ok_or(super::MONITOR_GONE)?;
    Ok((found.into_iter().map(|f| f.2).collect(), screen))
}

fn text(wide: &[u16]) -> String {
    let end = wide.iter().position(|c| *c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..end]).trim().to_string()
}

#[derive(Clone)]
pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub vendor: Vendor,
}

/// Keeps other threads off the context until it's dropped.
pub struct Alone(Option<ID3D11Multithread>);

impl Drop for Alone {
    fn drop(&mut self) {
        if let Some(lock) = &self.0 {
            unsafe { lock.Leave() };
        }
    }
}

// Direct3D 11 devices may be used from any thread, and their context too once it's protected (Device::new).
unsafe impl Send for Device {}

impl Device {
    pub fn new(on: &Adapter) -> Res<Device> {
        let (mut device, mut ctx) = (None, None);
        unsafe {
            D3D11CreateDevice(
                &on.adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]), D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx),
            )
        }
        .map_err(context(super::NO_CARD))?;
        let (device, ctx) = (device.ok_or("No Direct3D device")?, ctx.ok_or("No Direct3D context")?);
        // The encoder works on a thread of its own.
        if let Ok(m) = ctx.cast::<ID3D11Multithread>() {
            unsafe { let _ = m.SetMultithreadProtected(true); }
        }
        // A game keeps the graphics card busy; the little work done here goes first, or frames would come late.
        if let Ok(d) = device.cast::<IDXGIDevice>() {
            unsafe { let _ = d.SetGPUThreadPriority(7); }
        }
        Ok(Device { device, context: ctx, vendor: on.vendor })
    }

    /// For calls that belong together: the encoder's thread uses the context too, in its driver.
    pub fn alone(&self) -> Alone {
        let lock = self.context.cast::<ID3D11Multithread>().ok();
        if let Some(lock) = &lock {
            unsafe { lock.Enter() };
        }
        Alone(lock)
    }

    /// Err once the graphics driver has crashed or been updated: everything made with this device is gone then.
    pub fn check(&self) -> Res<()> {
        unsafe { self.device.GetDeviceRemovedReason() }.map_err(context(super::DRIVER_RESET))
    }
}

/// A function from one of Windows' or the graphics driver's own DLLs, or None if this PC doesn't have it. Loaded when
/// it's needed: Backtrack has to start on a PC without that graphics card, or on an edition of Windows without media
/// features.
pub fn system_function(dll: &str, name: &CStr) -> Option<unsafe extern "system" fn() -> isize> {
    let wide: Vec<u16> = dll.encode_utf16().chain([0]).collect();
    unsafe {
        let module = LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        GetProcAddress(module, PCSTR(name.as_ptr().cast()))
    }
}
