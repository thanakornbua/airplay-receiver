//! Mirroring sound: AAC-ELD frames → FFmpeg decoder → WASAPI.

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use shairplay::AudioSession;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HSTRING, PCSTR};

const CHANNELS: usize = 2;
/// Sound held back before playing starts, to ride out jitter, and the most that may
/// wait: above it the oldest is dropped so sound cannot fall behind the picture.
struct Delay {
    start_ms: usize,
    max_ms: usize,
}
const WIFI: Delay = Delay { start_ms: 60, max_ms: 180 };
const USB: Delay = Delay { start_ms: 20, max_ms: 80 };

// --- FFmpeg (avcodec 62, avutil 60), only what AAC decoding needs ---

const AV_CODEC_ID_AAC: c_int = 0x15002;
const AV_SAMPLE_FMT_FLTP: c_int = 8;
const PADDING: usize = 64;
/// AudioSpecificConfig: AAC-ELD, 44.1 kHz, stereo, 480 samples per frame.
const ELD_CONFIG: [u8; 4] = [0xf8, 0xe8, 0x50, 0x00];

/// Leading fields of `AVCodecParameters`.
#[repr(C)]
struct CodecParameters {
    codec_type: c_int,
    codec_id: c_int,
    codec_tag: u32,
    extradata: *mut u8,
    extradata_size: c_int,
}

/// Leading fields of `AVPacket`.
#[repr(C)]
struct Packet {
    buf: *mut c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: c_int,
}

/// Leading fields of `AVFrame`.
#[repr(C)]
struct Frame {
    data: [*mut u8; 8],
    linesize: [c_int; 8],
    extended_data: *mut *mut u8,
    width: c_int,
    height: c_int,
    nb_samples: c_int,
    format: c_int,
}

type Ctx = *mut c_void;

macro_rules! ffmpeg {
    ($($lib:ident { $($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)* })*) => {
        #[allow(non_snake_case)]
        struct Ffmpeg { $($($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*)* }
        impl Ffmpeg {
            fn load() -> Result<Self, String> {
                let dir = dll_dir()?;
                // Dependencies first, each by full path.
                let util = load(&dir, "avutil-60.dll")?;
                load(&dir, "swresample-6.dll")?;
                let codec = load(&dir, "avcodec-62.dll")?;
                let module = |name| if name == "avutil" { util } else { codec };
                Ok(Self { $($($name: {
                    let name = concat!(stringify!($name), "\0");
                    // SAFETY: the name is NUL-terminated and the signature matches the
                    // headers of the pinned FFmpeg version.
                    unsafe {
                        let p = GetProcAddress(module(stringify!($lib)), PCSTR(name.as_ptr()))
                            .ok_or(concat!("missing FFmpeg function ", stringify!($name)))?;
                        std::mem::transmute::<unsafe extern "system" fn() -> isize,
                            unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p)
                    }
                },)*)* })
            }
        }
    };
}

ffmpeg! {
    avutil {
        av_mallocz: fn(usize) -> *mut c_void;
        av_frame_alloc: fn() -> *mut Frame;
        av_frame_free: fn(*mut *mut Frame);
        av_opt_set_int: fn(Ctx, *const c_char, i64, c_int) -> c_int;
        av_log_set_level: fn(c_int);
    }
    avcodec {
        avcodec_find_decoder: fn(c_int) -> *const c_void;
        avcodec_alloc_context3: fn(*const c_void) -> Ctx;
        avcodec_free_context: fn(*mut Ctx);
        avcodec_parameters_alloc: fn() -> *mut CodecParameters;
        avcodec_parameters_free: fn(*mut *mut CodecParameters);
        avcodec_parameters_to_context: fn(Ctx, *const CodecParameters) -> c_int;
        avcodec_open2: fn(Ctx, *const c_void, *mut *mut c_char) -> c_int;
        av_packet_alloc: fn() -> *mut Packet;
        av_packet_free: fn(*mut *mut Packet);
        avcodec_send_packet: fn(Ctx, *const Packet) -> c_int;
        avcodec_receive_frame: fn(Ctx, *mut Frame) -> c_int;
    }
}

/// `ffmpeg\` beside the program. Tests and debug builds use the vendored copy; a release build
/// must not depend on the folder it was built in.
fn dll_dir() -> Result<PathBuf, String> {
    #[cfg(any(test, debug_assertions))]
    let dir = Some(PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "\\vendor\\ffmpeg")));
    #[cfg(not(any(test, debug_assertions)))]
    let dir = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join("ffmpeg")));
    dir.filter(|d| d.join("avcodec-62.dll").is_file())
        .ok_or_else(|| "FFmpeg libraries not found".into())
}

