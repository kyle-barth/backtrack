//! Turns a screen frame into what the encoders take: NV12, BT.709, limited range, in the recording's size.
//!
//! Two small shaders do it on the graphics card. The same sums on every card, rather than each driver's own converter,
//! so what's right on one is right on all; and the frame never leaves the card. Two more tell whether a frame shows
//! anything that the picture before it didn't.

use super::device::{system_function, Device, Vendor};
use super::{context, Res};
use std::collections::VecDeque;
use windows::core::PCSTR;
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// How many places in a picture to look at (across, down) for anything new.
const LOOKS: (u32, u32) = (64, 36);
/// Answers the graphics card may still be working on.
const QUESTIONS: usize = 8;
/// The same for `count`: a fast game gets several frames ahead of a card that's fully busy.
const COUNTS: usize = 32;

const SHADERS: &str = r"
Texture2D screen : register(t0);
Texture2D<float> before : register(t1);  // how bright each of the LOOKS places was in the picture before this one
SamplerState smooth : register(s0);
cbuffer C : register(b0) {
    float2 used;   // how much of the texture the screen fills
    float2 px;     // one pixel of the recording, in texture coordinates
    float2 size;   // of the screen in the recording, in pixels
    float2 looks;  // LOOKS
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

float brightness(float2 uv) {
    float3 c = spread > 0 ? area(uv, px * 0.25) : tap(uv);
    return (16 + 219 * dot(c, float3(0.2126, 0.7152, 0.0722))) / 255;
}

float luma(V v) : SV_Target { return brightness(v.uv); }

// Each of its pixels stands for one place in the picture: how bright that is.
float look(float4 at : SV_Position) : SV_Target { return brightness((floor(at.xy / looks * size) + 0.5) * px); }

// The same places, but only draws those that were different in the picture before.
float differs(float4 at : SV_Position) : SV_Target {
    if (abs(look(at) - before.Load(int3(at.xy, 0))) < 1.0 / 255) discard;
    return 0;
}

// One colour sample covers 2x2 pixels and, in H.264, sits level with the left two.
float2 chroma(V v) : SV_Target {
    float3 c = area(v.uv - float2(0.5, 0) * px, float2(0.5, 0.5 * spread) * px);
    float y = dot(c, float3(0.2126, 0.7152, 0.0722));
    return (128 + 224 * float2((c.b - y) / 1.8556, (c.r - y) / 1.5748)) / 255;
}
";

/// A texture, and how much of it the screen fills.
pub type Shot<'a> = (&'a ID3D11Texture2D, (u32, u32));

