//! Turns a screen frame into what the encoders take: NV12, BT.709, limited range, in the recording's size.
//!
//! Two small shaders do it on the graphics card. The same sums on every card, rather than each driver's own converter,
//! so what's right on one is right on all; and the frame never leaves the card.

use super::device::{system_function, Device, Vendor};
use super::{context, Res};
use windows::core::PCSTR;
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const SHADERS: &str = r"
Texture2D screen : register(t0);
SamplerState smooth : register(s0);
cbuffer C : register(b0) {
    float2 used;   // how much of the texture the screen fills
    float2 px;     // one pixel of the recording, in texture coordinates
    float spread;  // 1 when the picture is resized
    float3 unused;
};
struct V { float4 at : SV_Position; float2 uv : UV; };

V corner(uint i : SV_VertexID) {
    V v;
    float2 p = float2((i << 1) & 2, i & 2);
    v.uv = p * used;
    v.at = float4(p.x * 2 - 1, 1 - p.y * 2, 0, 1);
    return v;
}

float3 tap(float2 uv) { return screen.SampleLevel(smooth, min(uv, used - px * 0.01), 0).rgb; }

// When it's resized, four looks at each pixel's area rather than one at its middle, so thin lines don't flicker.
float3 area(float2 uv, float2 half_size) {
    return 0.25 * (tap(uv + half_size) + tap(uv - half_size) + tap(uv + half_size * float2(1, -1)) + tap(uv + half_size * float2(-1, 1)));
}

float luma(V v) : SV_Target {
    float3 c = spread > 0 ? area(v.uv, px * 0.25) : tap(v.uv);
    return (16 + 219 * dot(c, float3(0.2126, 0.7152, 0.0722))) / 255;
}

// One colour sample covers 2x2 pixels and, in H.264, sits level with the left two.
float2 chroma(V v) : SV_Target {
    float3 c = area(v.uv - float2(0.5, 0) * px, float2(0.5, 0.5 * spread) * px);
    float y = dot(c, float3(0.2126, 0.7152, 0.0722));
    return (128 + 224 * float2((c.b - y) / 1.8556, (c.r - y) / 1.5748)) / 255;
}
";

pub struct Converter {
    on: Device,
    corner: ID3D11VertexShader,
    luma: ID3D11PixelShader,
    chroma: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    numbers: ID3D11Buffer,
    size: (u32, u32),
    /// The latest picture. The encoders get copies: theirs are off limits until they're done with them.
    latest: Target,
    targets: Vec<Target>,
}

/// A picture for the encoder, and its two planes to draw on.
struct Target {
    texture: ID3D11Texture2D,
    luma: ID3D11RenderTargetView,
    chroma: ID3D11RenderTargetView,
}

fn compile(entry: &str, target: &str) -> Res<Vec<u8>> {
    type Compile = unsafe extern "system" fn(
        *const u8, usize, PCSTR, *const u8, *const u8, PCSTR, PCSTR, u32, u32, *mut Option<ID3DBlob>, *mut Option<ID3DBlob>,
    ) -> windows::core::HRESULT;
    let f = system_function("d3dcompiler_47.dll", c"D3DCompile").ok_or("d3dcompiler_47.dll is missing")?;
    let (entry, target) = (format!("{entry}\0"), format!("{target}\0"));
    let (mut code, mut errors) = (None, None);
    unsafe {
        let f: Compile = std::mem::transmute(f);
        let done = f(
            SHADERS.as_ptr(), SHADERS.len(), PCSTR::null(), std::ptr::null(), std::ptr::null(),
            PCSTR(entry.as_ptr()), PCSTR(target.as_ptr()), 1 << 15, 0, &mut code, &mut errors,
        );
        let bytes = |b: &ID3DBlob| std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec();
        match (done.ok(), code) {
            (Ok(()), Some(c)) => Ok(bytes(&c)),
            (e, _) => Err(format!("Shader {entry}: {e:?} {}", errors.as_ref().map(|b| String::from_utf8_lossy(&bytes(b)).into_owned()).unwrap_or_default())),
        }
    }
}

/// Where a picture of `from` goes in one of `to`: as large as fits, in the middle, on even pixels (x, y, w, h).
fn fit(from: (u32, u32), to: (u32, u32)) -> (u32, u32, u32, u32) {
    let scale = (to.0 as f64 / from.0 as f64).min(to.1 as f64 / from.1 as f64);
    let side = |f: u32, t: u32| {
        let s = (f as f64 * scale / 2.0).round() as u32 * 2;
        // Within a pixel or two of filling it (a rounded recording size): fill it.
        if s + 2 >= t { t } else { s.max(2) }
    };
    let (w, h) = (side(from.0, to.0), side(from.1, to.1));
    ((to.0 - w) / 4 * 2, (to.1 - h) / 4 * 2, w, h)
}