fn load(dir: &std::path::Path, name: &str) -> Result<windows::Win32::Foundation::HMODULE, String> {
    let path = HSTRING::from(dir.join(name).as_os_str());
    // SAFETY: loading a known library by absolute path.
    unsafe { LoadLibraryExW(&path, None, LOAD_WITH_ALTERED_SEARCH_PATH) }
        .map_err(|e| format!("{name}: {e}"))
}

pub struct EldDecoder {
    ff: Ffmpeg,
    ctx: Ctx,
    packet: *mut Packet,
    frame: *mut Frame,
    input: Vec<u8>,
}

// SAFETY: the FFmpeg objects are owned here and only used through `&mut self`.
unsafe impl Send for EldDecoder {}
unsafe impl Sync for EldDecoder {}

impl EldDecoder {
    pub fn new() -> Result<Self, String> {
        let ff = Ffmpeg::load()?;
        // SAFETY: standard FFmpeg set-up sequence; every pointer is checked, and
        // `Drop` frees whatever was allocated (the free functions accept null).
        unsafe {
            let codec = (ff.avcodec_find_decoder)(AV_CODEC_ID_AAC);
            if codec.is_null() {
                return Err("FFmpeg has no AAC decoder".into());
            }
            let ctx = (ff.avcodec_alloc_context3)(codec);
            let packet = (ff.av_packet_alloc)();
            let frame = (ff.av_frame_alloc)();
            let me = Self { ff, ctx, packet, frame, input: Vec::new() };
            let mut par = (me.ff.avcodec_parameters_alloc)();
            let extra = (me.ff.av_mallocz)(ELD_CONFIG.len() + PADDING).cast::<u8>();
            if ctx.is_null() || packet.is_null() || frame.is_null() || par.is_null() || extra.is_null() {
                return Err("out of memory".into());
            }
            extra.copy_from_nonoverlapping(ELD_CONFIG.as_ptr(), ELD_CONFIG.len());
            (*par).codec_type = 1; // audio
            (*par).codec_id = AV_CODEC_ID_AAC;
            (*par).extradata = extra; // now owned by `par`
            (*par).extradata_size = ELD_CONFIG.len() as c_int;
            let mut rc = (me.ff.avcodec_parameters_to_context)(ctx, par);
            (me.ff.avcodec_parameters_free)(&mut par);
            // Errors are reported once by `MirrorAudio`, not for every frame.
            (me.ff.av_log_set_level)(8);
            if rc >= 0 {
                // The low-delay path never fills this in from the configuration, and
                // FFmpeg then discards every decoded frame.
                rc = (me.ff.av_opt_set_int)(ctx, c"ar".as_ptr(), 44_100, 0);
            }
            if rc >= 0 {
                rc = (me.ff.avcodec_open2)(ctx, codec, std::ptr::null_mut());
            }
            if rc < 0 {
                return Err(format!("FFmpeg refused AAC-ELD (error {rc})"));
            }
            Ok(me)
        }
    }

    /// Decodes one frame and appends interleaved stereo samples to `out`.
    pub fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<(), i32> {
        self.input.clear();
        self.input.extend_from_slice(data);
        self.input.resize(data.len() + PADDING, 0);
        // SAFETY: the packet borrows `input` only during `avcodec_send_packet`, which
        // copies unowned data; the frame is planar float as checked below.
        unsafe {
            (*self.packet).data = self.input.as_mut_ptr();
            (*self.packet).size = data.len() as c_int;
            let rc = (self.ff.avcodec_send_packet)(self.ctx, self.packet);
            (*self.packet).data = std::ptr::null_mut();
            (*self.packet).size = 0;
            if rc < 0 {
                return Err(rc);
            }
            while (self.ff.avcodec_receive_frame)(self.ctx, self.frame) >= 0 {
                let f = &*self.frame;
                if f.format != AV_SAMPLE_FMT_FLTP || f.data[0].is_null() {
                    return Err(-1);
                }
                let n = f.nb_samples.max(0) as usize;
                let left = std::slice::from_raw_parts(f.data[0].cast::<f32>(), n);
                let right = if f.data[1].is_null() {
                    left
                } else {
                    std::slice::from_raw_parts(f.data[1].cast::<f32>(), n)
                };
                out.extend(left.iter().zip(right).flat_map(|(l, r)| [*l, *r]));
            }
        }
        Ok(())
    }
}

