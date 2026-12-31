//! What is on screen and how it reacts. No Windows calls, so all of it can be tested.

use std::time::{Duration, Instant};

use crate::camera::Camera;
use crate::ui::{Controls, Layout, Menu, Sound, Target};

/// Controls disappear this long after the mouse last moved.
const CONTROLS_STAY: Duration = Duration::from_millis(2500);
const NOTICE_STAY: Duration = Duration::from_secs(10);
/// A device that says hello but never sends a picture or sound.
const CONNECTING_MAX: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    FullScreen,
    Mute,
    Escape,
    Next,
    Previous,
    Up,
    Down,
    Activate,
}

pub enum Event {
    /// Number of open AirPlay connections.
    Connections(usize),
    /// A device introduced itself, by name.
    Sender(String),
    MirrorEnded(u64),
    /// Music without a picture started or stopped.
    MusicOnly(bool),
    Cameras(Vec<Camera>),
    /// `None` when the camera has no sound.
    CameraSound { session: u64, muted: Option<bool> },
    CameraFailed { session: u64, message: String },
    /// Something that keeps AirPlay from working, or `None` once it is solved.
    Problem(Option<String>),
    Resized,
    FullScreen(bool),
    MouseMoved(f32, f32),
    MouseLeft,
    MouseDown(f32, f32),
    MouseUp(f32, f32),
    DoubleClick(f32, f32),
    Key(Key),
}

#[derive(Debug, PartialEq)]
pub enum Command {
    ToggleFullScreen,
    /// End the AirPlay session.
    Disconnect,
    ListCameras,
    OpenCamera(Camera),
    CloseCamera,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Show {
    Standby,
    AirPlay,
    Usb,
}

#[derive(Default)]
pub struct State {
    connections: usize,
    device: Option<String>,
    connecting_until: Option<Instant>,
    mirror_live: bool,
    music: bool,
    pub airplay_muted: bool,

    cameras: Vec<Camera>,
    /// The camera to show whenever AirPlay is not in the way.
    wanted: Option<Camera>,
    camera_live: bool,
    camera_sound: Option<bool>,

    problem: Option<String>,
    notice: Option<(String, Instant)>,
    full_screen: bool,

    controls_until: Option<Instant>,
    mouse: Option<(f32, f32)>,
    pressed: Option<Target>,
    hover: Option<Target>,
    focus: Option<Target>,
    menu_open: bool,
}

impl State {
    pub fn show(&self) -> Show {
        if self.mirror_live {
            Show::AirPlay
        } else if self.camera_live && self.wanted.is_some() {
            Show::Usb
        } else {
            Show::Standby
        }
    }

    pub fn camera_muted(&self) -> bool {
        self.camera_sound != Some(false)
    }

    pub fn status(&self) -> Option<String> {
        let device = self.device.as_deref().unwrap_or("Device");
        if self.connecting_until.is_some() {
            Some(format!("Connecting to {device}"))
        } else if let Some((text, _)) = &self.notice {
            Some(text.clone())
        } else if self.music {
            Some(format!("Playing sound from {device}"))
        } else if let Some(camera) = self.wanted.as_ref().filter(|_| !self.camera_live) {
            Some(format!("Opening {}", camera.name))
        } else {
            self.problem.clone()
        }
    }

    pub fn controls(&self) -> Controls {
        let airplay = self.mirror_live || (self.music && self.show() == Show::Standby);
        let sound = |muted| if muted { Sound::Muted } else { Sound::On };
        let device = || self.device.clone().unwrap_or_else(|| "Device".into());
        let (name, kind, sound) = match &self.wanted {
            _ if airplay => (device(), "AirPlay", Some(sound(self.airplay_muted))),
            Some(c) => (c.name.clone(), "USB", Some(self.camera_sound.map_or(Sound::Missing, sound))),
            None => ("Standby".into(), "", None),
        };
        Controls {
            name,
            kind,
            chooser: !airplay,
            sound,
            full_screen: self.full_screen,
            disconnect: airplay || self.wanted.is_some(),
            menu: (self.menu_open && !airplay).then(|| Menu {
                choices: self.cameras.iter().map(|c| c.name.clone()).chain(["Standby".into()]).collect(),
                chosen: self.chosen(),
            }),
            hover: self.hover,
            focus: self.focus,
        }
    }

    fn chosen(&self) -> usize {
        let find = |w: &Camera| self.cameras.iter().position(|c| c.link == w.link);
        self.wanted.as_ref().and_then(find).unwrap_or(self.cameras.len())
    }

    pub fn controls_visible(&self) -> bool {
        self.controls_until.is_some()
    }

    /// The pointer hides together with the controls, except on a windowed standby screen.
    pub fn cursor_visible(&self) -> bool {
        self.mouse.is_none() || self.controls_visible() || (self.show() == Show::Standby && !self.full_screen)
    }

