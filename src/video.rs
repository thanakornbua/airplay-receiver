//! Picture: Media Foundation decodes on the graphics card, the D3D11 video processor
//! scales the frame straight into the window. Frames never pass through main memory.

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{Error, GUID, Interface, Result};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    H265,
}

#[derive(Clone)]
pub struct Gpu {
    pub device: ID3D11Device,
    context: ID3D11DeviceContext,
    pub manager: IMFDXGIDeviceManager,
}

// SAFETY: the device is free-threaded, the context is made so with
// `SetMultithreadProtected`, and the manager exists to be shared between threads.
unsafe impl Send for Gpu {}

impl Gpu {
    pub fn new() -> Result<Self> {
        // SAFETY: plain COM creation calls; out-pointers live for the call.
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let (device, context) = (device.unwrap(), context.unwrap());
            // The decoder shares this device from its own threads.
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.unwrap();
            manager.ResetDevice(&device, token)?;
            Ok(Self { device, context, manager })
        }
    }
}

/// One decoded picture, still on the graphics card.
pub struct Picture {
    texture: ID3D11Texture2D,
    slice: u32,
    /// Visible part of the texture.
    crop: RECT,
    full_range: bool,
    bt709: bool,
    /// Keeps the decoder from reusing the texture.
    _sample: IMFSample,
}

// SAFETY: textures and samples are free-threaded objects, only ever read after this.
unsafe impl Send for Picture {}

impl Picture {
    /// Wraps an NV12 camera frame. Frames that arrive in main memory are uploaded.
    pub fn from_camera(
        gpu: &Gpu,
        sample: IMFSample,
        upload: &mut Uploader,
        size: (u32, u32),
        full_range: bool,
        bt709: bool,
    ) -> Result<Self> {
        // SAFETY: `GetResource` stores one owned reference of the requested type.
        let (texture, slice) = unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            match buffer.cast::<IMFDXGIBuffer>() {
                Ok(b) => {
                    let mut raw = std::ptr::null_mut();
                    b.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
                    (ID3D11Texture2D::from_raw(raw), b.GetSubresourceIndex()?)
                }
                Err(_) => (upload.nv12(gpu, &sample.ConvertToContiguousBuffer()?, size)?, 0),
            }
        };
        let crop = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
        Ok(Self { texture, slice, crop, full_range, bt709, _sample: sample })
    }
}

/// Copies camera frames from main memory to the graphics card.
#[derive(Default)]
pub struct Uploader {
    /// Used in turn: one may be on screen while another waits to be drawn.
    ring: Vec<ID3D11Texture2D>,
    size: (u32, u32),
    next: usize,
}

impl Uploader {
    fn nv12(&mut self, gpu: &Gpu, buffer: &IMFMediaBuffer, size: (u32, u32)) -> Result<ID3D11Texture2D> {
        // SAFETY: the pointer is used only while the buffer is locked; NV12 has
        // `height * 3 / 2` rows of `pitch` bytes, which the length check confirms.
        unsafe {
            if self.ring.is_empty() || self.size != size {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: size.0,
                    Height: size.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    ..Default::default()
                };
                self.ring.clear();
                for _ in 0..4 {
                    let mut t = None;
                    gpu.device.CreateTexture2D(&desc, None, Some(&mut t))?;
                    self.ring.extend(t);
                }
                self.size = size;
            }
            self.next = (self.next + 1) % self.ring.len();
            let texture = self.ring[self.next].clone();
            let rows = size.1 as usize * 3 / 2;
            let copy = |data: *const u8, pitch: i32, length: usize| {
                if pitch < size.0 as i32 || length < pitch as usize * (rows - 1) + size.0 as usize {
                    return Err(Error::from_hresult(MF_E_BUFFERTOOSMALL));
                }
                gpu.context.UpdateSubresource(&texture, 0, None, data.cast(), pitch as u32, 0);
                Ok(())
            };
            if let Ok(two_d) = buffer.cast::<IMF2DBuffer2>() {
                let (mut line, mut pitch, mut start, mut length) = (std::ptr::null_mut(), 0, std::ptr::null_mut(), 0);
                two_d.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut line, &mut pitch, &mut start, &mut length)?;
                let result = copy(line, pitch, length as usize);
                two_d.Unlock2D()?;
                result?;
            } else {
                let (mut data, mut length) = (std::ptr::null_mut(), 0);
                buffer.Lock(&mut data, None, Some(&mut length))?;
                let result = copy(data, size.0 as i32, length as usize);
                buffer.Unlock()?;
                result?;
            }
            Ok(texture)
        }
    }
}

pub struct Decoder {
    mft: IMFTransform,
    pub codec: Codec,
    crop: RECT,
    full_range: bool,
}