impl Converter {
    /// `count` pictures of `size` for the encoder. Black, until something is drawn.
    pub fn new(on: &Device, size: (u32, u32), count: usize) -> Res<Converter> {
        let (vs, ps_y, ps_c) = (compile("corner", "vs_5_0")?, compile("luma", "ps_5_0")?, compile("chroma", "ps_5_0")?);
        let d = &on.device;
        let fail = context("Couldn't set up the colour conversion");
        unsafe {
            (|| {
                let (mut corner, mut luma, mut chroma, mut sampler, mut numbers) = (None, None, None, None, None);
                d.CreateVertexShader(&vs, None, Some(&mut corner))?;
                d.CreatePixelShader(&ps_y, None, Some(&mut luma))?;
                d.CreatePixelShader(&ps_c, None, Some(&mut chroma))?;
                let clamp = D3D11_TEXTURE_ADDRESS_CLAMP;
                let desc = D3D11_SAMPLER_DESC { Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, AddressU: clamp, AddressV: clamp, AddressW: clamp, MaxLOD: f32::MAX, ..Default::default() };
                d.CreateSamplerState(&desc, Some(&mut sampler))?;
                let desc = D3D11_BUFFER_DESC { ByteWidth: 32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
                d.CreateBuffer(&desc, None, Some(&mut numbers))?;
                let targets = (0..count).map(|_| Target::new(on, size)).collect::<windows::core::Result<_>>()?;
                let latest = Target::new(on, size)?;
                latest.blacken(&on.context);
                Ok(Converter {
                    on: on.clone(), corner: corner.unwrap(), luma: luma.unwrap(), chroma: chroma.unwrap(),
                    sampler: sampler.unwrap(), numbers: numbers.unwrap(), size, latest, targets,
                })
            })()
        }
        .map_err(fail)
    }

    pub fn textures(&self) -> Vec<ID3D11Texture2D> {
        self.targets.iter().map(|t| t.texture.clone()).collect()
    }

    /// Draw a screen frame, of which `used` pixels are filled: it's the latest picture from now on.
    pub fn draw(&self, frame: &ID3D11Texture2D, used: (u32, u32)) -> Res<()> {
        let (c, t) = (&self.on.context, &self.latest);
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            frame.GetDesc(&mut desc);
            let mut view = None;
            self.on.device.CreateShaderResourceView(frame, None, Some(&mut view)).map_err(context("Couldn't read the screen frame"))?;
            let (x, y, w, h) = fit(used, self.size);
            let part = [used.0 as f32 / desc.Width as f32, used.1 as f32 / desc.Height as f32];
            let resized = (w, h) != used;
            let numbers: [f32; 8] = [part[0], part[1], part[0] / w as f32, part[1] / h as f32, resized as u32 as f32, 0.0, 0.0, 0.0];
            c.UpdateSubresource(&self.numbers, 0, None, numbers.as_ptr().cast(), 0, 0);
            if (w, h) != self.size {
                t.blacken(c);
            }
            c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.corner, None);
            c.VSSetConstantBuffers(0, Some(&[Some(self.numbers.clone())]));
            c.PSSetConstantBuffers(0, Some(&[Some(self.numbers.clone())]));
            c.PSSetShaderResources(0, Some(&[view]));
            c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            for (shader, plane, part) in [(&self.luma, &t.luma, 1.0), (&self.chroma, &t.chroma, 0.5)] {
                let area = D3D11_VIEWPORT { TopLeftX: x as f32 * part, TopLeftY: y as f32 * part, Width: w as f32 * part, Height: h as f32 * part, MinDepth: 0.0, MaxDepth: 1.0 };
                c.OMSetRenderTargets(Some(&[Some(plane.clone())]), None);
                c.RSSetViewports(Some(&[area]));
                c.PSSetShader(shader, None);
                c.Draw(3, 0);
            }
            c.OMSetRenderTargets(None, None);
            c.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(())
    }

    /// Put the latest picture in number `to` of those for the encoder.
    pub fn copy(&self, to: usize) {
        unsafe {
            self.on.context.CopyResource(&self.targets[to].texture, &self.latest.texture);
            // Sent off now, not when the queue is full: the encoder is about to read it, in the driver, past Direct3D.
            self.on.context.Flush();
        }
    }
}

impl Target {
    unsafe fn new(on: &Device, size: (u32, u32)) -> windows::core::Result<Target> {
        let drawn_on = D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0;
        // NVIDIA's encoder now and then read a later picture than the one it was handed (about one in 550), unless they're
        // marked as pictures for an encoder. A driver that doesn't take that mark together with the others does without it.
        if on.vendor == Vendor::Nvidia {
            if let Ok(marked) = Target::with(&on.device, size, drawn_on | D3D11_BIND_VIDEO_ENCODER.0) {
                return Ok(marked);
            }
        }
        Target::with(&on.device, size, drawn_on)
    }

    unsafe fn with(d: &ID3D11Device, (w, h): (u32, u32), flags: i32) -> windows::core::Result<Target> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
            BindFlags: flags as u32, ..Default::default()
        };
        let mut texture = None;
        d.CreateTexture2D(&desc, None, Some(&mut texture))?;
        let texture = texture.unwrap();
        let plane = |format| {
            let desc = D3D11_RENDER_TARGET_VIEW_DESC { Format: format, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D, ..Default::default() };
            let mut view = None;
            d.CreateRenderTargetView(&texture, Some(&desc), Some(&mut view)).map(|_| view.unwrap())
        };
        let (luma, chroma) = (plane(DXGI_FORMAT_R8_UNORM)?, plane(DXGI_FORMAT_R8G8_UNORM)?);
        Ok(Target { texture, luma, chroma })
    }

    unsafe fn blacken(&self, c: &ID3D11DeviceContext) {
        c.ClearRenderTargetView(&self.luma, &[16.0 / 255.0, 0.0, 0.0, 1.0]);
        c.ClearRenderTargetView(&self.chroma, &[128.0 / 255.0, 128.0 / 255.0, 0.0, 1.0]);
    }
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn a_screen_of_another_shape_gets_black_bars() {
        assert_eq!(fit((2560, 1440), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(fit((1366, 768), (1920, 1080)), (0, 0, 1920, 1080), "a pixel off is no reason for a bar");
        assert_eq!(fit((1920, 1200), (1920, 1080)), (96, 0, 1728, 1080));
        assert_eq!(fit((1280, 1024), (1920, 1080)), (284, 0, 1350, 1080), "4:3 or 5:4, as shooters like it");
    }
}