    /// When `tick` has something to do next.
    pub fn deadline(&self) -> Option<Instant> {
        let notice = self.notice.as_ref().map(|n| n.1);
        [self.controls_until, notice, self.connecting_until].into_iter().flatten().min()
    }

    pub fn tick(&mut self, now: Instant) {
        let past = |t: &Option<Instant>| t.is_some_and(|t| t <= now);
        if past(&self.controls_until) {
            // They stay while in use.
            if self.menu_open || self.hover.is_some() || self.focus.is_some() {
                self.controls_until = Some(now + CONTROLS_STAY);
            } else {
                self.controls_until = None;
            }
        }
        if past(&self.connecting_until) {
            self.connecting_until = None;
        }
        self.notice.take_if(|n| n.1 <= now);
    }

    /// The first picture of an AirPlay session has been decoded.
    pub fn mirror_started(&mut self) -> Option<Command> {
        self.connecting_until = None;
        self.close_menu();
        let was_live = std::mem::replace(&mut self.mirror_live, true);
        // The camera rests meanwhile, and comes back afterwards.
        self.camera_live = false;
        (!was_live && self.wanted.is_some()).then_some(Command::CloseCamera)
    }

    pub fn camera_started(&mut self) {
        self.camera_live = true;
    }

    fn close_menu(&mut self) {
        self.menu_open = false;
        self.focus = None;
        self.hover = None;
        self.pressed = None;
    }

    /// `session` is the open camera session; events of older ones are ignored.
    pub fn handle(&mut self, event: Event, layout: &Layout, session: u64, now: Instant) -> Option<Command> {
        match event {
            Event::Connections(n) => {
                self.connections = n;
                if n == 0 {
                    self.connecting_until = None;
                }
            }
            Event::Sender(name) => {
                if self.device.replace(name) != self.device || !self.mirror_live {
                    self.airplay_muted = false;
                }
                if !self.mirror_live {
                    self.connecting_until = Some(now + CONNECTING_MAX);
                }
            }
            Event::MirrorEnded(_) => {
                if std::mem::take(&mut self.mirror_live) {
                    self.close_menu();
                    return self.wanted.clone().map(Command::OpenCamera);
                }
            }
            Event::MusicOnly(on) => {
                self.music = on;
                self.connecting_until = None;
            }
            Event::Cameras(list) => {
                self.cameras = list;
                if let Some(Target::Choice(_)) = self.focus {
                    self.focus = Some(Target::Choice(self.chosen()));
                }
                self.find_hover(layout);
            }
            Event::CameraSound { session: s, muted } if s == session => self.camera_sound = muted,
            Event::CameraFailed { session: s, message } if s == session && self.wanted.is_some() => {
                self.close_camera();
                self.notice = Some((message, now + NOTICE_STAY));
                return Some(Command::CloseCamera);
            }
            Event::CameraSound { .. } | Event::CameraFailed { .. } => {}
            Event::Problem(p) => self.problem = p,
            Event::Resized => self.find_hover(layout),
            Event::FullScreen(on) => self.full_screen = on,
            Event::MouseMoved(x, y) => {
                // Windows repeats this message without any movement.
                if self.mouse != Some((x, y)) {
                    self.mouse = Some((x, y));
                    self.focus = None;
                    self.wake_controls(now);
                    self.find_hover(layout);
                }
            }
            Event::MouseLeft => {
                self.mouse = None;
                self.hover = None;
            }
            Event::MouseDown(x, y) => {
                // A tap on a hidden control must only bring the controls up.
                if self.controls_visible() {
                    self.pressed = layout.hit(x, y);
                    if self.pressed.is_none() {
                        self.menu_open = false;
                    }
                }
                self.wake_controls(now);
            }
            Event::MouseUp(x, y) => {
                let pressed = self.pressed.take();
                if pressed.is_some() && pressed == layout.hit(x, y) {
                    return self.activate(pressed?);
                }
            }
            Event::DoubleClick(x, y) => {
                let target = layout.hit(x, y).filter(|_| self.controls_visible());
                if target.is_none() {
                    return Some(Command::ToggleFullScreen);
                }
                self.pressed = target;
            }
            Event::Key(key) => return self.key(key, layout, now),
        }
        None
    }

    fn wake_controls(&mut self, now: Instant) {
        self.controls_until = Some(now + CONTROLS_STAY);
    }

    fn find_hover(&mut self, layout: &Layout) {
        self.hover = self.mouse.and_then(|(x, y)| layout.hit(x, y));
    }

