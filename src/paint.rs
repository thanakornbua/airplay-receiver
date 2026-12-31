//! Draws the interface with Direct2D on top of the picture, on the graphics card.

use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::core::{HSTRING, Interface, Result, w};
use windows_numerics::{Matrix3x2, Vector2};

use crate::ui::{Area, Controls, Layout, NAME_MAX, Sound, Target, Widths, control_scale, scale};

/// Geist, variable weight. From the owner's tcas design system (SIL OFL 1.1).
static GEIST: &[u8] = include_bytes!("../assets/geist-latin-wght-normal.woff2");

// tcas colours.
pub const GROUND: u32 = 0x1a1a1a;
pub const FOREGROUND: u32 = 0xffffff;
const CARD: u32 = 0x212121;
const SECONDARY: u32 = 0x2a2a2a;
const SECONDARY_HOVER: u32 = 0x3a3a3a;
const MUTED: u32 = 0x888888;

fn color(rgb: u32, a: f32) -> D2D1_COLOR_F {
    let c = |shift: u32| (rgb >> shift & 0xff) as f32 / 255.0;
    D2D1_COLOR_F { r: c(16), g: c(8), b: c(0), a }
}

#[derive(Clone, Copy)]
struct Style {
    size: f32,
    weight: f32,
    /// Letter spacing in em.
    spacing: f32,
    /// Line height; the font's own when absent.
    line: Option<f32>,
}

const CLOCK: Style = Style { size: 280.0, weight: 600.0, spacing: -0.05, line: Some(280.0) };
const STATUS: Style = Style { size: 28.0, weight: 400.0, spacing: 0.0, line: None };
const NAME: Style = Style { size: 24.0, weight: 500.0, spacing: 0.0, line: None };
const LABEL: Style = Style { size: 24.0, weight: 400.0, spacing: 0.0, line: None };

#[derive(Clone, Copy)]
enum Icon {
    Volume,
    Muted,
    Maximize,
    Minimize,
    Close,
    Down,
    Check,
}

/// Lucide icons (ISC licence), 24 x 24, stroke 2.
const ICONS: [&str; 7] = [
    r#"<path d="M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298z"/><path d="M16 9a5 5 0 0 1 0 6"/><path d="M19.364 18.364a9 9 0 0 0 0-12.728"/>"#,
    r#"<path d="M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298z"/><path d="M22 9l-6 6"/><path d="M16 9l6 6"/>"#,
    r#"<path d="M8 3H5a2 2 0 0 0-2 2v3"/><path d="M21 8V5a2 2 0 0 0-2-2h-3"/><path d="M3 16v3a2 2 0 0 0 2 2h3"/><path d="M16 21h3a2 2 0 0 0 2-2v-3"/>"#,
    r#"<path d="M8 3v3a2 2 0 0 1-2 2H3"/><path d="M21 8h-3a2 2 0 0 1-2-2V3"/><path d="M3 16h3a2 2 0 0 1 2 2v3"/><path d="M16 21v-3a2 2 0 0 1 2-2h3"/>"#,
    r#"<path d="M18 6L6 18"/><path d="M6 6l12 12"/>"#,
    r#"<path d="M6 9l6 6 6-6"/>"#,
    r#"<path d="M20 6L9 17l-5-5"/>"#,
];

/// Everything behind or without a picture.
pub struct Standby<'a> {
    pub time: &'a str,
    pub status: Option<&'a str>,
}

pub struct Painter {
    dc: ID2D1DeviceContext5,
    lock: ID3D11Multithread,
    write: IDWriteFactory6,
    fonts: IDWriteFontCollection2,
    family: HSTRING,
    /// Ascent and full line height of the font, in em.
    ascent: f32,
    line: f32,
    brush: ID2D1SolidColorBrush,
    icons: Vec<ID2D1SvgDocument>,
    target: Option<ID2D1Bitmap1>,
}

impl Painter {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        // SAFETY: straight COM set-up; `GEIST` is static, and the unpacked copy is
        // owned by DirectWrite through the in-memory loader.
        unsafe {
            let factory: ID2D1Factory6 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dxgi: IDXGIDevice = device.cast()?;
            let dc: ID2D1DeviceContext5 =
                factory.CreateDevice(&dxgi)?.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?.cast()?;
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);