impl Decoder {
    pub fn new(gpu: &Gpu, codec: Codec) -> Result<Self> {
        let subtype = match codec {
            Codec::H264 => MFVideoFormat_H264,
            Codec::H265 => MFVideoFormat_HEVC,
        };
        // SAFETY: Media Foundation set-up; interfaces outlive the calls.
        unsafe {
            let mft = find_decoder(subtype)?;
            let attributes = mft.GetAttributes()?;
            attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, 1920 << 32 | 1080)?;
            mft.SetInputType(0, &input, 0)?;
            let mut me = Self { mft, codec, crop: RECT::default(), full_range: true };
            me.negotiate_output()?;
            me.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            me.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(me)
        }
    }

    fn negotiate_output(&mut self) -> Result<()> {
        // SAFETY: see `new`.
        unsafe {
            let mut index = 0;
            let kind = loop {
                let t = self.mft.GetOutputAvailableType(0, index)?;
                if t.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    break t;
                }
                index += 1;
            };
            self.mft.SetOutputType(0, &kind, 0)?;
            let size = kind.GetUINT64(&MF_MT_FRAME_SIZE)?;
            self.crop = RECT { left: 0, top: 0, right: (size >> 32) as i32, bottom: size as u32 as i32 };
            // Coded sizes are multiples of 16; the aperture is the real picture.
            let mut area = MFVideoArea::default();
            let bytes = std::slice::from_raw_parts_mut(
                (&raw mut area).cast::<u8>(),
                size_of::<MFVideoArea>(),
            );
            if kind.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None).is_ok()
                && area.Area.cx > 0
                && area.Area.cy > 0
            {
                let (x, y) = (area.OffsetX.value as i32, area.OffsetY.value as i32);
                self.crop = RECT { left: x, top: y, right: x + area.Area.cx, bottom: y + area.Area.cy };
            }
            // iOS sends full range; follow the stream when it says otherwise.
            self.full_range = kind
                .GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE)
                .map_or(true, |r| r != MFNominalRange_16_235.0 as u32);
        }
        Ok(())
    }

    /// Feeds one access unit. `fill` writes `len` bytes of Annex B data.
    pub fn send(&mut self, len: usize, fill: impl FnOnce(&mut [u8]) -> bool) -> Result<bool> {
        // SAFETY: the locked buffer has room for `len` bytes until `Unlock`.
        unsafe {
            let buffer = MFCreateMemoryBuffer(len as u32)?;
            let mut p = std::ptr::null_mut();
            buffer.Lock(&mut p, None, None)?;
            let ok = fill(std::slice::from_raw_parts_mut(p, len));
            buffer.Unlock()?;
            if !ok {
                return Ok(false);
            }
            buffer.SetCurrentLength(len as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            self.mft.ProcessInput(0, &sample, 0)?;
        }
        Ok(true)
    }

    /// The next finished picture, if there is one.
    pub fn receive(&mut self) -> Result<Option<Picture>> {
        loop {
            let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0;
            // SAFETY: with a D3D manager the decoder supplies the sample itself;
            // both fields are taken back so their references are released.
            let (result, sample) = unsafe {
                let result = self.mft.ProcessOutput(0, &mut out, &mut status);
                ManuallyDrop::drop(&mut out[0].pEvents);
                (result, ManuallyDrop::take(&mut out[0].pSample))
            };
            match result {
                Ok(()) => {
                    let Some(sample) = sample else { return Ok(None) };
                    return self.picture(sample).map(Some);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.negotiate_output()?,
                Err(e) => return Err(e),
            }
        }
    }

    fn picture(&self, sample: IMFSample) -> Result<Picture> {
        // SAFETY: `GetResource` stores one owned reference of the requested type.
        unsafe {
            let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut raw = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            Ok(Picture {
                texture: ID3D11Texture2D::from_raw(raw),
                slice: buffer.GetSubresourceIndex()?,
                crop: self.crop,
                full_range: self.full_range,
                bt709: true,
                _sample: sample,
            })
        }
    }
}

/// The first installed decoder for `subtype` that can use Direct3D 11.
fn find_decoder(subtype: GUID) -> Result<IMFTransform> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
    // SAFETY: the array is allocated by `MFTEnumEx` and freed after its entries.
    unsafe {
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut list,
            &mut count,
        )?;
        let found: Vec<IMFActivate> =
            (0..count as usize).filter_map(|i| list.add(i).read()).collect();
        CoTaskMemFree(Some(list.cast()));
        for candidate in found {
            if let Ok(mft) = candidate.ActivateObject::<IMFTransform>()
                && let Ok(a) = mft.GetAttributes()
                && a.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0
            {
                return Ok(mft);
            }
        }
        Err(Error::from_hresult(MF_E_TOPO_CODEC_NOT_FOUND))
    }
}

