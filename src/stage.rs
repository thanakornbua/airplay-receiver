//! The picture thread: takes frames and events, decodes, and draws. Everything that
//! puts something on screen happens here. It sleeps while nothing changes.

use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use shairplay::{Disconnector, PacketKind, VideoPacket};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET};
use windows::Win32::System::Power::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::Result;

use crate::audio::Gain;
use crate::paint::{Painter, Standby};
use crate::state::{Command, Event, Show, State};
use crate::ui::{Controls, Layout};
use crate::video::{Codec, Decoder, Gpu, Picture, Screen};
use crate::{APP_CURSOR, APP_FULL_SCREEN, camera, nal};

/// Frames that may wait for the picture thread. When it is full the network side
/// waits, and the sender slows down, instead of delay building up here.
const FRAME_QUEUE: usize = 8;
/// tcas "micro" motion: 200 ms, ease-out.
const FADE: Duration = Duration::from_millis(200);

pub enum Message {
    /// A piece of mirroring stream number `.0`. Later streams have higher numbers.
    Packet(u64, VideoPacket),
    Wake,
}

/// The way in to the picture thread, for all other threads.
#[derive(Clone)]
pub struct Stage {
    queue: SyncSender<Message>,
    events: Arc<Mutex<Vec<Event>>>,
}

impl Stage {
    pub fn new() -> (Self, Receiver<Message>) {
        let (queue, inbox) = sync_channel(FRAME_QUEUE);
        (Self { queue, events: Arc::default() }, inbox)
    }
    /// Waits while the picture thread is behind; see `FRAME_QUEUE`.
    pub fn packet(&self, stream: u64, packet: VideoPacket) {
        let _ = self.queue.send(Message::Packet(stream, packet));
    }
    /// Never waits.
    pub fn post(&self, event: Event) {
        self.events.lock().unwrap().push(event);
        self.wake();
    }
    pub fn wake(&self) {
        // When the queue is full the thread is awake anyway.
        let _ = self.queue.try_send(Message::Wake);
    }
}

pub struct Links {
    pub window: usize,
    pub stage: Stage,
    pub airplay: Arc<Gain>,
    pub disconnector: Arc<OnceLock<Disconnector>>,
}

