use crate::{
    language::{tr, tr_error},
    model::{self, Phase},
};
use std::{f32::consts::TAU, path::Path};
use windows::{
    core::*,
    Foundation::Numerics::Matrix3x2,
    Win32::{
        Foundation::*,
        Graphics::{
            Direct2D::{Common::*, *},
            Direct3D::*,
            Direct3D11::*,
            DirectWrite::*,
            Dxgi::{Common::*, *},
            Imaging::*,
        },
        System::Com::*,
        UI::Shell::SHCreateMemStream,
    },
};

/// The fixed window size in logical pixels.
pub const WIDTH: f32 = 860.;
pub const HEIGHT: f32 = 500.;
/// Seconds of intro animation; input is ignored until it ends.
pub const INTRO: f32 = 1.;
const COLUMN_X: f32 = 524.;
const COLUMN_W: f32 = 306.;
/// Where the dark fade behind the text column begins.
const SCRIM_X: f32 = COLUMN_X - 150.;
/// The left part of the window, where the portal is unobstructed by text.
pub const PORTAL_WIDTH: f32 = COLUMN_X - 40.;
/// The portal's vanishing point, behind the logo.
const CENTER: (f32, f32) = (258., 256.);
const LOGO_WIDTH: f32 = 88.;
const RED: [f32; 3] = [0.91, 0.11, 0.25];
const BUTTON_H: f32 = 38.;

#[derive(Clone, Copy, Default, Debug)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
    fn d2(self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.x + self.w,
            bottom: self.y + self.h,
        }
    }
    fn inflate(self, n: f32) -> Self {
        Self::new(self.x - n, self.y - n, self.w + 2. * n, self.h + 2. * n)
    }
    /// Flipped across the span `w` wide from `x`, when `rtl`.
    fn mirrored(self, rtl: bool, x: f32, w: f32) -> Self {
        if rtl {
            Self::new(2. * x + w - self.x - self.w, self.y, self.w, self.h)
        } else {
            self
        }
    }
}
#[derive(Default)]
pub struct Layout {
    pub install: Rect,
    pub checkbox: Rect,
    pub close: Rect,
    pub minimize: Rect,
    pub secondary: Rect,
}
pub struct View<'a> {
    pub model: &'a model::Model,
    pub strings: &'a serde_json::Value,
    /// The Windows locale name of the language.
    pub locale: PCWSTR,
    /// Lay the text column out right to left.
    pub rtl: bool,
    pub previous: bool,
    /// Seconds since the window opened, for the intro.
    pub elapsed: f32,
    /// Accumulated portal time; it runs faster while downloading.
    pub portal: f32,
    /// Fade-in of the text column after its content changes.
    pub content: f32,
    pub focus: Option<usize>,
    pub progress: f32,
    pub active_step: f32,
    /// Install, minimize, close, "Install anyway".
    pub hover_amount: [f32; 4],
    pub check_amount: f32,
    pub error_amount: f32,
}
/// Whether text starts, by its first letter, in a right-to-left script.
fn starts_rtl(text: &str) -> bool {
    text.chars()
        .find(|c| c.is_alphabetic())
        .is_some_and(|c| matches!(c as u32, 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF))
}

/// One light streak in the portal, flying from the logo toward the viewer.
struct Streak {
    angle: f32,
    phase: f32,
    speed: f32,
    depth: f32,
    width: f32,
    bright: f32,
}
const STREAKS: usize = 96;
/// Radius at which streaks appear, just outside the logo.
const PORTAL_INNER: f32 = 46.;
/// Closest depth; at this point a streak has left the window.
const PORTAL_NEAR: f32 = 0.065;
/// Radians of spiral per e-fold of radius.
const TWIST: f32 = 0.55;
const SPIN: f32 = 0.06;
fn noise(i: u32, k: u32) -> f32 {
    let mut x = i.wrapping_mul(0x9E37_79B1) ^ k.wrapping_mul(0x85EB_CA77) ^ 0x2545_F491;
    x ^= x >> 15;
    x = x.wrapping_mul(0x2C1B_3C6D);
    x ^= x >> 12;
    x = x.wrapping_mul(0x297A_2D39);
    x ^= x >> 15;
    x as f32 / u32::MAX as f32
}
fn streaks() -> Vec<Streak> {
    (0..STREAKS as u32)
        .map(|i| Streak {
            angle: TAU * (i as f32 + 0.8 * noise(i, 1)) / STREAKS as f32,
            phase: noise(i, 2),
            speed: 0.16 + 0.16 * noise(i, 3),
            depth: 0.05 + 0.16 * noise(i, 4),
            width: 0.7 + 1.1 * noise(i, 5),
            bright: 0.25 + 0.75 * noise(i, 6).powi(2),
        })
        .collect()
}
fn spiral(angle: f32, r: f32) -> D2D_POINT_2F {
    let theta = angle + TWIST * (r / PORTAL_INNER).ln();
    D2D_POINT_2F {
        x: CENTER.0 + r * theta.cos(),
        y: CENTER.1 + r * theta.sin(),
    }
}
fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