pub struct Converter {
    on: Device,
    corner: ID3D11VertexShader,
    luma: ID3D11PixelShader,
    chroma: ID3D11PixelShader,
    look: ID3D11PixelShader,
    differs: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    numbers: ID3D11Buffer,
    size: (u32, u32),
    targets: Vec<Target>,
    /// What the clip's last picture showed in the LOOKS places: to draw on, and to look at. A copy, because the encoder may
    /// still be busy with the picture itself.
    before: (ID3D11RenderTargetView, ID3D11ShaderResourceView),
    /// Asked in turn: does this frame show anything new?
    questions: Vec<ID3D11Predicate>,
    turn: usize,
    /// Those whose answer is wanted here as well (see `news`), the oldest first.
    open: VecDeque<usize>,
    /// What the frame that came last showed in the LOOKS places (see `count`), and something to draw on that nobody looks at.
    last: (ID3D11RenderTargetView, ID3D11ShaderResourceView),
    nowhere: ID3D11RenderTargetView,
    counts: Vec<ID3D11Predicate>,
    count_turn: usize,
    counting: VecDeque<usize>,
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
    /// `count` pictures of `size` for the encoder.
    pub fn new(on: &Device, size: (u32, u32), count: usize) -> Res<Converter> {
        let vs = compile("corner", "vs_5_0")?;
        let (ps_y, ps_c) = (compile("luma", "ps_5_0")?, compile("chroma", "ps_5_0")?);
        let (ps_l, ps_d) = (compile("look", "ps_5_0")?, compile("differs", "ps_5_0")?);
        let d = &on.device;
        let fail = context("Couldn't set up the colour conversion");
        unsafe {
            (|| {
                let (mut corner, mut luma, mut chroma, mut look, mut differs) = (None, None, None, None, None);
                let (mut sampler, mut numbers) = (None, None);
                d.CreateVertexShader(&vs, None, Some(&mut corner))?;
                d.CreatePixelShader(&ps_y, None, Some(&mut luma))?;
                d.CreatePixelShader(&ps_c, None, Some(&mut chroma))?;
                d.CreatePixelShader(&ps_l, None, Some(&mut look))?;
                d.CreatePixelShader(&ps_d, None, Some(&mut differs))?;
                let clamp = D3D11_TEXTURE_ADDRESS_CLAMP;
                let desc = D3D11_SAMPLER_DESC { Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, AddressU: clamp, AddressV: clamp, AddressW: clamp, MaxLOD: f32::MAX, ..Default::default() };
                d.CreateSamplerState(&desc, Some(&mut sampler))?;
                let desc = D3D11_BUFFER_DESC { ByteWidth: 48, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
                d.CreateBuffer(&desc, None, Some(&mut numbers))?;
                let targets = (0..count).map(|_| Target::new(on, size)).collect::<windows::core::Result<_>>()?;
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: LOOKS.0, Height: LOOKS.1, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_R8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32, ..Default::default()
                };
                let looks = || -> windows::core::Result<_> {
                    let (mut texture, mut on_it, mut of_it) = (None, None, None);
                    d.CreateTexture2D(&desc, None, Some(&mut texture))?;
                    d.CreateRenderTargetView(texture.as_ref().unwrap(), None, Some(&mut on_it))?;
                    d.CreateShaderResourceView(texture.as_ref().unwrap(), None, Some(&mut of_it))?;
                    let on_it: ID3D11RenderTargetView = on_it.unwrap();
                    // Darker than black is in a recording, so the first frame is something new.
                    on.context.ClearRenderTargetView(&on_it, &[0.0; 4]);
                    Ok((on_it, of_it.unwrap()))
                };
                let (before, last, nowhere) = (looks()?, looks()?, looks()?.0);
                let question = |_| {
                    let mut q = None;
                    d.CreatePredicate(&D3D11_QUERY_DESC { Query: D3D11_QUERY_OCCLUSION_PREDICATE, MiscFlags: 0 }, Some(&mut q)).map(|_| q.unwrap())
                };
                let questions = (0..QUESTIONS).map(question).collect::<windows::core::Result<_>>()?;
                let counts = (0..COUNTS).map(question).collect::<windows::core::Result<_>>()?;
                Ok(Converter {
                    on: on.clone(), corner: corner.unwrap(), luma: luma.unwrap(), chroma: chroma.unwrap(), look: look.unwrap(), differs: differs.unwrap(),
                    sampler: sampler.unwrap(), numbers: numbers.unwrap(), size, targets, before, questions, turn: 0, open: VecDeque::new(),
                    last, nowhere, counts, count_turn: 0, counting: VecDeque::new(),
                })
            })()
        }
        .map_err(fail)
    }

    pub fn textures(&self) -> Vec<ID3D11Texture2D> {
        self.targets.iter().map(|t| t.texture.clone()).collect()
    }

    /// Draw a frame on picture `to`. Or the one that came before it, `left`, if that shows anything the last picture didn't.
    pub fn draw(&mut self, new: Shot, left: Option<Shot>, to: usize) -> Res<()> {
        let _alone = self.on.alone();
        let c = self.on.context.clone();
        unsafe {
            if let Some(left) = left {
                self.set_up(left)?;
                let anything = self.ask(to);
                // The card skips what comes next if the answer is the one that's named here.
                c.SetPredication(&anything, false);
                self.paint(left.1, to);
                c.SetPredication(None, false);
                self.set_up(new)?;
                c.SetPredication(&anything, true);
                self.paint(new.1, to);
                c.SetPredication(None, false);
            } else {
                self.set_up(new)?;
                self.paint(new.1, to);
            }
        }
        self.send_off();
        Ok(())
    }

    /// Draw a frame on picture `to`, whatever it shows. `news` says later whether that was anything the last picture didn't.
    pub fn draw_and_ask(&mut self, new: Shot, to: usize) -> Res<()> {
        let _alone = self.on.alone();
        unsafe {
            self.set_up(new)?;
            if self.open.len() < QUESTIONS - 1 {
                self.open.push_back(self.turn % QUESTIONS);
                self.ask(to);
            }
            self.paint(new.1, to);
        }
        self.send_off();
        Ok(())
    }

    /// The next answer to `draw_and_ask`, if the card has it by now.
    pub fn news(&mut self) -> Option<bool> {
        let any = self.answer(&self.questions[*self.open.front()?])?;
        self.open.pop_front();
        Some(any)
    }

    /// Have the card look whether this frame shows anything that the last one given here didn't. `counted` says later. False
    /// when it's too far behind with its answers, and doesn't look.
    pub fn count(&mut self, frame: Shot) -> Res<bool> {
        if self.counting.len() == COUNTS {
            return Ok(false);
        }
        let turn = self.count_turn % COUNTS;
        let _alone = self.on.alone();
        unsafe {
            self.set_up(frame)?;
            self.compare(&self.counts[turn], &self.last.1, &self.nowhere);
            self.pass(&self.look, &self.last.0, (0, 0, LOOKS.0, LOOKS.1), 1.0);
        }
        self.send_off();
        self.counting.push_back(turn);
        self.count_turn += 1;
        Ok(true)
    }

