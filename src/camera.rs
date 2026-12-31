//! USB viewing: webcams and HDMI capture cards through Media Foundation, and the
//! sound input that belongs to the same device.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shairplay::AudioSession;
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_ContainerId;
use windows::Win32::Devices::Properties::*;
use windows::Win32::Foundation::{DEVPROPKEY, E_ACCESSDENIED, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{PropVariantToGUID, PropVariantToUInt32};
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Error, GUID, HSTRING, Interface, PWSTR, Result};

use crate::audio::{Event as Signal, Gain, MirrorAudio};
use crate::stage::Stage;
use crate::state::Event;
use crate::video::{Gpu, Picture, Uploader};

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Camera {
    pub name: String,
    /// Windows' path of the device, which stays the same while it is plugged in.
    pub link: String,
}

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
/// Container of everything built into the PC itself.
const BUILT_IN: GUID = GUID::from_u128(0x00000000_0000_0000_ffff_ffffffffffff);

fn devices() -> Result<Vec<(Camera, IMFActivate)>> {
    // SAFETY: the array and the strings are allocated by Media Foundation and freed here.
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.unwrap();
        attributes.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)?;
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        MFEnumDeviceSources(&attributes, &mut list, &mut count)?;
        let found: Vec<IMFActivate> = (0..count as usize).filter_map(|i| list.add(i).read()).collect();
        CoTaskMemFree(Some(list.cast()));
        let text = |a: &IMFActivate, key: &GUID| {
            let (mut p, mut n) = (PWSTR::null(), 0);
            a.GetAllocatedString(key, &mut p, &mut n)?;
            let s = String::from_utf16_lossy(p.as_wide());
            CoTaskMemFree(Some(p.0.cast()));
            Result::Ok(s)
        };
        Ok(found
            .into_iter()
            .filter_map(|a| {
                let name = text(&a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).ok()?;
                let link = text(&a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).ok()?;
                Some((Camera { name, link }, a))
            })
            .collect())
    }
}

/// Looks for cameras on a thread of its own and posts the list.
pub fn list(stage: &Stage) {
    let stage = stage.clone();
    std::thread::spawn(move || {
        start_com();
        match devices() {
            Ok(d) => {
                let cameras: Vec<Camera> = d.into_iter().map(|(c, _)| c).collect();
                tracing::debug!(?cameras, "Cameras");
                stage.post(Event::Cameras(cameras));
            }
            Err(e) => tracing::warn!("Cameras: {e}"),
        }
    });
}