pub struct Renderer {
    frame_ready: HANDLE,
    dc: ID2D1DeviceContext,
    swap: IDXGISwapChain1,
    target: ID2D1Bitmap1,
    /// Offscreen layer for the streaks, so they can bloom.
    light: ID2D1Bitmap1,
    bloom: ID2D1Effect,
    logo_blur: ID2D1Effect,
    tint: ID2D1Effect,
    glow: ID2D1Effect,
    /// Faint static spokes, drawn rotated each frame.
    fibers: ID2D1PathGeometry1,
    streak: [ID2D1LinearGradientBrush; 2],
    halo: [ID2D1RadialGradientBrush; 2],
    scrim: ID2D1LinearGradientBrush,
    streaks: Vec<Streak>,
    dw: IDWriteFactory,
    brush: ID2D1SolidColorBrush,
    factory: ID2D1Factory1,
    stroke: ID2D1StrokeStyle,
    /// Rendering on WARP: skip the bloom and draw at half rate to spare the CPU.
    software: bool,
    /// The graphics card, for the log.
    adapter: String,
}
impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.frame_ready);
        }
    }
}
fn color(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}
fn point(x: f32, y: f32) -> D2D_POINT_2F {
    D2D_POINT_2F { x, y }
}
impl Renderer {
    pub fn frame_ready(&self) -> HANDLE {
        self.frame_ready
    }
    pub fn describe(&self) -> String {
        let how = if self.software { ", in software" } else { "" };
        format!("{}{how}", self.adapter)
    }
    pub unsafe fn present(&self) -> Result<()> {
        self.swap
            .Present(if self.software { 2 } else { 1 }, DXGI_PRESENT(0))
            .ok()
    }
    pub unsafe fn capture(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        let size = self.target.GetPixelSize();
        let copy = self.dc.CreateBitmap(
            size,
            None,
            0,
            &D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: 96.,
                dpiY: 96.,
                bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            },
        )?;
        copy.CopyFromBitmap(None, &self.target, None)?;
        let mapped = copy.Map(D2D1_MAP_OPTIONS_READ)?;
        let result = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(path)?;
            let bytes = size.width * size.height * 4;
            file.write_all(b"BM")?;
            file.write_all(&(54 + bytes).to_le_bytes())?;
            file.write_all(&[0; 4])?;
            file.write_all(&54u32.to_le_bytes())?;
            file.write_all(&40u32.to_le_bytes())?;
            file.write_all(&size.width.to_le_bytes())?;
            file.write_all(&(-(size.height as i32)).to_le_bytes())?;
            file.write_all(&1u16.to_le_bytes())?;
            file.write_all(&32u16.to_le_bytes())?;
            file.write_all(&[0; 24])?;
            for y in 0..size.height {
                file.write_all(std::slice::from_raw_parts(
                    mapped.bits.add((y * mapped.pitch) as usize),
                    (size.width * 4) as usize,
                ))?;
            }
            Ok(())
        })();
        copy.Unmap()?;
        result.map_err(|e| Error::new(E_FAIL, e.to_string()))
    }
    pub unsafe fn new(hwnd: HWND, dpi: f32, software: bool) -> Result<Self> {
        let mut device = None;
        let mut software = software;
        let hardware = if software {
            D3D_DRIVER_TYPE_WARP
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        if D3D11CreateDevice(
            None,
            hardware,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .is_err()
        {
            software = true;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
        }
        let device = device.ok_or_else(|| Error::from_hresult(E_FAIL))?;
        let dxgi: IDXGIDevice = device.cast()?;
        let adapter = dxgi.GetAdapter()?;
        // Microsoft's Basic Render Driver (vendor 0x1414) is software rendering too.
        let description = adapter.GetDesc().unwrap_or_default();
        software |= description.VendorId == 0x1414;
        let name = String::from_utf16_lossy(&description.Description);
        let factory: IDXGIFactory2 = adapter.GetParent()?;
        let size = D2D_SIZE_U {
            width: (WIDTH * dpi / 96.).round() as u32,
            height: (HEIGHT * dpi / 96.).round() as u32,
        };
        let swap = factory.CreateSwapChainForHwnd(
            &device,
            hwnd,
            &DXGI_SWAP_CHAIN_DESC1 {
                Width: size.width,
                Height: size.height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
                ..Default::default()
            },
            None,
            None,
        )?;
        factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
        let factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let dc = factory
            .CreateDevice(&dxgi)?
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
        let surface: IDXGISurface = swap.GetBuffer(0)?;
        let target = dc.CreateBitmapFromDxgiSurface(
            &surface,
            Some(&D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            }),
        )?;
        dc.SetTarget(&target);
        dc.SetDpi(dpi, dpi);
        dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let light = dc.CreateBitmap(
            size,
            None,
            0,
            &D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                ..Default::default()
            },
        )?;
        let bloom = dc.CreateEffect(&CLSID_D2D1GaussianBlur)?;
        bloom.SetInput(0, &light, true);
        Self::property(
            &bloom,
            D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
            &4f32,
        )?;
        let logo = Self::png(&dc, include_bytes!("../assets/logo.png"), 192.)?;
        let compensation = dc.CreateEffect(&CLSID_D2D1DpiCompensation)?;
        compensation.SetInput(0, &logo, true);
        Self::property(
            &compensation,
            D2D1_DPICOMPENSATION_PROP_INPUT_DPI.0 as u32,
            &[192f32, 192.],
        )?;
        let logo_blur = dc.CreateEffect(&CLSID_D2D1GaussianBlur)?;
        logo_blur.SetInput(0, &compensation.GetOutput()?, true);
        let tint = dc.CreateEffect(&CLSID_D2D1ColorMatrix)?;
        tint.SetInput(0, &logo_blur.GetOutput()?, true);
        let glow = dc.CreateEffect(&CLSID_D2D1Shadow)?;
        glow.SetInput(0, &tint.GetOutput()?, true);
        Self::property(
            &glow,
            D2D1_SHADOW_PROP_BLUR_STANDARD_DEVIATION.0 as u32,
            &22f32,
        )?;
        let stops = |stops: &[(f32, D2D1_COLOR_F)]| {
            let stops: Vec<_> = stops
                .iter()
                .map(|&(position, color)| D2D1_GRADIENT_STOP { position, color })
                .collect();
            dc.CreateGradientStopCollection(
                &stops,
                D2D1_COLOR_SPACE_SRGB,
                D2D1_COLOR_SPACE_SRGB,
                D2D1_BUFFER_PRECISION_8BPC_UNORM,
                D2D1_EXTEND_MODE_CLAMP,
                D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
            )
        };
        let linear = |collection: &ID2D1GradientStopCollection1| {
            dc.CreateLinearGradientBrush(
                &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: point(0., 0.),
                    endPoint: point(1., 0.),
                },
                None,
                collection,
            )
        };
        let radial = |collection: &ID2D1GradientStopCollection1| {
            dc.CreateRadialGradientBrush(
                &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                    center: point(CENTER.0, CENTER.1),
                    gradientOriginOffset: point(0., 0.),
                    radiusX: 210.,
                    radiusY: 210.,
                },
                None,
                collection,
            )
        };
        let streak_stops = |r, g, b| {
            stops(&[
                (0., color(r, g, b, 0.)),
                (0.75, color(r, g, b, 0.75)),
                (1., color(r, g, b, 1.)),
            ])
        };
        let halo_stops = |r, g, b| {
            stops(&[
                (0., color(r, g, b, 0.13)),
                (0.4, color(r, g, b, 0.05)),
                (1., color(r, g, b, 0.)),
            ])
        };
        let streak = [
            linear(&streak_stops(1., 1., 1.)?)?,
            linear(&streak_stops(RED[0], RED[1], RED[2])?)?,
        ];
        let halo = [
            radial(&halo_stops(1., 1., 1.)?)?,
            radial(&halo_stops(RED[0], RED[1], RED[2])?)?,
        ];
        // Darkens the right side so the text column reads over the streaks.
        let scrim = linear(&stops(&[
            (0., color(0., 0., 0., 0.)),
            (1., color(0., 0., 0., 0.8)),
        ])?)?;
        scrim.SetStartPoint(point(SCRIM_X, 0.));
        scrim.SetEndPoint(point(COLUMN_X + 10., 0.));
        let fibers = factory.CreatePathGeometry()?;
        {
            let sink = fibers.Open()?;
            for i in 0..110u32 {
                let angle = TAU * (i as f32 + noise(i, 7)) / 110.;
                let start = PORTAL_INNER * (1.4 + 2. * noise(i, 8));
                sink.BeginFigure(spiral(angle, start), D2D1_FIGURE_BEGIN_HOLLOW);
                let mut r = start;
                while r < 720. {
                    r *= 1.25;
                    sink.AddLine(spiral(angle, r));
                }
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
            }
            sink.Close()?;
        }
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let brush = dc.CreateSolidColorBrush(&color(1., 1., 1., 1.), None)?;
        let stroke = factory.CreateStrokeStyle(
            &D2D1_STROKE_STYLE_PROPERTIES1 {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 10.,
                dashStyle: D2D1_DASH_STYLE_SOLID,
                dashOffset: 0.,
                transformType: D2D1_STROKE_TRANSFORM_TYPE_NORMAL,
            },
            None,
        )?;
        let swap2: IDXGISwapChain2 = swap.cast()?;
        swap2.SetMaximumFrameLatency(1)?;
        let frame_ready = swap2.GetFrameLatencyWaitableObject();
        if frame_ready.is_invalid() {
            return Err(Error::from_hresult(E_FAIL));
        }
        Ok(Self {
            frame_ready,
            dc,
            swap,
            target,
            light,
            bloom,
            logo_blur,
            tint,
            glow,
            fibers,
            streak,
            halo,
            scrim,
            streaks: streaks(),
            dw,
            brush,
            factory,
            stroke: stroke.into(),
            software,
            adapter: name.split('\0').next().unwrap_or_default().into(),
        })
    }
    unsafe fn property<T>(effect: &ID2D1Effect, index: u32, value: &T) -> Result<()> {
        effect.SetValue(
            index,
            D2D1_PROPERTY_TYPE_UNKNOWN,
            std::slice::from_raw_parts((value as *const T).cast(), std::mem::size_of::<T>()),
        )
    }
    unsafe fn png(dc: &ID2D1DeviceContext, bytes: &[u8], dpi: f32) -> Result<ID2D1Bitmap1> {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = SHCreateMemStream(Some(bytes)).ok_or_else(Error::from_win32)?;
        let frame = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)?
            .GetFrame(0)?;
        let convert = factory.CreateFormatConverter()?;
        convert.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.,
            WICBitmapPaletteTypeCustom,
        )?;
        dc.CreateBitmapFromWicBitmap(
            &convert,
            Some(&D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                ..Default::default()
            }),
        )
    }
    unsafe fn color(&self, r: f32, g: f32, b: f32, a: f32) {
        self.brush.SetColor(&color(r, g, b, a));
    }
    unsafe fn fill(&self, r: Rect, radius: f32, c: D2D1_COLOR_F) {
        self.brush.SetColor(&c);
        self.dc.FillRoundedRectangle(
            &D2D1_ROUNDED_RECT {
                rect: r.d2(),
                radiusX: radius,
                radiusY: radius,
            },
            &self.brush,
        );
    }
    unsafe fn outline(&self, r: Rect, radius: f32, c: D2D1_COLOR_F, width: f32) {
        self.brush.SetColor(&c);
        let inset = width / 2.;
        self.dc.DrawRoundedRectangle(
            &D2D1_ROUNDED_RECT {
                rect: r.inflate(-inset).d2(),
                radiusX: radius,
                radiusY: radius,
            },
            &self.brush,
            width,
            None,
        );
    }
    unsafe fn line(&self, x: f32, y: f32, x2: f32, y2: f32, alpha: f32, width: f32) {
        self.color(1., 1., 1., alpha);
        self.dc
            .DrawLine(point(x, y), point(x2, y2), &self.brush, width, &self.stroke);
    }
    /// Line height for a font size: titles sit tight, body text breathes.
    fn line_height(size: f32) -> f32 {
        (size * if size >= 20. { 1.2 } else { 1.5 }).round()
    }
}