impl Drop for EldDecoder {
    fn drop(&mut self) {
        // SAFETY: allocated in `new`, freed once; null is accepted.
        unsafe {
            (self.ff.av_frame_free)(&mut self.frame);
            (self.ff.av_packet_free)(&mut self.packet);
            (self.ff.avcodec_free_context)(&mut self.ctx);
        }
    }
}

// --- Playback ---

/// Linear gain shared between threads, stored as `f32` bits, and the mute button.
pub struct Gain(AtomicU32, AtomicBool);

impl Gain {
    pub fn new() -> Self {
        Self(AtomicU32::new(1.0f32.to_bits()), AtomicBool::new(false))
    }
    /// AirPlay volume: 0 dB is full, -144 dB is mute.
    pub fn set_db(&self, db: f32) {
        let gain = if db <= -100.0 { 0.0 } else { 10f32.powf(db.min(0.0) / 20.0) };
        self.0.store(gain.to_bits(), Ordering::Relaxed);
    }
    pub fn set_muted(&self, muted: bool) {
        self.1.store(muted, Ordering::Relaxed);
    }
    fn get(&self) -> f32 {
        if self.1.load(Ordering::Relaxed) { 0.0 } else { f32::from_bits(self.0.load(Ordering::Relaxed)) }
    }
}

/// Jitter buffer between the network and the sound card.
struct Queue {
    samples: VecDeque<f32>,
    rate: usize,
    playing: bool,
    delay: Delay,
}

impl Queue {
    fn ms(&self, ms: usize) -> usize {
        self.rate * ms / 1000 * CHANNELS
    }
    fn push(&mut self, samples: &[f32]) {
        self.samples.extend(samples);
        if self.samples.len() > self.ms(self.delay.max_ms) {
            let excess = self.samples.len() - self.ms(self.delay.start_ms);
            self.samples.drain(..excess);
        }
    }
    fn fill(&mut self, out: &mut [f32], gain: f32) {
        self.playing |= self.samples.len() >= self.ms(self.delay.start_ms);
        let n = if self.playing { out.len().min(self.samples.len()) } else { 0 };
        for (o, s) in out.iter_mut().zip(self.samples.drain(..n)) {
            *o = s * gain;
        }
        if n < out.len() {
            out[n..].fill(0.0);
            self.playing = false;
        }
    }
}

pub struct MirrorAudio {
    decoder: Option<EldDecoder>,
    pcm: Vec<f32>,
    queue: Arc<Mutex<Queue>>,
    stop: Arc<AtomicBool>,
    player: Option<JoinHandle<()>>,
    frames: u64,
    errors: u64,
}

impl MirrorAudio {
    pub fn new(rate: u32, gain: Arc<Gain>, encoded: bool) -> Self {
        Self::with_delay(rate, gain, encoded, WIFI)
    }

    /// A cable has far less jitter than Wi-Fi.
    pub fn for_usb(rate: u32, gain: Arc<Gain>) -> Self {
        Self::with_delay(rate, gain, false, USB)
    }