fn start_com() {
    // SAFETY: once per thread; the threads here end with their work.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// An open camera. Dropping it closes the camera.
pub struct Session {
    pub id: u64,
    stop: Arc<AtomicBool>,
    newest: Arc<Mutex<Option<Picture>>>,
}

impl Session {
    pub fn open(gpu: &Gpu, camera: Camera, gain: Arc<Gain>, stage: Stage) -> Self {
        static COUNT: AtomicU64 = AtomicU64::new(1);
        let id = COUNT.fetch_add(1, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let newest = Arc::new(Mutex::new(None));
        std::thread::spawn({
            let (stop, stage, link) = (stop.clone(), stage.clone(), camera.link.clone());
            move || {
                start_com();
                sound(id, &link, gain, &stage, &stop);
            }
        });
        std::thread::spawn({
            let (gpu, stop, newest) = (gpu.clone(), stop.clone(), newest.clone());
            move || {
                start_com();
                if let Err(e) = pictures(&gpu, &camera, &newest, &stage, &stop)
                    && !stop.load(Ordering::Relaxed)
                {
                    tracing::warn!("{}: {e}", camera.name);
                    stage.post(Event::CameraFailed { session: id, message: explain(&camera.name, &e) });
                }
            }
        });
        Self { id, stop, newest }
    }

    /// The newest picture, if there is one that was not taken yet.
    pub fn take(&self) -> Option<Picture> {
        self.newest.lock().unwrap().take()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn is_busy(e: &Error) -> bool {
    // "In use", as reported by the camera service and by USB drivers.
    [MF_E_HW_MFT_FAILED_START_STREAMING.0, MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED.0, 0x800700AAu32 as i32, 0x80070020u32 as i32]
        .contains(&e.code().0)
}

fn explain(name: &str, e: &Error) -> String {
    match e.code() {
        E_ACCESSDENIED => "Camera access is off. Turn it on in Windows privacy settings.".into(),
        MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED | MF_E_NOT_FOUND | MF_E_SHUTDOWN => format!("{name} was unplugged."),
        _ if is_busy(e) => format!("{name} is in use by another app."),
        _ => format!("{name} could not be opened."),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Mode {
    width: u32,
    height: u32,
    fps: f32,
    /// Lower is less work: uncompressed first.
    cost: u32,
}

/// Order of preference: moving pictures, up to Full HD, up to 60 a second, then the
/// larger picture, then the cheaper format.
fn rank(m: &Mode) -> (bool, u32, u32, u32, std::cmp::Reverse<u32>) {
    let area = m.width * m.height;
    (m.fps >= 23.0, area.min(1920 * 1080), m.fps.min(60.0).round() as u32, area, std::cmp::Reverse(m.cost))
}

fn mode(kind: &IMFMediaType) -> Option<Mode> {
    // SAFETY: attribute reads on a live media type.
    unsafe {
        let size = kind.GetUINT64(&MF_MT_FRAME_SIZE).ok()?;
        let rate = kind.GetUINT64(&MF_MT_FRAME_RATE).ok()?;
        let format = kind.GetGUID(&MF_MT_SUBTYPE).ok()?;
        let cost = [MFVideoFormat_NV12, MFVideoFormat_YUY2, MFVideoFormat_UYVY, MFVideoFormat_MJPG, MFVideoFormat_H264]
            .iter()
            .position(|f| *f == format)
            .unwrap_or(9) as u32;
        Some(Mode {
            width: (size >> 32) as u32,
            height: size as u32,
            fps: (rate >> 32) as f32 / (rate as u32).max(1) as f32,
            cost,
        })
    }
}

struct Source(IMFMediaSource);
impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: ends the source once; this is what turns the camera light off.
        let _ = unsafe { self.0.Shutdown() };
    }
}

fn pictures(gpu: &Gpu, camera: &Camera, newest: &Mutex<Option<Picture>>, stage: &Stage, stop: &AtomicBool) -> Result<()> {
    let mut tries = 0;
    let (_source, reader) = loop {
        match open_reader(gpu, camera) {
            // The previous session of this app may still be letting go of it.
            Err(e) if is_busy(&e) && tries < 10 && !stop.load(Ordering::Relaxed) => tries += 1,
            other => break other?,
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let mut look = Look::read(&reader)?;
    let mut upload = Uploader::default();
    while !stop.load(Ordering::Relaxed) {
        let (mut flags, mut sample) = (0, None);
        // SAFETY: synchronous read; the out-pointers live for the call.
        unsafe { reader.ReadSample(VIDEO, 0, None, Some(&mut flags), None, Some(&mut sample))? };
        let has = |f: MF_SOURCE_READER_FLAG| flags & f.0 as u32 != 0;
        if has(MF_SOURCE_READERF_ENDOFSTREAM) || has(MF_SOURCE_READERF_ERROR) {
            return Err(MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED.into());
        }
        if has(MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED) {
            look = Look::read(&reader)?;
        }
        let Some(sample) = sample else { continue };
        let picture = Picture::from_camera(gpu, sample, &mut upload, look.size, look.full_range, look.bt709)?;
        if stop.load(Ordering::Relaxed) {
            break;
        }
        // Replaces a picture that was not drawn in time.
        *newest.lock().unwrap() = Some(picture);
        stage.wake();
    }
    Ok(())
}

fn open_reader(gpu: &Gpu, camera: &Camera) -> Result<(Source, IMFSourceReader)> {
    let (_, device) =
        devices()?.into_iter().find(|(c, _)| c.link == camera.link).ok_or(Error::from_hresult(MF_E_NOT_FOUND))?;
    // SAFETY: Media Foundation set-up; interfaces outlive the calls.
    unsafe {
        let source = Source(device.ActivateObject()?);
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 4)?;
        let attributes = attributes.unwrap();
        attributes.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &gpu.manager)?;
        attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
        let reader = MFCreateSourceReaderFromMediaSource(&source.0, &attributes)?;

        let best = (0..)
            .map_while(|i| reader.GetNativeMediaType(VIDEO, i).ok())
            .filter_map(|t| Some((mode(&t)?, t)))
            .max_by_key(|(m, _)| rank(m));
        let (mode, native) = best.ok_or(Error::from_hresult(MF_E_INVALIDMEDIATYPE))?;
        tracing::info!(name = camera.name, ?mode, "Camera opened");
        reader.cast::<IMFSourceReaderEx>()?.SetNativeMediaType(VIDEO, &native)?;
        let output = MFCreateMediaType()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader.SetCurrentMediaType(VIDEO, None, &output)?;
        Ok((source, reader))
    }
}

/// How the delivered pictures are to be read.
struct Look {
    size: (u32, u32),
    full_range: bool,
    bt709: bool,
}

impl Look {
    fn read(reader: &IMFSourceReader) -> Result<Self> {
        // SAFETY: attribute reads on a live media type.
        unsafe {
            let kind = reader.GetCurrentMediaType(VIDEO)?;
            let size = kind.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let size = ((size >> 32) as u32, size as u32);
            let is = |key, value: i32| kind.GetUINT32(key).map(|v| v == value as u32).ok();
            Ok(Self {
                size,
                full_range: is(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0).unwrap_or(false),
                bt709: is(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0).unwrap_or(size.1 > 576),
            })
        }
    }
}

// --- Sound ---

const RATE: u32 = 48_000;

fn sound(session: u64, link: &str, gain: Arc<Gain>, stage: &Stage, stop: &AtomicBool) {
    let input = container(link).filter(|c| *c != BUILT_IN).and_then(|c| sound_input(c).ok().flatten());
    let Some((device, microphone)) = input else {
        stage.post(Event::CameraSound { session, muted: None });
        return;
    };
    // A live microphone next to the speakers would howl, so it waits for a click.
    // Capture cards that carry HDMI sound start at once.
    gain.set_muted(microphone);
    stage.post(Event::CameraSound { session, muted: Some(microphone) });
    let mut player = MirrorAudio::for_usb(RATE, gain);
    if let Err(e) = record(&device, &mut player, stop) {
        tracing::warn!("Camera sound: {e}");
        stage.post(Event::CameraSound { session, muted: None });
    }
}

/// The physical device that a camera is part of.
fn container(link: &str) -> Option<GUID> {
    // SAFETY: each buffer is as large as the size passed with it.
    unsafe {
        let mut kind = DEVPROPTYPE::default();
        let mut id = [0u16; 512];
        let mut size = size_of_val(&id) as u32;
        let key = &DEVPKEY_Device_InstanceId as *const DEVPROPKEY;
        CM_Get_Device_Interface_PropertyW(&HSTRING::from(link), key, &mut kind, Some(id.as_mut_ptr().cast()), &mut size, 0)
            .0
            .eq(&0)
            .then_some(())?;
        let mut node = 0;
        let id = PWSTR(id.as_mut_ptr());
        (CM_Locate_DevNodeW(&mut node, id, CM_LOCATE_DEVNODE_NORMAL).0 == 0).then_some(())?;
        let mut container = GUID::zeroed();
        let mut size = size_of::<GUID>() as u32;
        let out = (&raw mut container).cast();
        (CM_Get_DevNode_PropertyW(node, &DEVPKEY_Device_ContainerId, &mut kind, Some(out), &mut size, 0).0 == 0)
            .then_some(container)
    }
}

/// The sound input of a physical device, and whether it is a microphone.
fn sound_input(container: GUID) -> Result<Option<(IMMDevice, bool)>> {
    // SAFETY: COM calls on live interfaces.
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let list = devices.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        for i in 0..list.GetCount()? {
            let device = list.Item(i)?;
            let store = device.OpenPropertyStore(STGM_READ)?;
            let Ok(id) = store.GetValue(&PKEY_Device_ContainerId).and_then(|v| PropVariantToGUID(&v)) else { continue };
            if id == container {
                let form = store.GetValue(&PKEY_AudioEndpoint_FormFactor).and_then(|v| PropVariantToUInt32(&v));
                return Ok(Some((device, form.is_ok_and(|f| f == Microphone.0 as u32))));
            }
        }
        Ok(None)
    }
}

fn record(device: &IMMDevice, player: &mut MirrorAudio, stop: &AtomicBool) -> Result<()> {
    let format = WAVEFORMATEX {
        wFormatTag: 3, // IEEE float
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    // SAFETY: standard WASAPI shared-mode loop; `GetBuffer` returns `frames` stereo
    // frames of the format above, valid until `ReleaseBuffer`.
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            200_000, // 20 ms
            0,
            &format,
            None,
        )?;
        let ready = Signal(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(ready.0)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        while !stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(ready.0, 200) != WAIT_OBJECT_0 {
                continue;
            }
            while capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let samples = std::slice::from_raw_parts(data.cast::<f32>(), frames as usize * 2);
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                    player.audio_process(samples);
                } else {
                    player.audio_process(&vec![0.0; samples.len()]);
                }
                capture.ReleaseBuffer(frames)?;
            }
        }
        client.Stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn best(modes: &[(u32, u32, f32, u32)]) -> (u32, u32, f32, u32) {
        let m = modes.iter().map(|&(width, height, fps, cost)| Mode { width, height, fps, cost });
        let m = m.max_by_key(rank).unwrap();
        (m.width, m.height, m.fps, m.cost)
    }

    #[test]
    fn picks_a_smooth_sharp_mode() {
        // A USB 2 capture card: uncompressed Full HD is only 5 pictures a second.
        let card = [(1920, 1080, 5.0, 1), (1920, 1080, 60.0, 3), (1280, 720, 10.0, 1), (640, 480, 30.0, 1)];
        assert_eq!(best(&card), (1920, 1080, 60.0, 3));
        // The same mode twice: take the uncompressed one.
        assert_eq!(best(&[(1280, 720, 30.0, 3), (1280, 720, 30.0, 0)]), (1280, 720, 30.0, 0));
        // Smooth Full HD beats slow 4K, but 4K at 60 is best.
        assert_eq!(best(&[(3840, 2160, 30.0, 3), (1920, 1080, 60.0, 0)]), (1920, 1080, 60.0, 0));
        assert_eq!(best(&[(3840, 2160, 60.0, 3), (1920, 1080, 60.0, 0)]), (3840, 2160, 60.0, 3));
    }
}