            let write: IDWriteFactory6 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let stream =
                write.UnpackFontFile(DWRITE_CONTAINER_TYPE_WOFF2, GEIST.as_ptr().cast(), GEIST.len() as u32)?;
            let length = stream.GetFileSize()?;
            let (mut data, mut held) = (std::ptr::null_mut(), std::ptr::null_mut());
            stream.ReadFileFragment(&mut data, 0, length, &mut held)?;
            let loader = write.CreateInMemoryFontFileLoader()?;
            write.RegisterFontFileLoader(&loader)?;
            // Without an owner object the loader copies the data.
            let file = loader.CreateInMemoryFontFileReference(&write, data, length as u32, None);
            stream.ReleaseFileFragment(held);
            let builder: IDWriteFontSetBuilder1 = write.CreateFontSetBuilder()?.cast()?;
            builder.AddFontFile(&file?)?;
            let fonts = write.CreateFontCollectionFromFontSet(
                &builder.CreateFontSet()?,
                DWRITE_FONT_FAMILY_MODEL_TYPOGRAPHIC,
            )?;
            let family = fonts.GetFontFamily(0)?;
            let names = family.GetFamilyNames()?;
            let mut name = vec![0u16; names.GetStringLength(0)? as usize + 1];
            names.GetString(0, &mut name)?;
            name.pop();
            let mut m = DWRITE_FONT_METRICS::default();
            family.GetFont(0)?.cast::<IDWriteFont>()?.GetMetrics(&mut m);
            let em = m.designUnitsPerEm as f32;

