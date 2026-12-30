//! The screen's frames, from Windows Graphics Capture.

use super::device::Device;
use super::{context, Res};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::core::{factory, h, Interface};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Threading::{
    CreateEventW, CreateWaitableTimerExW, SetEvent, SetWaitableTimer, WaitForMultipleObjects, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
    TIMER_ALL_ACCESS,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// How many frames there's room for. Windows copies the next one to a texture that's free: one it never used, or one of a
/// frame that's been closed. When there is none, it leaves the frame out.
pub const POOL: usize = 4;

/// Signalled when a frame has arrived, or the time is up.
struct Signal(HANDLE);
unsafe impl Send for Signal {}
unsafe impl Sync for Signal {}
impl Drop for Signal {
    fn drop(&mut self) {
        unsafe { let _ = CloseHandle(self.0); }
    }
}

pub struct Screen {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    size: SizeInt32,
    arrived: Arc<Signal>,
    /// To wait precisely: otherwise it can take 15 ms too long. Any Windows that can capture a monitor has these.
    timer: Signal,
    closed: Arc<AtomicBool>,
}

/// One frame, closed when it's dropped.
pub struct Frame {
    frame: Direct3D11CaptureFrame,
    pub texture: ID3D11Texture2D,
    /// The part of the texture the screen fills.
    pub size: (u32, u32),
    /// When it was on screen, in 100 ns on the performance counter's clock.
    pub at: i64,
    /// The game changed the screen's resolution: from the next frame on, Windows has new textures, all of them free.
    pub last_of_its_size: bool,
}

impl Frame {
    pub fn shot(&self) -> super::convert::Shot<'_> {
        (&self.texture, self.size)
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let _ = self.frame.Close();
    }
}

fn has(property: &windows::core::HSTRING) -> bool {
    ApiInformation::IsPropertyPresent(h!("Windows.Graphics.Capture.GraphicsCaptureSession"), property).unwrap_or(false)
}

impl Screen {
    /// Start capturing a monitor, with up to `max_fps` frames a second.
    pub fn new(on: &Device, monitor: HMONITOR, max_fps: u32) -> Res<Screen> {
        let fail = context("Windows couldn't capture the screen");
        (|| unsafe {
            let dxgi: IDXGIDevice = on.device.cast()?;
            let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            let item: GraphicsCaptureItem = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForMonitor(monitor)?;
            let size = item.Size()?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, POOL as i32, size)?;
            let arrived = Arc::new(Signal(CreateEventW(None, false, false, None)?));
            let closed = Arc::new(AtomicBool::new(false));
            let signal = arrived.clone();
            pool.FrameArrived(&TypedEventHandler::new(move |_, _| SetEvent(signal.0)))?;
            let (signal, gone) = (arrived.clone(), closed.clone());
            item.Closed(&TypedEventHandler::new(move |_, _| {
                gone.store(true, Ordering::SeqCst);
                SetEvent(signal.0)
            }))?;
            let session = pool.CreateCaptureSession(&item)?;
            // Newer Windows only (cursor: Windows 10 2004, border: Windows 11, rate: Windows 11 24H2). Without them the
            // recording still works.
            if has(h!("IsCursorCaptureEnabled")) {
                let _ = session.SetIsCursorCaptureEnabled(false);
            }
            if has(h!("IsBorderRequired")) {
                let _ = session.SetIsBorderRequired(false);
            }
            if has(h!("MinUpdateInterval")) {
                let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000_000 / max_fps as i64 });
            }
            session.StartCapture()?;
            let timer = Signal(CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)?);
            Ok(Screen { item, pool, session, device, size, arrived, timer, closed })
        })()
        .map_err(fail)
    }

    /// Wait until a frame arrives, or this many seconds have passed.
    pub fn wait(&self, secs: f64) {
        let due = -((secs * 1e7) as i64).max(1); // in 100 ns; negative: from now
        unsafe {
            let _ = SetWaitableTimer(self.timer.0, &due, 0, None, None, false);
            WaitForMultipleObjects(&[self.arrived.0, self.timer.0], false, (secs * 1000.0) as u32 + 20);
        }
    }

    /// The next frame that's waiting, if any. Err when the monitor has gone (switched off or unplugged).
    pub fn next(&mut self) -> Res<Option<Frame>> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(super::MONITOR_GONE.into());
        }
        // No frame is an error here too, so there's no telling them apart.
        let Ok(frame) = self.pool.TryGetNextFrame() else { return Ok(None) };
        let fail = context("Couldn't read a screen frame");
        let (mut frame, now) = (|| {
            let now = frame.ContentSize()?;
            let texture: ID3D11Texture2D = unsafe { frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
            let at = frame.SystemRelativeTime()?.Duration;
            let size = (now.Width.min(self.size.Width).max(1) as u32, now.Height.min(self.size.Height).max(1) as u32);
            Ok((Frame { frame, texture, size, at, last_of_its_size: false }, now))
        })()
        .map_err(fail)?;
        // The next frames get textures that fit.
        if now != self.size && now.Width > 0 && now.Height > 0 {
            frame.last_of_its_size = true;
            self.size = now;
            self.pool.Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, POOL as i32, now).map_err(context("Couldn't follow the new screen size"))?;
        }
        Ok(Some(frame))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        let _ = &self.item;
    }
}

/// The performance counter now, in 100 ns: the clock of [`Frame::at`].
pub fn counter() -> i64 {
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    let (mut now, mut rate) = (0i64, 0i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut now);
        let _ = QueryPerformanceFrequency(&mut rate);
    }
    (now as i128 * 10_000_000 / rate.max(1) as i128) as i64
}