    /// The next answer to `count`, if the card has it by now.
    pub fn counted(&mut self) -> Option<bool> {
        let any = self.answer(&self.counts[*self.counting.front()?])?;
        self.counting.pop_front();
        Some(any)
    }

    fn answer(&self, question: &ID3D11Predicate) -> Option<bool> {
        // Stays as it is while there's no answer: that isn't an error.
        let mut any = -1i32;
        let _ = unsafe { self.on.context.GetData(question, Some((&mut any as *mut i32).cast()), 4, D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32) };
        (any >= 0).then_some(any > 0)
    }

    /// Now, not when the queue is full: the encoder is about to read the picture, in the driver, past Direct3D.
    fn send_off(&self) {
        unsafe {
            self.on.context.OMSetRenderTargets(None, None);
            self.on.context.PSSetShaderResources(0, Some(&[None]));
            self.on.context.Flush();
        }
    }

    /// Get ready to draw from this texture.
    unsafe fn set_up(&self, (texture, used): Shot) -> Res<()> {
        let c = &self.on.context;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let mut view = None;
        self.on.device.CreateShaderResourceView(texture, None, Some(&mut view)).map_err(context("Couldn't read the screen frame"))?;
        let (_, _, w, h) = fit(used, self.size);
        let part = [used.0 as f32 / desc.Width as f32, used.1 as f32 / desc.Height as f32];
        let resized = (w, h) != used;
        let numbers: [f32; 12] = [
            part[0], part[1], part[0] / w as f32, part[1] / h as f32, w as f32, h as f32, LOOKS.0 as f32, LOOKS.1 as f32,
            resized as u32 as f32, 0.0, 0.0, 0.0,
        ];
        c.UpdateSubresource(&self.numbers, 0, None, numbers.as_ptr().cast(), 0, 0);
        c.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        c.VSSetShader(&self.corner, None);
        c.VSSetConstantBuffers(0, Some(&[Some(self.numbers.clone())]));
        c.PSSetConstantBuffers(0, Some(&[Some(self.numbers.clone())]));
        c.PSSetShaderResources(0, Some(&[view]));
        c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
        Ok(())
    }

    /// Ask the card whether what's set up shows anything the last picture didn't. It counts the pixels it gets to draw, in a
    /// corner of picture `to`, which is painted over next.
    unsafe fn ask(&mut self, to: usize) -> ID3D11Predicate {
        let q = self.questions[self.turn % QUESTIONS].clone();
        self.turn += 1;
        self.compare(&q, &self.before.1, &self.targets[to].luma);
        q
    }

    /// The answer to `question` will be whether what's set up differs from `before` in any of the LOOKS places. Draws on `plane`.
    unsafe fn compare(&self, question: &ID3D11Predicate, before: &ID3D11ShaderResourceView, plane: &ID3D11RenderTargetView) {
        let c = &self.on.context;
        c.PSSetShaderResources(1, Some(&[Some(before.clone())]));
        c.Begin(question);
        self.pass(&self.differs, plane, (0, 0, LOOKS.0, LOOKS.1), 1.0);
        c.End(question);
        c.PSSetShaderResources(1, Some(&[None]));
    }

    /// Paint what's set up, `used` pixels of it, on picture `to`: that's the clip's last picture from now on.
    unsafe fn paint(&self, used: (u32, u32), to: usize) {
        let (t, place) = (&self.targets[to], fit(used, self.size));
        if (place.2, place.3) != self.size {
            t.blacken(&self.on.context);
        }
        self.pass(&self.luma, &t.luma, place, 1.0);
        self.pass(&self.chroma, &t.chroma, place, 0.5);
        self.pass(&self.look, &self.before.0, (0, 0, LOOKS.0, LOOKS.1), 1.0);
    }

    /// Have a shader fill part of a plane: `place` (x, y, w, h), which `scale` makes smaller.
    unsafe fn pass(&self, shader: &ID3D11PixelShader, plane: &ID3D11RenderTargetView, place: (u32, u32, u32, u32), scale: f32) {
        let c = &self.on.context;
        let [x, y, w, h] = [place.0, place.1, place.2, place.3].map(|v| v as f32 * scale);
        c.OMSetRenderTargets(Some(&[Some(plane.clone())]), None);
        c.RSSetViewports(Some(&[D3D11_VIEWPORT { TopLeftX: x, TopLeftY: y, Width: w, Height: h, MinDepth: 0.0, MaxDepth: 1.0 }]));
        c.PSSetShader(shader, None);
        c.Draw(3, 0);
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