    fn with_delay(rate: u32, gain: Arc<Gain>, encoded: bool, delay: Delay) -> Self {
        let queue = Arc::new(Mutex::new(Queue {
            samples: VecDeque::new(),
            rate: rate as usize,
            playing: false,
            delay,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let player = std::thread::Builder::new()
            .name("sound".into())
            .spawn({
                let (queue, stop) = (queue.clone(), stop.clone());
                move || play_until_stopped(rate, &queue, &gain, &stop)
            })
            .ok();
        let decoder = encoded.then(EldDecoder::new).and_then(|d| {
            d.inspect_err(|e| tracing::error!("No sound: {e}")).ok()
        });
        Self { decoder, pcm: Vec::with_capacity(2048), queue, stop, player, frames: 0, errors: 0 }
    }
}

impl AudioSession for MirrorAudio {
    fn audio_process(&mut self, samples: &[f32]) {
        self.queue.lock().unwrap().push(samples);
    }

    fn audio_encoded(&mut self, frame: &[u8]) {
        let Some(decoder) = &mut self.decoder else { return };
        self.pcm.clear();
        self.frames += 1;
        let result = decoder.decode(frame, &mut self.pcm);
        let empty = if self.pcm.is_empty() { Err(0) } else { Ok(()) };
        if let Err(rc) = result.and(empty) {
            self.errors += 1;
            if self.errors.is_power_of_two() {
                tracing::warn!(rc, errors = self.errors, frames = self.frames, "Sound frame not decoded");
            }
            return;
        }
        if self.frames == 1 {
            tracing::info!(samples = self.pcm.len() / CHANNELS, "First sound frame decoded");
        }
        self.queue.lock().unwrap().push(&self.pcm);
    }

    fn audio_flush(&mut self) {
        self.queue.lock().unwrap().samples.clear();
    }
}

impl Drop for MirrorAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(p) = self.player.take() {
            let _ = p.join();
        }
        tracing::info!(frames = self.frames, errors = self.errors, "Sound ended");
    }
}

fn play_until_stopped(rate: u32, queue: &Mutex<Queue>, gain: &Gain, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        // Returns early when the output device changes; open the new one.
        if let Err(e) = play(rate, queue, gain, stop) {
            tracing::warn!("Sound output: {e}");
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }
}

/// A Windows event object.
pub struct Event(pub HANDLE);
impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: created by `CreateEventW` and closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn play(rate: u32, queue: &Mutex<Queue>, gain: &Gain, stop: &AtomicBool) -> windows::core::Result<()> {
    let block = (CHANNELS * size_of::<f32>()) as u16;
    let format = WAVEFORMATEX {
        wFormatTag: 3, // IEEE float
        nChannels: CHANNELS as u16,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * block as u32,
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    // SAFETY: standard WASAPI shared-mode loop; the buffer returned by `GetBuffer`
    // holds exactly `free` frames of the format above until `ReleaseBuffer`.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            200_000, // 20 ms
            0,
            &format,
            None,
        )?;
        let ready = Event(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(ready.0)?;
        let size = client.GetBufferSize()?;
        let render: IAudioRenderClient = client.GetService()?;
        client.Start()?;
        while !stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(ready.0, 200) != WAIT_OBJECT_0 {
                continue;
            }
            let free = size - client.GetCurrentPadding()?;
            if free > 0 {
                let p = render.GetBuffer(free)?.cast::<f32>();
                let out = std::slice::from_raw_parts_mut(p, free as usize * CHANNELS);
                queue.lock().unwrap().fill(out, gain.get());
                render.ReleaseBuffer(free, 0)?;
            }
        }
        client.Stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue() -> Queue {
        Queue { samples: VecDeque::new(), rate: 1000, playing: false, delay: WIFI }
    }

    #[test]
    fn waits_for_the_prefill_then_plays() {
        let mut q = queue();
        let mut out = [9.0; 4];
        q.push(&[1.0; 100]);
        q.fill(&mut out, 1.0);
        assert_eq!(out, [0.0; 4]);
        q.push(&[1.0; 20]);
        q.fill(&mut out, 0.5);
        assert_eq!(out, [0.5; 4]);
    }

    #[test]
    fn delay_is_bounded() {
        let mut q = queue();
        for _ in 0..100 {
            q.push(&[1.0; 50]);
            assert!(q.samples.len() <= q.ms(WIFI.max_ms));
        }
    }

    #[test]
    fn volume_in_decibels() {
        let g = Gain::new();
        g.set_db(-144.0);
        assert_eq!(g.get(), 0.0);
        g.set_db(-20.0);
        assert!((g.get() - 0.1).abs() < 1e-6);
        g.set_db(0.0);
        g.set_muted(true);
        assert_eq!(g.get(), 0.0);
        g.set_muted(false);
        assert_eq!(g.get(), 1.0);
    }

    #[test]
    fn a_silent_frame_gives_480_silent_samples() {
        let mut d = EldDecoder::new().unwrap();
        let mut out = Vec::new();
        for _ in 0..3 {
            d.decode(&[0; 32], &mut out).unwrap();
        }
        assert_eq!(out.len(), 3 * 480 * CHANNELS);
        assert!(out.iter().all(|s| s.abs() < 1e-3));
    }

    #[test]
    fn ffmpeg_opens_aac_eld() {
        let mut d = EldDecoder::new().unwrap();
        // Damaged input must come back as an error or silence, never a crash.
        let mut out = Vec::new();
        for n in 0..200u32 {
            let junk: Vec<u8> = (0..n).map(|i| (i.wrapping_mul(97) ^ n) as u8).collect();
            let _ = d.decode(&junk, &mut out);
        }
    }
}