/// Runs until the program ends.
pub fn run(inbox: &Receiver<Message>, links: &Links) -> Result<()> {
    let mut state = State::default();
    loop {
        let lost = |c| [DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DEVICE_HUNG].contains(&c);
        match Player::new(links, &mut state).and_then(|mut p| p.run(inbox)) {
            // The graphics driver was updated or restarted. Senders only begin with a
            // complete picture, so they have to connect again.
            Err(e) if lost(e.code()) => {
                tracing::warn!("Graphics card restarted: {e}");
                if let Some(d) = links.disconnector.get() {
                    d.disconnect_all();
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            other => return other,
        }
    }
}

struct Player<'a> {
    links: &'a Links,
    state: &'a mut State,
    gpu: Gpu,
    screen: Screen,
    painter: Painter,
    decoder: Option<Decoder>,
    config: Option<Vec<u8>>,
    /// Newest mirroring stream, and the newest one that has ended.
    stream: u64,
    ended: u64,
    mirror: Option<Picture>,
    camera: Option<camera::Session>,
    camera_gain: Arc<Gain>,
    camera_picture: Option<Picture>,
    size: (u32, u32),
    controls: Controls,
    layout: Layout,
    fade: Fade,
    cursor: bool,
    awake: bool,
    stats: Stats,
}

impl<'a> Player<'a> {
    fn new(links: &'a Links, state: &'a mut State) -> Result<Self> {
        let gpu = Gpu::new()?;
        let size = crate::window_size();
        let screen = Screen::new(&gpu, HWND(links.window as *mut _), size)?;
        let painter = Painter::new(&gpu.device)?;
        let controls = state.controls();
        let mut me = Self {
            links,
            state,
            gpu,
            screen,
            painter,
            decoder: None,
            config: None,
            stream: 0,
            ended: 0,
            mirror: None,
            camera: None,
            camera_gain: Arc::new(Gain::new()),
            camera_picture: None,
            size,
            controls,
            layout: Layout::default(),
            fade: Fade::default(),
            cursor: true,
            awake: false,
            stats: Stats::default(),
        };
        me.arrange()?;
        Ok(me)
    }

    fn run(&mut self, inbox: &Receiver<Message>) -> Result<()> {
        let mut minute = u16::MAX;
        loop {
            let now = Instant::now();
            let mut wait = self.state.deadline().map_or(Duration::MAX, |d| d.saturating_duration_since(now));
            if self.state.show() == Show::Standby {
                wait = wait.min(until_next_minute());
            }
            if self.fade.running(now) {
                wait = wait.min(Duration::from_millis(16));
            }
            let first = match inbox.recv_timeout(wait.min(Duration::from_secs(3600))) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            };
            let started = Instant::now();
            let mut dirty = false;
            let mut frames = 0;

            // Take everything that is waiting; only the newest picture is drawn.
            for message in first.into_iter().chain(inbox.try_iter()) {
                if let Message::Packet(stream, packet) = message {
                    frames += u32::from(packet.kind == PacketKind::Payload);
                    dirty |= self.mirror_packet(stream, &packet);
                }
            }
            if let Some(p) = self.camera.as_ref().and_then(camera::Session::take)
                && self.state.show() != Show::AirPlay
            {
                self.camera_picture = Some(p);
                self.state.camera_started();
                dirty = true;
                frames += 1;
            }
            let events = std::mem::take(&mut *self.links.stage.events.lock().unwrap());
            for event in events {
                if let Event::MirrorEnded(stream) = event {
                    self.ended = self.ended.max(stream);
                    if stream != self.stream {
                        continue;
                    }
                    (self.decoder, self.config, self.mirror) = (None, None, None);
                }
                if let Event::Resized = event {
                    dirty = true;
                }
                let session = self.camera.as_ref().map_or(0, |c| c.id);
                if let Some(command) = self.state.handle(event, &self.layout, session, started) {
                    self.obey(command);
                }
                // A later event may click on what this one brought up.
                dirty |= self.arrange()?;
            }
            self.state.tick(started);
            dirty |= self.arrange()?;
            dirty |= self.fade.turn(self.state.controls_visible(), started);

            let time = local_time();
            if self.state.show() == Show::Standby && minute != time.1 {
                minute = time.1;
                dirty = true;
            }
            if dirty {
                self.draw(time, started)?;
            }
            self.follow_up();
            if frames > 0 {
                self.stats.add(frames, dirty, started.elapsed());
                self.stats.report(self.state.show(), self.decoder.as_ref().map(|d| d.codec));
            }
        }
    }

    /// Returns whether there is a new picture.
    fn mirror_packet(&mut self, stream: u64, packet: &VideoPacket) -> bool {
        if stream <= self.ended || stream < self.stream {
            return false;
        }
        if stream > self.stream {
            self.stream = stream;
            (self.decoder, self.config) = (None, None);
        }
        match decode(&self.gpu, &mut self.decoder, &mut self.config, packet) {
            Ok(Some(picture)) => {
                self.mirror = Some(picture);
                if let Some(command) = self.state.mirror_started() {
                    self.obey(command);
                }
                true
            }
            Ok(None) => false,
            Err(e) => {
                self.stats.failed += 1;
                if self.stats.failed.is_power_of_two() {
                    tracing::warn!("Frame not decoded: {e}");
                }
                false
            }
        }
    }

    fn obey(&mut self, command: Command) {
        tracing::debug!(?command, "Command");
        match command {
            Command::ToggleFullScreen => self.tell_window(APP_FULL_SCREEN, 0),
            Command::Disconnect => {
                if let Some(d) = self.links.disconnector.get() {
                    d.disconnect_all();
                }
            }
            Command::ListCameras => camera::list(&self.links.stage),
            Command::OpenCamera(c) => {
                // A gain of its own, so an ending session cannot change the new one.
                self.camera_gain = Arc::new(Gain::new());
                self.camera_gain.set_muted(true);
                self.camera_picture = None;
                self.camera = None;
                self.camera = Some(camera::Session::open(&self.gpu, c, self.camera_gain.clone(), self.links.stage.clone()));
            }
            Command::CloseCamera => (self.camera, self.camera_picture) = (None, None),
        }
    }

    /// Brings controls and layout up to date. Returns whether the screen changes.
    fn arrange(&mut self) -> Result<bool> {
        let size = crate::window_size();
        let resized = size != self.size;
        if resized {
            self.painter.release_target();
            self.screen.resize(size)?;
            self.size = size;
        }
        let controls = self.state.controls();
        let changed = resized || controls != self.controls || self.layout.targets.is_empty();
        if changed {
            self.controls = controls;
            self.layout = Layout::new(&self.controls, &self.painter.measure(&self.controls)?, size, self.dpi());
        }
        let status = self.state.status();
        let new_status = status != self.stats.status;
        self.stats.status = status;
        let show = self.state.show();
        let new_show = self.stats.show.replace(show) != Some(show);
        Ok(resized || new_show || (new_status && show == Show::Standby) || (changed && self.state.controls_visible()))
    }

    fn dpi(&self) -> f32 {
        // SAFETY: the window lives as long as the program.
        unsafe { GetDpiForWindow(HWND(self.links.window as *mut _)) as f32 }
    }

    fn draw(&mut self, (hour, minute): (u16, u16), now: Instant) -> Result<()> {
        let picture = match self.state.show() {
            Show::AirPlay => self.mirror.as_ref(),
            Show::Usb => self.camera_picture.as_ref(),
            Show::Standby => None,
        };
        let time = format!("{hour:02}:{minute:02}");
        let status = self.stats.status.as_deref();
        let standby = picture.is_none().then_some(Standby { time: &time, status });
        let alpha = self.fade.value(now);
        let controls = (alpha > 0.0).then_some((&self.controls, &self.layout, alpha));
        let (size, dpi) = (self.size, self.dpi());
        let painter = &mut self.painter;
        self.screen.show(picture, |back| {
            // Nothing over a plain picture: the usual case costs nothing extra.
            if standby.is_none() && controls.is_none() {
                return Ok(());
            }
            painter.draw(back, size, dpi, standby.as_ref(), controls)
        })
    }

    /// Passes changes on to sound, pointer and power settings.
    fn follow_up(&mut self) {
        self.links.airplay.set_muted(self.state.airplay_muted);
        self.camera_gain.set_muted(self.state.camera_muted());
        let cursor = self.state.cursor_visible();
        if std::mem::replace(&mut self.cursor, cursor) != cursor {
            self.tell_window(APP_CURSOR, cursor as usize);
        }
        let awake = self.state.show() != Show::Standby;
        if std::mem::replace(&mut self.awake, awake) != awake {
            let flags = if awake { ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
            // SAFETY: no memory is involved. Always called from this thread.
            unsafe { SetThreadExecutionState(flags) };
        }
    }

    fn tell_window(&self, message: u32, value: usize) {
        // SAFETY: the window lives as long as the program.
        let _ = unsafe { PostMessageW(Some(HWND(self.links.window as *mut _)), message, WPARAM(value), LPARAM(0)) };
    }
}

fn local_time() -> (u16, u16) {
    // SAFETY: returns a plain value.
    let t = unsafe { GetLocalTime() };
    (t.wHour, t.wMinute)
}

fn until_next_minute() -> Duration {
    // SAFETY: returns a plain value.
    let t = unsafe { GetLocalTime() };
    // A little late rather than a little early.
    Duration::from_millis(60_020 - (t.wSecond.min(59) as u64 * 1000 + t.wMilliseconds as u64))
}

/// Opacity of the controls.
#[derive(Default)]
struct Fade {
    shown: bool,
    from: f32,
    since: Option<Instant>,
}

impl Fade {
    fn value(&self, now: Instant) -> f32 {
        let to = if self.shown { 1.0 } else { 0.0 };
        let Some(since) = self.since else { return to };
        let t = (now.saturating_duration_since(since).as_secs_f32() / FADE.as_secs_f32()).min(1.0);
        self.from + (to - self.from) * (1.0 - (1.0 - t).powi(3))
    }
    fn running(&self, _now: Instant) -> bool {
        self.since.is_some()
    }
    /// Returns whether another image is needed.
    fn turn(&mut self, show: bool, now: Instant) -> bool {
        if show != self.shown {
            self.from = self.value(now);
            self.shown = show;
            self.since = animations_wanted().then_some(now);
            return true;
        }
        let running = self.since.is_some();
        self.since.take_if(|s| now.saturating_duration_since(*s) >= FADE);
        running
    }
}

/// Windows' "Animation effects" setting.
fn animations_wanted() -> bool {
    let mut on = windows::core::BOOL(1);
    // SAFETY: writes one BOOL.
    let _ = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&raw mut on).cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0))
    };
    on.as_bool()
}