/// Text drawing for one frame, in the frame's language. In right-to-left
/// text, `START` is the right edge.
#[derive(Clone, Copy)]
struct Text<'a> {
    r: &'a Renderer,
    locale: PCWSTR,
    rtl: bool,
}
impl Text<'_> {
    unsafe fn layout(
        &self,
        text: &str,
        size: f32,
        weight: i32,
        width: f32,
        align: DWRITE_TEXT_ALIGNMENT,
    ) -> Result<IDWriteTextLayout> {
        // Segoe UI ships with every supported Windows version. For scripts it
        // lacks, such as Chinese, DirectWrite falls back to a system font
        // chosen by `locale`.
        let format = self.r.dw.CreateTextFormat(
            w!("Segoe UI"),
            None,
            DWRITE_FONT_WEIGHT(weight),
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            self.locale,
        )?;
        if self.rtl {
            format.SetReadingDirection(DWRITE_READING_DIRECTION_RIGHT_TO_LEFT)?;
        }
        format.SetTextAlignment(align)?;
        let line = Renderer::line_height(size);
        // Centre Segoe UI's ascent and descent within each line.
        format.SetLineSpacing(
            DWRITE_LINE_SPACING_METHOD_UNIFORM,
            line,
            line / 2. + 0.414 * size,
        )?;
        let text: Vec<u16> = text.encode_utf16().collect();
        self.r.dw.CreateTextLayout(&text, &format, width, 1000.)
    }
    /// Width of the text on one line, and its height when wrapped to `width`.
    unsafe fn measure(&self, text: &str, size: f32, weight: i32, width: f32) -> Result<(f32, f32)> {
        let l = self.layout(text, size, weight, width, DWRITE_TEXT_ALIGNMENT_LEADING)?;
        let mut m = DWRITE_TEXT_METRICS::default();
        l.GetMetrics(&mut m)?;
        Ok((m.widthIncludingTrailingWhitespace, m.height))
    }
    #[allow(clippy::too_many_arguments)]
    unsafe fn draw(
        &self,
        text: &str,
        x: f32,
        y: f32,
        width: f32,
        size: f32,
        weight: i32,
        c: D2D1_COLOR_F,
        align: DWRITE_TEXT_ALIGNMENT,
    ) -> Result<()> {
        if c.a <= 0.001 {
            return Ok(());
        }
        let layout = self.layout(text, size, weight, width, align)?;
        self.r.brush.SetColor(&c);
        self.r.dc.DrawTextLayout(
            point(x, y),
            &layout,
            &self.r.brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
        );
        Ok(())
    }
}