            let brush = dc.CreateSolidColorBrush(&color(FOREGROUND, 1.0), None)?;
            let icons = ICONS
                .iter()
                .map(|paths| {
                    let svg = format!(
                        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#fff" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{paths}</svg>"##
                    );
                    let stream = SHCreateMemStream(Some(svg.as_bytes()));
                    dc.CreateSvgDocument(stream.as_ref(), D2D_SIZE_F { width: 24.0, height: 24.0 })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Self {
                dc,
                lock: device.cast()?,
                write,
                fonts,
                family: HSTRING::from_wide(&name),
                ascent: m.ascent as f32 / em,
                line: (m.ascent as f32 + m.descent as f32 + m.lineGap as f32) / em,
                brush,
                icons,
                target: None,
            })
        }
    }

    /// Lets go of the window's buffers, which must happen before they are resized.
    pub fn release_target(&mut self) {
        self.target = None;
    }

    /// Draws on `surface`: the standby screen (which covers everything), the controls, or both.
    pub fn draw(
        &mut self,
        surface: &ID3D11Texture2D,
        size: (u32, u32),
        dpi: f32,
        standby: Option<&Standby>,
        controls: Option<(&Controls, &Layout, f32)>,
    ) -> Result<()> {
        // SAFETY: the target is a live render-target texture. The lock keeps the camera
        // thread off the shared device while Direct2D borrows its state.
        unsafe {
            if self.target.is_none() {
                let properties = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_IGNORE,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    ..Default::default()
                };
                let surface: IDXGISurface = surface.cast()?;
                self.target = Some(self.dc.CreateBitmapFromDxgiSurface(&surface, Some(&properties))?);
            }
            self.lock.Enter();
            self.dc.SetTarget(self.target.as_ref().unwrap());
            self.dc.BeginDraw();
            let mut result = standby.map_or(Ok(()), |s| self.standby(s, size, dpi));
            if let Some((c, l, alpha)) = controls {
                result = result.and(self.controls(c, l, alpha));
            }
            let ended = self.dc.EndDraw(None, None);
            self.dc.SetTarget(None);
            self.lock.Leave();
            result.and(ended)
        }
    }

    fn standby(&self, view: &Standby, size: (u32, u32), dpi: f32) -> Result<()> {
        let (w, h) = (size.0 as f32, size.1 as f32);
        // SAFETY: called between `BeginDraw` and `EndDraw`.
        unsafe { self.dc.Clear(Some(&color(GROUND, 1.0))) };
        let s = scale(size);
        let (time, width) = self.text(view.time, CLOCK, s, None)?;
        self.put(&time, (w - width) / 2.0, h / 2.0 - 140.0 * s, FOREGROUND, 1.0);

        if let Some(text) = view.status {
            let s = control_scale(size, dpi);
            // A long message must fit a narrow window.
            let (_, width) = self.text(text, STATUS, 1.0, None)?;
            let s = s.min(w / (width + 160.0));
            let (status, width) = self.text(text, STATUS, s, None)?;
            self.put(&status, w - 80.0 * s - width, h - 119.0 * s, MUTED, 1.0);
        }
        Ok(())
    }

    pub fn measure(&self, c: &Controls) -> Result<Widths> {
        let width = |t: &str, style| self.text(t, style, 1.0, None).map(|(_, w)| w.ceil());
        Ok(Widths {
            name: width(&c.name, NAME)?,
            kind: if c.kind.is_empty() { 0.0 } else { width(c.kind, LABEL)? },
            choices: match &c.menu {
                Some(m) => m.choices.iter().map(|t| width(t, LABEL)).collect::<Result<_>>()?,
                None => Vec::new(),
            },
        })
    }

    fn controls(&self, c: &Controls, l: &Layout, alpha: f32) -> Result<()> {
        let s = l.scale;
        self.panel(l.bar, s, alpha);
        if let Some(m) = l.menu {
            self.panel(m, s, alpha);
        }
        for &(target, a) in &l.targets {
            let hover = c.hover == Some(target);
            let fill = match target {
                Target::Choice(i) if hover || c.menu.as_ref().is_some_and(|m| m.chosen == i) => Some(SECONDARY),
                Target::Source if hover => Some(SECONDARY),
                Target::Choice(_) | Target::Source | Target::Panel => None,
                Target::Volume if c.sound == Some(Sound::Missing) => Some(SECONDARY),
                _ if hover => Some(SECONDARY_HOVER),
                _ => Some(SECONDARY),
            };
            if let Some(fill) = fill {
                self.fill(a, 10.0 * s, fill, alpha);
            }
            if c.focus == Some(target) {
                self.ring(a, 10.0 * s, 2.0 * s, FOREGROUND, alpha);
            }
            let icon = |icon, strength| {
                let side = 24.0 * s;
                self.icon(icon, a.x + (a.w - side) / 2.0, a.y + (a.h - side) / 2.0, s, alpha * strength);
            };
            match target {
                Target::Volume => match c.sound {
                    Some(Sound::On) | None => icon(Icon::Volume, 1.0),
                    Some(Sound::Muted) => icon(Icon::Muted, 1.0),
                    Some(Sound::Missing) => icon(Icon::Muted, 0.4),
                },
                Target::FullScreen if c.full_screen => icon(Icon::Minimize, 1.0),
                Target::FullScreen => icon(Icon::Maximize, 1.0),
                Target::Disconnect => icon(Icon::Close, 1.0),
                Target::Choice(i) => {
                    let menu = c.menu.as_ref().unwrap();
                    let (text, _) = self.text(&menu.choices[i], LABEL, s, Some(NAME_MAX * s))?;
                    self.put(&text, a.x + 16.0 * s, a.y + 11.5 * s, FOREGROUND, alpha);
                    if menu.chosen == i {
                        self.icon(Icon::Check, a.x + a.w - 40.0 * s, a.y + 15.0 * s, s, alpha);
                    }
                }
                Target::Source | Target::Panel => {}
            }
        }
        let (name, _) = self.text(&c.name, NAME, s, Some(NAME_MAX * s))?;
        self.put(&name, l.name.x, l.name.y, FOREGROUND, alpha);
        if !c.kind.is_empty() {
            let (kind, _) = self.text(c.kind, LABEL, s, None)?;
            self.put(&kind, l.kind.x, l.kind.y, MUTED, alpha);
        }
        if c.chooser {
            self.icon(Icon::Down, l.chevron.x, l.chevron.y, s, alpha);
        }
        Ok(())
    }

    // --- Basic shapes. All are called between `BeginDraw` and `EndDraw`. ---

    fn paint(&self, rgb: u32, alpha: f32) {
        // SAFETY: plain property change on a live brush.
        unsafe { self.brush.SetColor(&color(rgb, alpha)) };
    }

    fn panel(&self, a: Area, s: f32, alpha: f32) {
        self.fill(a, 14.0 * s, CARD, alpha);
        self.ring(a, 14.0 * s, s.max(1.0), FOREGROUND, 0.1 * alpha);
    }

    fn fill(&self, a: Area, radius: f32, rgb: u32, alpha: f32) {
        self.paint(rgb, alpha);
        // SAFETY: see the section note.
        unsafe { self.dc.FillRoundedRectangle(&rounded(a, radius, 0.0), &self.brush) };
    }

    /// A line just inside the edge.
    fn ring(&self, a: Area, radius: f32, width: f32, rgb: u32, alpha: f32) {
        self.paint(rgb, alpha);
        // SAFETY: see the section note.
        unsafe { self.dc.DrawRoundedRectangle(&rounded(a, radius, width / 2.0), &self.brush, width, None) };
    }

    fn icon(&self, icon: Icon, x: f32, y: f32, s: f32, alpha: f32) {
        let layer = D2D1_LAYER_PARAMETERS1 {
            contentBounds: D2D_RECT_F { left: 0.0, top: 0.0, right: 24.0, bottom: 24.0 },
            maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            maskTransform: Matrix3x2::identity(),
            opacity: alpha,
            ..Default::default()
        };
        // SAFETY: see the section note; the layer is popped again.
        unsafe {
            self.dc.SetTransform(&Matrix3x2 { M11: s, M12: 0.0, M21: 0.0, M22: s, M31: x, M32: y });
            if alpha < 1.0 {
                self.dc.PushLayer(&layer, None);
            }
            self.dc.DrawSvgDocument(&self.icons[icon as usize]);
            if alpha < 1.0 {
                self.dc.PopLayer();
            }
            self.dc.SetTransform(&Matrix3x2::identity());
        }
    }

    fn put(&self, text: &IDWriteTextLayout, x: f32, y: f32, rgb: u32, alpha: f32) {
        self.paint(rgb, alpha);
        // SAFETY: see the section note.
        unsafe { ID2D1RenderTarget::DrawTextLayout(&self.dc, Vector2 { X: x, Y: y }, text, &self.brush, D2D1_DRAW_TEXT_OPTIONS_NONE) };
    }

    /// Lays out one line and returns it with its width.
    fn text(&self, text: &str, style: Style, s: f32, max: Option<f32>) -> Result<(IDWriteTextLayout, f32)> {
        let wide: Vec<u16> = text.encode_utf16().collect();
        let size = style.size * s;
        let natural = self.line * size;
        let line = style.line.map_or(natural, |l| l * s);
        let weight = DWRITE_FONT_AXIS_VALUE { axisTag: DWRITE_FONT_AXIS_TAG_WEIGHT, value: style.weight };
        // SAFETY: `wide` outlives the call that copies it.
        unsafe {
            let format: IDWriteTextFormat =
                self.write.CreateTextFormat(&self.family, &self.fonts, &[weight], size, w!("en"))?.cast()?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            // Half of any extra line height goes above the text, as in Figma and CSS.
            let baseline = (line - natural) / 2.0 + self.ascent * size;
            format.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line, baseline)?;
            if max.is_some() {
                let dots = self.write.CreateEllipsisTrimmingSign(&format)?;
                let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
                format.SetTrimming(&trimming, &dots)?;
            }
            // The extra pixel keeps a name that just fits from being cut by rounding.
            let layout = self.write.CreateTextLayout(&wide, &format, max.unwrap_or(1e5) + 1.0, line)?;
            if style.spacing != 0.0 {
                let all = DWRITE_TEXT_RANGE { startPosition: 0, length: wide.len() as u32 };
                layout.cast::<IDWriteTextLayout1>()?.SetCharacterSpacing(0.0, style.spacing * size, 0.0, all)?;
            }
            let mut m = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut m)?;
            // Nothing follows the last letter, so its spacing is not part of the width.
            Ok((layout, m.widthIncludingTrailingWhitespace - style.spacing * size))
        }
    }
}