/// What a scaler depends on: visible part, range, matrix, texture size and window size.
type Key = (RECT, bool, bool, (u32, u32), (u32, u32));

/// Scaler set up for one picture size and one window size.
struct Scaler {
    key: Key,
    views: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    inputs: Vec<(ID3D11Texture2D, u32, ID3D11VideoProcessorInputView)>,
}

pub struct Screen {
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    swapchain: IDXGISwapChain1,
    scaler: Option<Scaler>,
    size: (u32, u32),
}

impl Screen {
    pub fn new(gpu: &Gpu, window: HWND, size: (u32, u32)) -> Result<Self> {
        // SAFETY: the window outlives the screen; both end with the process.
        unsafe {
            let dxgi: IDXGIDevice1 = gpu.device.cast()?;
            // With 1, every present waits for the monitor. Queued images do not add delay,
            // because a newer one replaces them.
            dxgi.SetMaximumFrameLatency(3)?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0,
                Height: size.1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                // Three, so drawing never waits for the monitor to let go of a buffer.
                BufferCount: 3,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let swapchain = factory.CreateSwapChainForHwnd(&gpu.device, window, &desc, None, None)?;
            // Full screen is a borderless window; keep DXGI's own Alt+Enter out of it.
            factory.MakeWindowAssociation(window, DXGI_MWA_NO_ALT_ENTER)?;
            Ok(Self {
                video_device: gpu.device.cast()?,
                video_context: gpu.context.cast()?,
                context: gpu.context.clone(),
                swapchain,
                scaler: None,
                size,
            })
        }
    }

    pub fn resize(&mut self, size: (u32, u32)) -> Result<()> {
        if size == self.size || size.0 == 0 || size.1 == 0 {
            return Ok(());
        }
        self.scaler = None;
        // SAFETY: no view of the old buffers is alive.
        unsafe {
            self.context.ClearState();
            self.context.Flush();
            self.swapchain.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
        }
        self.size = size;
        Ok(())
    }

    /// Shows `picture` with whatever `over` draws on top of it. Without a picture,
    /// `over` has to cover everything.
    pub fn show(
        &mut self,
        picture: Option<&Picture>,
        over: impl FnOnce(&ID3D11Texture2D) -> Result<()>,
    ) -> Result<()> {
        // SAFETY: the back buffer lives until after the present.
        unsafe {
            let back: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
            if let Some(p) = picture {
                self.scale(p, &back)?;
            }
            over(&back)?;
            // No waiting: a newer frame replaces one Windows has not shown yet.
            self.swapchain.Present(0, DXGI_PRESENT(0)).ok()
        }
    }

    fn scale(&mut self, picture: &Picture, back: &ID3D11Texture2D) -> Result<()> {
        let mut texture = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: fills a descriptor on the stack.
        unsafe { picture.texture.GetDesc(&mut texture) };
        let key = (picture.crop, picture.full_range, picture.bt709, (texture.Width, texture.Height), self.size);
        if self.scaler.as_ref().is_none_or(|s| s.key != key) {
            self.scaler = Some(self.make_scaler(picture, key)?);
        }
        // SAFETY: views are created from live textures; the stream's borrowed view is
        // released by hand because the struct does not do it.
        unsafe {
            let scaler = self.scaler.as_mut().unwrap();
            let mut output = None;
            self.video_device.CreateVideoProcessorOutputView(
                back,
                &scaler.views,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut output),
            )?;
            let input = scaler.input(&self.video_device, picture)?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(input)),
                ..Default::default()
            };
            let result = self.video_context.VideoProcessorBlt(
                &scaler.processor,
                output.as_ref().unwrap(),
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result
        }
    }

    fn make_scaler(&self, picture: &Picture, key: Key) -> Result<Scaler> {
        let ((w, h), (width, height)) = (self.size, key.3);
        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        // SAFETY: straight set-up calls with stack descriptors.
        unsafe {
            let views = self.video_device.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: rate,
                OutputWidth: w,
                OutputHeight: h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            })?;
            let processor = self.video_device.CreateVideoProcessor(&views, 0)?;
            let c = &self.video_context;
            c.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            c.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            c.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&picture.crop));
            let dest = fit(picture.crop.right - picture.crop.left, picture.crop.bottom - picture.crop.top, w as i32, h as i32);
            c.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dest));
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } },
            };
            c.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            // Bit 2: BT.709 matrix instead of BT.601. Bits 4-5: 1 = 16-235, 2 = 0-255.
            let range = if picture.full_range { 2 } else { 1 };
            c.VideoProcessorSetStreamColorSpace(&processor, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (picture.bt709 as u32) << 2 | range << 4 });
            c.VideoProcessorSetOutputColorSpace(&processor, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 2 << 4 });
            Ok(Scaler {
                key,
                views,
                processor,
                inputs: Vec::new(),
            })
        }
    }
}