    fn key(&mut self, key: Key, layout: &Layout, now: Instant) -> Option<Command> {
        match key {
            Key::FullScreen => return Some(Command::ToggleFullScreen),
            Key::Mute => {
                self.wake_controls(now);
                return self.activate(Target::Volume);
            }
            Key::Escape if self.menu_open => {
                self.menu_open = false;
                self.focus = Some(Target::Source);
            }
            Key::Escape if self.focus.is_some() => self.focus = None,
            Key::Escape if self.full_screen => return Some(Command::ToggleFullScreen),
            Key::Escape => {}
            Key::Next | Key::Previous => {
                self.wake_controls(now);
                self.focus = layout.next(self.focus, key == Key::Previous);
            }
            Key::Up | Key::Down if self.menu_open => {
                let last = self.cameras.len();
                self.focus = Some(Target::Choice(match self.focus {
                    Some(Target::Choice(i)) if key == Key::Up => i.saturating_sub(1),
                    Some(Target::Choice(i)) => (i + 1).min(last),
                    _ => self.chosen(),
                }));
                self.wake_controls(now);
            }
            Key::Up | Key::Down => {}
            Key::Activate => {
                self.wake_controls(now);
                let focus = self.focus?;
                let command = self.activate(focus);
                if focus == Target::Source && self.menu_open {
                    self.focus = Some(Target::Choice(self.chosen()));
                }
                return command;
            }
        }
        None
    }

    fn activate(&mut self, target: Target) -> Option<Command> {
        let airplay = self.controls().kind == "AirPlay";
        match target {
            Target::Source => {
                self.menu_open = !self.menu_open;
                self.menu_open.then_some(Command::ListCameras)
            }
            Target::Volume if airplay => {
                self.airplay_muted = !self.airplay_muted;
                None
            }
            Target::Volume => {
                self.camera_sound = self.camera_sound.map(|muted| !muted);
                None
            }
            Target::FullScreen => Some(Command::ToggleFullScreen),
            Target::Disconnect if airplay => Some(Command::Disconnect),
            Target::Disconnect => {
                self.close_camera();
                Some(Command::CloseCamera)
            }
            Target::Choice(i) => {
                self.close_menu();
                self.notice = None;
                let chosen = self.cameras.get(i).cloned();
                if chosen.is_some() && chosen == self.wanted {
                    return None;
                }
                self.close_camera();
                self.wanted = chosen.clone();
                Some(chosen.map_or(Command::CloseCamera, Command::OpenCamera))
            }
            Target::Panel => None,
        }
    }