#[derive(Default)]
struct Stats {
    received: u32,
    shown: u32,
    failed: u32,
    busy: Duration,
    worst: Duration,
    since: Option<Instant>,
    /// What was last arranged, to notice changes.
    status: Option<String>,
    show: Option<Show>,
}

impl Stats {
    fn add(&mut self, frames: u32, shown: bool, took: Duration) {
        self.received += frames;
        self.shown += shown as u32;
        self.busy += took;
        self.worst = self.worst.max(took);
    }

    fn report(&mut self, show: Show, codec: Option<Codec>) {
        let since = *self.since.get_or_insert_with(Instant::now);
        let secs = since.elapsed().as_secs_f32();
        if secs < 5.0 {
            return;
        }
        tracing::info!(
            ?show,
            ?codec,
            fps = format_args!("{:.1}", self.shown as f32 / secs),
            received = self.received,
            failed = self.failed,
            mean_ms = format_args!("{:.2}", self.busy.as_secs_f32() * 1000.0 / self.received.max(1) as f32),
            worst_ms = format_args!("{:.2}", self.worst.as_secs_f32() * 1000.0),
            "Picture"
        );
        let (status, show) = (self.status.take(), self.show);
        *self = Self { since: Some(Instant::now()), status, show, ..Self::default() };
    }
}