fn rounded(a: Area, radius: f32, inset: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: a.x + inset,
            top: a.y + inset,
            right: a.x + a.w - inset,
            bottom: a.y + a.h - inset,
        },
        radiusX: radius - inset,
        radiusY: radius - inset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::tests::{airplay, usb};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;

    /// Draws one screen in memory and saves it as `target/ui/<name>.bmp`, to be
    /// compared with the Figma frame. Returns the pixels as BGRA.
    fn render(name: &str, size: (u32, u32), standby: Option<Standby>, controls: Option<Controls>) -> Vec<u8> {
        // SAFETY: set-up as in `Gpu::new`; the mapped copy is read within its size.
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .unwrap();
            let (device, context) = (device.unwrap(), context.unwrap());
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                ..Default::default()
            };
            let (mut surface, mut copy) = (None, None);
            device.CreateTexture2D(&desc, None, Some(&mut surface)).unwrap();
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            device.CreateTexture2D(&desc, None, Some(&mut copy)).unwrap();
            let (surface, copy) = (surface.unwrap(), copy.unwrap());

            let mut painter = Painter::new(&device).unwrap();
            let layout = controls
                .as_ref()
                .map(|c| Layout::new(c, &painter.measure(c).unwrap(), size, 96.0));
            let with = controls.as_ref().zip(layout.as_ref()).map(|(c, l)| (c, l, 1.0));
            painter.draw(&surface, size, 96.0, standby.as_ref(), with).unwrap();

            context.CopyResource(&copy, &surface);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut map)).unwrap();
            let row = size.0 as usize * 4;
            let mut pixels = Vec::with_capacity(row * size.1 as usize);
            for y in 0..size.1 as usize {
                let start = map.pData.cast::<u8>().add(y * map.RowPitch as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(start, row));
            }
            context.Unmap(&copy, 0);

            let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/target/ui");
            std::fs::create_dir_all(dir).unwrap();
            let mut bmp = b"BM".to_vec();
            for v in [54 + pixels.len() as u32, 0, 54, 40, size.0, size.1.wrapping_neg(), 32 << 16 | 1, 0, 0, 0, 0, 0, 0] {
                bmp.extend(v.to_le_bytes());
            }
            bmp.extend(&pixels);
            std::fs::write(format!("{dir}/{name}.bmp"), bmp).unwrap();
            pixels
        }
    }

    fn standby<'a>(status: Option<&'a str>) -> Option<Standby<'a>> {
        Some(Standby { time: "15:28", status })
    }

    const FULL_HD: (u32, u32) = (1920, 1080);

    #[test]
    fn standby_is_the_clock_and_nothing_else() {
        let p = render("1-standby", FULL_HD, standby(None), None);
        let at = |x: usize, y: usize| [p[(y * 1920 + x) * 4 + 2], p[(y * 1920 + x) * 4 + 1], p[(y * 1920 + x) * 4]];
        assert!((0..1920).all(|x| (0..1080).all(|y| (400..680).contains(&y) || at(x, y) == [0x1a; 3])));
        // The clock is white and its ink is centred.
        let columns: Vec<usize> = (0..1920).filter(|&x| (400..680).any(|y| at(x, y) == [0xff; 3])).collect();
        let middle = (columns[0] + columns[columns.len() - 1]) / 2;
        assert!(middle.abs_diff(960) <= 2, "clock is centred on {middle}");
    }

    #[test]
    fn every_screen_can_be_drawn() {
        render("2-connecting", FULL_HD, standby(Some("Connecting to iPhone")), None);
        render("4-airplay", FULL_HD, None, Some(airplay()));
        render("5-usb", FULL_HD, None, Some(usb()));
        let problem = "Not visible on the network. Allow this app in Windows Firewall.";
        render("6-problem", FULL_HD, standby(Some(problem)), None);
        render("small-problem", (720, 405), standby(Some(problem)), None);
        let long = Controls {
            name: "กล้องที่มีชื่อยาวมาก USB3.0 HD Video Capture Device with a very long name".into(),
            focus: Some(Target::Volume),
            hover: Some(Target::Choice(1)),
            sound: Some(Sound::Muted),
            full_screen: true,
            ..usb()
        };
        render("small-usb", (720, 405), None, Some(long));
    }
}