const START: DWRITE_TEXT_ALIGNMENT = DWRITE_TEXT_ALIGNMENT_LEADING;
const END: DWRITE_TEXT_ALIGNMENT = DWRITE_TEXT_ALIGNMENT_TRAILING;
const MIDDLE: DWRITE_TEXT_ALIGNMENT = DWRITE_TEXT_ALIGNMENT_CENTER;

/// What the text column shows; each state is one stack of rows.
enum Body {
    Text(String),
    Progress,
}

impl Renderer {
    /// The portal: faint spokes and streaks spiralling out of the logo, with bloom.
    unsafe fn portal(&self, v: &View<'_>, appear: f32, dpi: f32) -> Result<()> {
        let dc = &self.dc;
        let err = v.error_amount;
        dc.SetTarget(&self.light);
        dc.SetDpi(dpi, dpi);
        dc.BeginDraw();
        dc.Clear(Some(&color(0., 0., 0., 0.)));
        let t = v.portal;
        let (sin, cos) = (SPIN * t).sin_cos();
        dc.SetTransform(&Matrix3x2 {
            M11: cos,
            M12: sin,
            M21: -sin,
            M22: cos,
            M31: CENTER.0 - CENTER.0 * cos + CENTER.1 * sin,
            M32: CENTER.1 - CENTER.0 * sin - CENTER.1 * cos,
        });
        self.color(
            mix(1., RED[0], err),
            mix(1., RED[1], err),
            mix(1., RED[2], err),
            appear * 0.07 * (1. - 0.5 * err),
        );
        dc.DrawGeometry(&self.fibers, &self.brush, 0.6, None);
        dc.SetTransform(&Matrix3x2::identity());
        let spin = SPIN * t;
        for s in &self.streaks {
            let cycle = (s.phase + t * s.speed).fract();
            let head = 1. - cycle * (1. - PORTAL_NEAR);
            let tail = (head + s.depth).min(1.);
            let (r_head, r_tail) = (PORTAL_INNER / head, PORTAL_INNER / tail);
            if r_tail > 700. || r_head - r_tail < 0.5 {
                continue;
            }
            // Born dim at the logo, brightest as they rush past the viewer.
            let near = 1. - head;
            let alpha =
                s.bright * appear * model::ease(cycle / 0.25) * near.powf(0.7) * (1. - 0.6 * err);
            if alpha < 0.01 {
                continue;
            }
            let angle = s.angle + spin;
            let geometry = self.factory.CreatePathGeometry()?;
            let sink = geometry.Open()?;
            sink.BeginFigure(spiral(angle, r_tail), D2D1_FIGURE_BEGIN_HOLLOW);
            for k in 1..=6 {
                sink.AddLine(spiral(angle, mix(r_tail, r_head, k as f32 / 6.)));
            }
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            sink.Close()?;
            let width = s.width * (0.45 + 3. * near * near);
            for (i, brush) in self.streak.iter().enumerate() {
                let weight = if i == 0 { 1. - err } else { err };
                if weight < 0.001 {
                    continue;
                }
                brush.SetStartPoint(spiral(angle, r_tail));
                brush.SetEndPoint(spiral(angle, r_head));
                brush.SetOpacity(alpha * weight);
                dc.DrawGeometry(&geometry, brush, width, &self.stroke);
            }
        }
        dc.EndDraw(None, None)?;
        dc.SetTarget(&self.target);
        Ok(())
    }
    pub unsafe fn draw(&self, v: View<'_>) -> Result<Layout> {
        let mut dpi = 0.;
        self.target.GetDpi(&mut dpi, &mut 0.);
        let appear = model::ease(v.elapsed / 1.2);
        self.portal(&v, appear, dpi)?;
        let dc = &self.dc;
        dc.SetDpi(dpi, dpi);
        dc.BeginDraw();
        dc.Clear(Some(&color(0.016, 0.016, 0.018, 1.)));
        let err = v.error_amount;
        for (i, halo) in self.halo.iter().enumerate() {
            let weight = if i == 0 { 1. - err } else { err };
            if weight > 0.001 {
                halo.SetOpacity(weight * appear);
                dc.FillRectangle(&Rect::new(0., 0., WIDTH, HEIGHT).d2(), halo);
            }
        }
        if !self.software {
            dc.DrawImage(
                &self.bloom.GetOutput()?,
                None,
                None,
                D2D1_INTERPOLATION_MODE_LINEAR,
                D2D1_COMPOSITE_MODE_PLUS,
            );
        }
        dc.DrawImage(
            &self.light,
            None,
            None,
            D2D1_INTERPOLATION_MODE_LINEAR,
            D2D1_COMPOSITE_MODE_PLUS,
        );
        dc.FillRectangle(
            &Rect::new(SCRIM_X, 0., WIDTH - SCRIM_X, HEIGHT).d2(),
            &self.scrim,
        );
        self.logo(&v)?;
        let text = Text {
            r: self,
            locale: v.locale,
            rtl: v.rtl,
        };
        let mut layout = Layout::default();
        self.column(&v, &text, &mut layout)?;
        self.chrome(&v, &mut layout);
        if let Some(i) = v.focus {
            let r = match i {
                0 => layout.minimize,
                1 => layout.close,
                2 if v.previous => layout.checkbox,
                4 => layout.secondary,
                _ => layout.install,
            };
            self.outline(r.inflate(3.), 6., color(1., 1., 1., 0.6), 1.);
        }
        dc.EndDraw(None, None)?;
        Ok(layout)
    }
    unsafe fn logo(&self, v: &View<'_>) -> Result<()> {
        let dc = &self.dc;
        let focus = model::ease(v.elapsed / 0.9);
        let err = v.error_amount;
        Self::property(
            &self.logo_blur,
            D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
            &(14. * (1. - focus)),
        )?;
        let [r, g, b] = [0, 1, 2].map(|i| mix(1., RED[i], err));
        Self::property(
            &self.tint,
            D2D1_COLORMATRIX_PROP_COLOR_MATRIX.0 as u32,
            &[
                r, 0., 0., 0., 0., g, 0., 0., 0., 0., b, 0., 0., 0., 0., 1., 0., 0., 0., 0.,
            ],
        )?;
        Self::property(
            &self.glow,
            D2D1_SHADOW_PROP_COLOR.0 as u32,
            &[r, g, b, mix(0.4, 0.75, err)],
        )?;
        // The logo bitmap is 224 x 216 DIPs.
        let scale = LOGO_WIDTH / 224. * (0.9 + 0.1 * focus);
        dc.SetTransform(&Matrix3x2 {
            M11: scale,
            M12: 0.,
            M21: 0.,
            M22: scale,
            M31: CENTER.0 - 112. * scale,
            M32: CENTER.1 - 108. * scale,
        });
        // A layer fades the logo and its glow together.
        dc.PushLayer(
            &D2D1_LAYER_PARAMETERS1 {
                contentBounds: D2D_RECT_F {
                    left: -150.,
                    top: -150.,
                    right: 374.,
                    bottom: 366.,
                },
                opacity: focus,
                maskTransform: Matrix3x2::identity(),
                ..Default::default()
            },
            None,
        );
        dc.DrawImage(
            &self.glow.GetOutput()?,
            None,
            None,
            D2D1_INTERPOLATION_MODE_LINEAR,
            D2D1_COMPOSITE_MODE_SOURCE_OVER,
        );
        dc.DrawImage(
            &self.tint.GetOutput()?,
            None,
            None,
            D2D1_INTERPOLATION_MODE_LINEAR,
            D2D1_COMPOSITE_MODE_SOURCE_OVER,
        );
        dc.PopLayer();
        dc.SetTransform(&Matrix3x2::identity());
        Ok(())
    }
    /// The right-hand column: step marker, title, body and actions. Right-to-left
    /// languages mirror it.
    unsafe fn column(&self, v: &View<'_>, text: &Text<'_>, layout: &mut Layout) -> Result<()> {
        let ui = model::ease((v.elapsed - 0.35) / 0.7);
        let alpha = ui * v.content;
        let x = COLUMN_X + 14. * (1. - ui);
        let w = COLUMN_W;
        let place = |r: Rect| r.mirrored(v.rtl, x, w);
        let white = |a: f32| color(1., 1., 1., a * alpha);
        let s = v.strings;
        let phase = v.model.phase;
        let error = v.model.error.as_ref();
        let installed = matches!(phase, Phase::Done | Phase::Opening | Phase::Finished);
        let busy = matches!(phase, Phase::Downloading | Phase::Installing);
        let title = match (error, phase) {
            (Some(f), _) => tr_error(s, f.kind, "title"),
            (None, Phase::Downloading) => tr(s, "install.downloading_title"),
            (None, Phase::Installing) => tr(s, "install.installing_title"),
            (None, _) if installed => tr(s, "install.done_title"),
            _ => "Hydra",
        };
        let body = match error {
            Some(f) => {
                let progress = match v.model.total {
                    Some(t) => tr(s, "install.progress")
                        .replace("{{downloaded}}", &model::bytes(v.model.downloaded))
                        .replace("{{total}}", &model::bytes(t)),
                    None => model::bytes(v.model.downloaded),
                };
                Body::Text(tr_error(s, f.kind, "body").replace("{{progress}}", &progress))
            }
            None if busy => Body::Progress,
            None if installed => Body::Text(tr(s, "install.done_message").into()),
            None => Body::Text(tr(s, "install.description").into()),
        };
        // Long error titles step down a size rather than run to three lines.
        let mut title_size = 32.;
        let mut title_h = text.measure(title, title_size, 700, w)?.1;
        if title_h > 2.5 * Self::line_height(title_size) {
            title_size = 25.;
            title_h = text.measure(title, title_size, 700, w)?.1;
        }
        let raw = error.map(|f| f.raw.as_str());
        // Windows' own message may run the other way than the translation; it
        // still lines up with the column's start edge.
        let raw_text = Text {
            rtl: raw.is_some_and(starts_rtl),
            ..*text
        };
        let raw_align = if raw_text.rtl == text.rtl { START } else { END };
        let raw_h = match raw {
            Some(raw) => raw_text.measure(raw, 11.5, 400, w)?.1,
            None => 0.,
        };
        let checkbox = phase == Phase::Ready && v.previous;
        let (checkbox_label, checkbox_width, checkbox_height) = if checkbox {
            let label = tr(s, "install.delete_previous_installation");
            let (width, height) = text.measure(label, 13., 400, w - 28.)?;
            (label, width, height.max(20.))
        } else {
            ("", 0., 0.)
        };
        let actions = !matches!(body, Body::Progress);
        let body_h = match &body {
            Body::Text(t) => text.measure(t, 14., 400, w)?.1,
            // Byte counts and the bar.
            Body::Progress => 26. + 8. + 3.,
        };
        let height = 3.
            + 18.
            + title_h
            + if actions { 12. } else { 20. }
            + body_h
            + if raw.is_some() { 6. + raw_h } else { 0. }
            + if actions { 22. + BUTTON_H } else { 0. }
            + if actions && checkbox {
                checkbox_height + 16.
            } else {
                0.
            };
        let slide = 6. * (1. - v.content);
        let mut y = ((HEIGHT - height) / 2.).max(64.) + slide;
        // Step marker: a bar for the current step, a dot for the other.
        let first = 3. + 13. * (1. - v.active_step);
        let second = 19. - first;
        self.fill(
            place(Rect::new(x, y, first, 3.)),
            1.5,
            color(1., 1., 1., ui * (1. - 0.6 * v.active_step)),
        );
        self.fill(
            place(Rect::new(x + first + 4., y, second, 3.)),
            1.5,
            color(1., 1., 1., ui * (0.4 + 0.6 * v.active_step)),
        );
        y += 3. + 18.;
        text.draw(title, x, y, w, title_size, 700, white(1.), START)?;
        y += title_h + if actions { 12. } else { 20. };
        match &body {
            Body::Text(t) => {
                text.draw(t, x, y, w, 14., 400, white(0.78), START)?;
                y += body_h;
            }
            Body::Progress => {
                y = self.progress(v, text, x, y, alpha)?;
            }
        }
        if let Some(raw) = raw {
            y += 6.;
            raw_text.draw(raw, x, y, w, 11.5, 400, white(0.45), raw_align)?;
            y += raw_h;
        }
        if !actions {
            return Ok(());
        }
        y += 22.;
        if checkbox {
            layout.checkbox = place(Rect::new(x, y, 28. + checkbox_width, checkbox_height));
            let c = v.check_amount;
            let box_rect = place(Rect::new(x, y + 1., 18., 18.));
            self.fill(box_rect, 4., color(1., 1., 1., alpha * mix(0.06, 1., c)));
            self.outline(box_rect, 4., white(0.3 * (1. - c)), 1.);
            if c > 0.01 {
                self.brush.SetColor(&color(0.02, 0.02, 0.02, alpha * c));
                for (a, b) in [((4.5, 9.5), (7.5, 12.5)), ((7.5, 12.5), (13.5, 6.))] {
                    self.dc.DrawLine(
                        point(box_rect.x + a.0, box_rect.y + a.1),
                        point(box_rect.x + b.0, box_rect.y + b.1),
                        &self.brush,
                        1.8,
                        &self.stroke,
                    );
                }
            }
            text.draw(
                checkbox_label,
                if v.rtl { x } else { x + 28. },
                y,
                w - 28.,
                13.,
                400,
                white(0.85),
                START,
            )?;
            y += checkbox_height + 16.;
        }
        // One primary action per state; cleanup failures add Install anyway.
        let launching = phase == Phase::Opening || phase == Phase::Finished;
        let primary = if error.is_some() {
            tr(s, "install.try_again")
        } else if installed {
            tr(s, "install.open_hydra")
        } else {
            tr(s, "install.install_hydra")
        };
        let secondary = error.is_some_and(|f| f.kind.cleanup()) && phase == Phase::Ready;
        let pw = if secondary { (w - 10.) / 2. } else { w };
        layout.install = place(Rect::new(x, y, pw, BUTTON_H));
        let enabled = if launching { 0.5 } else { 1. };
        let shade = mix(0.92, 1., v.hover_amount[0] * enabled);
        self.fill(
            layout.install,
            5.,
            color(shade, shade, shade * 1.01, alpha * enabled),
        );
        text.draw(
            primary,
            layout.install.x,
            y + (BUTTON_H - Self::line_height(13.)) / 2.,
            pw,
            13.,
            600,
            color(0.03, 0.03, 0.035, alpha * enabled),
            MIDDLE,
        )?;
        if launching {
            layout.install = Rect::default();
        }
        if secondary {
            layout.secondary = place(Rect::new(x + pw + 10., y, pw, BUTTON_H));
            self.fill(layout.secondary, 5., white(0.08 * v.hover_amount[3]));
            self.outline(layout.secondary, 5., white(0.28), 1.);
            text.draw(
                tr(s, "install.install_anyway"),
                layout.secondary.x,
                y + (BUTTON_H - Self::line_height(13.)) / 2.,
                pw,
                13.,
                600,
                white(0.9),
                MIDDLE,
            )?;
        }
        Ok(())
    }
    /// Download progress: byte counts, percentage and bar.
    unsafe fn progress(
        &self,
        v: &View<'_>,
        text: &Text<'_>,
        x: f32,
        mut y: f32,
        alpha: f32,
    ) -> Result<f32> {
        let w = COLUMN_W;
        let white = |a: f32| color(1., 1., 1., a * alpha);
        let s = v.strings;
        let m = v.model;
        // The download's bytes, then the unpacked ones.
        let (done, total) = if m.phase == Phase::Installing {
            // Nothing to count until the zip's contents are known.
            (m.unpacked, Some(m.unpacked_total).filter(|t| *t > 0))
        } else {
            (m.downloaded, m.total)
        };
        let bytes = match total {
            Some(t) => tr(s, "install.progress")
                .replace("{{downloaded}}", &model::bytes(done))
                .replace("{{total}}", &model::bytes(t)),
            None => model::bytes(done),
        };
        text.draw(&bytes, x, y + 7., w, 12., 400, white(0.65), START)?;
        if total.is_some() {
            text.draw(
                &format!("{:.0}%", m.percentage()),
                x,
                y,
                w,
                20.,
                700,
                white(1.),
                END,
            )?;
        }
        y += 26. + 8.;
        self.fill(Rect::new(x, y, w, 3.), 1.5, white(0.14));
        self.fill(
            Rect::new(x, y, w * v.progress / 100., 3.).mirrored(v.rtl, x, w),
            1.5,
            white(1.),
        );
        Ok(y + 3.)
    }
    /// The window buttons.
    unsafe fn chrome(&self, v: &View<'_>, layout: &mut Layout) {
        let ui = model::ease((v.elapsed - 0.35) / 0.7);
        layout.minimize = Rect::new(WIDTH - 76., 12., 30., 30.);
        layout.close = Rect::new(WIDTH - 42., 12., 30., 30.);
        for (i, r) in [layout.minimize, layout.close].into_iter().enumerate() {
            self.fill(r, 5., color(1., 1., 1., 0.1 * ui * v.hover_amount[i + 1]));
        }
        let (mx, my) = (layout.minimize.x + 15., layout.minimize.y + 15.);
        self.line(mx - 5., my, mx + 5., my, 0.75 * ui, 1.2);
        let (cx, cy) = (layout.close.x + 15., layout.close.y + 15.);
        self.line(cx - 4.5, cy - 4.5, cx + 4.5, cy + 4.5, 0.75 * ui, 1.2);
        self.line(cx + 4.5, cy - 4.5, cx - 4.5, cy + 4.5, 0.75 * ui, 1.2);
    }
}