fn decode(
    gpu: &Gpu,
    decoder: &mut Option<Decoder>,
    config: &mut Option<Vec<u8>>,
    packet: &VideoPacket,
) -> Result<Option<Picture>> {
    let parsed = match packet.kind {
        PacketKind::AvcC => Some((Codec::H264, nal::avcc_parameter_sets(&packet.payload))),
        PacketKind::HvcC => Some((Codec::H265, nal::hvcc_parameter_sets(&packet.payload))),
        _ => None,
    };
    if let Some((codec, sets)) = parsed {
        tracing::info!(?codec, bytes = packet.payload.len(), readable = sets.is_some(), "Picture format");
        if decoder.as_ref().is_none_or(|d| d.codec != codec) {
            *decoder = Some(Decoder::new(gpu, codec)?);
        }
        *config = sets;
        return Ok(None);
    }
    let Some(decoder) = decoder else { return Ok(None) };
    // Parameter sets go in front of the first frame that follows them.
    let head = config.take().unwrap_or_default();
    let ok = decoder.send(head.len() + packet.payload.len(), |out| {
        let (a, b) = out.split_at_mut(head.len());
        a.copy_from_slice(&head);
        b.copy_from_slice(&packet.payload);
        nal::lengths_to_start_codes(b)
    })?;
    if !ok {
        return Err(windows::core::Error::new(E_INVALIDARG, "damaged frame, or decrypted with the wrong key"));
    }
    let mut newest = None;
    while let Some(p) = decoder.receive()? {
        newest = Some(p);
    }
    Ok(newest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_fade_in_and_out_smoothly() {
        let t0 = Instant::now();
        let mut f = Fade { shown: true, from: 0.0, since: Some(t0) };
        assert_eq!(f.value(t0), 0.0);
        let half = f.value(t0 + FADE / 2);
        assert!(half > 0.5 && half < 1.0);
        assert!(f.turn(true, t0 + FADE), "the last image is still drawn");
        assert!(!f.turn(true, t0 + FADE));
        assert_eq!(f.value(t0 + FADE), 1.0);
    }

    #[test]
    fn the_minute_wait_is_short_enough() {
        assert!(until_next_minute() <= Duration::from_millis(60_020));
    }
}