impl Scaler {
    /// The decoder cycles through a few textures, so their views are kept.
    fn input(&mut self, device: &ID3D11VideoDevice, p: &Picture) -> Result<ID3D11VideoProcessorInputView> {
        if let Some((.., v)) = self.inputs.iter().find(|(t, s, _)| *t == p.texture && *s == p.slice) {
            return Ok(v.clone());
        }
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: p.slice },
            },
        };
        let mut view = None;
        // SAFETY: `p.texture` is alive and was made on the same device.
        unsafe { device.CreateVideoProcessorInputView(&p.texture, &self.views, &desc, Some(&mut view))? };
        let view = view.unwrap();
        if self.inputs.len() >= 32 {
            self.inputs.clear();
        }
        self.inputs.push((p.texture.clone(), p.slice, view.clone()));
        Ok(view)
    }
}

/// Largest centred rectangle with the picture's shape.
fn fit(pw: i32, ph: i32, w: i32, h: i32) -> RECT {
    let (pw, ph) = (pw.max(1) as i64, ph.max(1) as i64);
    let (fw, fh) = if pw * h as i64 >= ph * w as i64 {
        (w, ((ph * w as i64 + pw / 2) / pw) as i32)
    } else {
        (((pw * h as i64 + ph / 2) / ph) as i32, h)
    };
    let (left, top) = ((w - fw) / 2, (h - fh) / 2);
    RECT { left, top, right: left + fw.max(1), bottom: top + fh.max(1) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_shape_of_the_picture() {
        assert_eq!(fit(1920, 1080, 960, 540), RECT { left: 0, top: 0, right: 960, bottom: 540 });
        assert_eq!(fit(498, 1080, 1920, 1080), RECT { left: 711, top: 0, right: 1209, bottom: 1080 });
        assert_eq!(fit(1920, 1080, 1000, 1000), RECT { left: 0, top: 218, right: 1000, bottom: 781 });
    }

    /// A camera frame that arrives in main memory reaches the graphics card unchanged,
    /// in a form the scaler accepts.
    #[test]
    fn uploads_camera_frames() {
        let gpu = Gpu::new().unwrap();
        let (w, h) = (640u32, 480u32);
        let frame: Vec<u8> = (0..w * h * 3 / 2).map(|i| (i * 7 + i / w) as u8).collect();
        let mut upload = Uploader::default();
        // SAFETY: buffers are written and read within the sizes they were made with.
        unsafe {
            for _ in 0..6 {
                let buffer = MFCreateMemoryBuffer(frame.len() as u32).unwrap();
                let mut p = std::ptr::null_mut();
                buffer.Lock(&mut p, None, None).unwrap();
                p.copy_from_nonoverlapping(frame.as_ptr(), frame.len());
                buffer.Unlock().unwrap();
                buffer.SetCurrentLength(frame.len() as u32).unwrap();
                let sample = MFCreateSample().unwrap();
                sample.AddBuffer(&buffer).unwrap();
                let picture = Picture::from_camera(&gpu, sample, &mut upload, (w, h), false, false).unwrap();

                let mut desc = D3D11_TEXTURE2D_DESC::default();
                picture.texture.GetDesc(&mut desc);
                let video: ID3D11VideoDevice = gpu.device.cast().unwrap();
                let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
                let views = video
                    .CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                        InputFrameRate: rate,
                        InputWidth: w,
                        InputHeight: h,
                        OutputFrameRate: rate,
                        OutputWidth: w,
                        OutputHeight: h,
                        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                    })
                    .unwrap();
                let processor = video.CreateVideoProcessor(&views, 0).unwrap();
                let key = (picture.crop, false, false, (w, h), (w, h));
                Scaler { key, views, processor, inputs: Vec::new() }.input(&video, &picture).unwrap();

                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                let mut copy = None;
                gpu.device.CreateTexture2D(&desc, None, Some(&mut copy)).unwrap();
                let copy = copy.unwrap();
                gpu.context.CopyResource(&copy, &picture.texture);
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                gpu.context.Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut map)).unwrap();
                for (y, row) in frame.chunks(w as usize).enumerate() {
                    let got = map.pData.cast::<u8>().add(y * map.RowPitch as usize);
                    assert_eq!(std::slice::from_raw_parts(got, w as usize), row, "row {y}");
                }
                gpu.context.Unmap(&copy, 0);
            }
        }
    }
}