    fn close_camera(&mut self) {
        self.close_menu();
        self.wanted = None;
        self.camera_live = false;
        self.camera_sound = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Widths;

    fn camera(name: &str) -> Camera {
        Camera { name: name.into(), link: format!("link-{name}") }
    }

    struct Test {
        s: State,
        now: Instant,
    }

    impl Test {
        fn new() -> Self {
            let mut t = Self { s: State::default(), now: Instant::now() };
            t.send(Event::Cameras(vec![camera("Cam"), camera("Card")]));
            t
        }
        fn layout(&self) -> Layout {
            let c = self.s.controls();
            let choices = c.menu.as_ref().map_or(vec![], |m| vec![100.0; m.choices.len()]);
            Layout::new(&c, &Widths { name: 80.0, kind: 40.0, choices }, (1920, 1080), 96.0)
        }
        fn send(&mut self, e: Event) -> Option<Command> {
            self.s.handle(e, &self.layout(), 1, self.now)
        }
        fn click(&mut self, target: Target) -> Option<Command> {
            let a = self.layout().targets.iter().find(|(t, _)| *t == target).expect("target on screen").1;
            let (x, y) = (a.x + 5.0, a.y + 5.0);
            self.send(Event::MouseMoved(x, y));
            self.send(Event::MouseDown(x, y));
            self.send(Event::MouseUp(x, y))
        }
        fn pass(&mut self, d: Duration) {
            self.now += d;
            self.s.tick(self.now);
        }
    }

    #[test]
    fn a_device_connects_shows_and_leaves() {
        let mut t = Test::new();
        t.send(Event::Connections(1));
        t.send(Event::Sender("iPhone".into()));
        assert_eq!(t.s.status().unwrap(), "Connecting to iPhone");
        assert_eq!(t.s.mirror_started(), None);
        assert_eq!((t.s.show(), t.s.status()), (Show::AirPlay, None));
        t.send(Event::MouseMoved(1.0, 1.0));
        assert_eq!(t.click(Target::Volume), None);
        assert!(t.s.airplay_muted);
        assert_eq!(t.click(Target::Disconnect), Some(Command::Disconnect));
        t.send(Event::MirrorEnded(1));
        assert_eq!((t.s.show(), t.s.status()), (Show::Standby, None));
        // The next device starts with its sound on.
        t.send(Event::Sender("iPad".into()));
        assert!(!t.s.airplay_muted);
    }

    #[test]
    fn a_device_that_gives_up_stops_connecting() {
        let mut t = Test::new();
        t.send(Event::Sender("iPhone".into()));
        t.send(Event::Connections(0));
        assert_eq!(t.s.status(), None);
        t.send(Event::Sender("iPhone".into()));
        t.pass(CONNECTING_MAX);
        assert_eq!(t.s.status(), None);
    }

    #[test]
    fn airplay_takes_over_from_usb_and_gives_it_back() {
        let mut t = Test::new();
        t.send(Event::MouseMoved(1.0, 1.0));
        assert_eq!(t.click(Target::Source), Some(Command::ListCameras));
        assert_eq!(t.click(Target::Choice(1)), Some(Command::OpenCamera(camera("Card"))));
        assert_eq!(t.s.status().unwrap(), "Opening Card");
        t.s.camera_started();
        t.send(Event::CameraSound { session: 1, muted: Some(false) });
        assert_eq!(t.s.show(), Show::Usb);
        assert_eq!(t.s.controls().sound, Some(Sound::On));

        t.send(Event::Sender("iPhone".into()));
        assert_eq!(t.s.show(), Show::Usb, "the camera stays until there is a picture");
        assert_eq!(t.s.mirror_started(), Some(Command::CloseCamera));
        assert_eq!(t.s.controls().kind, "AirPlay");
        assert_eq!(t.send(Event::MirrorEnded(1)), Some(Command::OpenCamera(camera("Card"))));

        t.s.camera_started();
        assert_eq!(t.click(Target::Disconnect), Some(Command::CloseCamera));
        assert_eq!(t.s.show(), Show::Standby);
    }

    #[test]
    fn a_failing_camera_says_so_for_a_while() {
        let mut t = Test::new();
        t.send(Event::MouseMoved(1.0, 1.0));
        t.click(Target::Source);
        t.click(Target::Choice(0));
        let failed = |session| Event::CameraFailed { session, message: "Cam was unplugged".into() };
        assert_eq!(t.send(failed(0)), None, "an older session");
        assert_eq!(t.send(failed(1)), Some(Command::CloseCamera));
        assert_eq!(t.s.status().unwrap(), "Cam was unplugged");
        t.pass(NOTICE_STAY);
        assert_eq!(t.s.status(), None);
    }

    #[test]
    fn controls_come_and_go_with_the_mouse() {
        let mut t = Test::new();
        assert!(!t.s.controls_visible());
        // A tap on a hidden button only shows the controls.
        let a = t.layout().targets.iter().find(|x| x.0 == Target::FullScreen).unwrap().1;
        t.send(Event::MouseDown(a.x + 1.0, a.y + 1.0));
        assert_eq!(t.send(Event::MouseUp(a.x + 1.0, a.y + 1.0)), None);
        assert!(t.s.controls_visible());
        t.pass(CONTROLS_STAY);
        assert!(!t.s.controls_visible());

        t.send(Event::MouseMoved(3.0, 3.0));
        t.pass(CONTROLS_STAY);
        t.send(Event::MouseMoved(3.0, 3.0));
        assert!(!t.s.controls_visible(), "a repeated position is not movement");
        // Resting on the bar keeps it.
        t.send(Event::MouseMoved(a.x + 1.0, a.y + 1.0));
        t.pass(CONTROLS_STAY);
        assert!(t.s.controls_visible());
        assert_eq!(t.send(Event::DoubleClick(3.0, 3.0)), Some(Command::ToggleFullScreen));
        assert_eq!(t.send(Event::DoubleClick(a.x + 1.0, a.y + 1.0)), None);
    }

    #[test]
    fn the_keyboard_reaches_everything() {
        let mut t = Test::new();
        t.send(Event::Key(Key::Next));
        assert_eq!(t.s.controls().focus, Some(Target::Source));
        assert_eq!(t.send(Event::Key(Key::Activate)), Some(Command::ListCameras));
        assert_eq!(t.s.controls().focus, Some(Target::Choice(2)));
        t.send(Event::Key(Key::Up));
        assert_eq!(t.send(Event::Key(Key::Activate)), Some(Command::OpenCamera(camera("Card"))));
        t.send(Event::Key(Key::Next));
        t.send(Event::Key(Key::Activate));
        t.send(Event::Key(Key::Escape));
        assert_eq!(t.s.controls().menu, None);
        t.send(Event::Key(Key::Escape));
        t.send(Event::FullScreen(true));
        assert_eq!(t.send(Event::Key(Key::Escape)), Some(Command::ToggleFullScreen));
    }

    #[test]
    fn music_without_a_picture_can_be_muted_and_stopped() {
        let mut t = Test::new();
        t.send(Event::Sender("iPhone".into()));
        t.send(Event::MusicOnly(true));
        assert_eq!(t.s.status().unwrap(), "Playing sound from iPhone");
        t.send(Event::MouseMoved(1.0, 1.0));
        assert_eq!(t.click(Target::Disconnect), Some(Command::Disconnect));
    }
}
