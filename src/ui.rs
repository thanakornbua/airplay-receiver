//! What the interface shows, where everything sits, and what a click lands on.
//! Sizes are those of the owner's Figma frames (1920 x 1080), times a scale.

/// A rectangle in window pixels.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Area {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Source,
    Volume,
    FullScreen,
    Disconnect,
    Choice(usize),
    /// Panel background: swallows clicks.
    Panel,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sound {
    On,
    Muted,
    /// The source has no sound at all.
    Missing,
}

/// The control bar at the bottom.
#[derive(Clone, PartialEq, Debug)]
pub struct Controls {
    pub name: String,
    /// "AirPlay", "USB", or empty.
    pub kind: &'static str,
    /// Whether the name opens the list of sources.
    pub chooser: bool,
    pub sound: Option<Sound>,
    pub full_screen: bool,
    pub disconnect: bool,
    pub menu: Option<Menu>,
    pub hover: Option<Target>,
    /// Keyboard position.
    pub focus: Option<Target>,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Menu {
    pub choices: Vec<String>,
    pub chosen: usize,
}

/// Scale of the clock, which grows and shrinks with the window.
pub fn scale(size: (u32, u32)) -> f32 {
    (size.0 as f32 / 1920.0).min(size.1 as f32 / 1080.0)
}

/// Scale of text and controls: never too small to read or hit.
pub fn control_scale(size: (u32, u32), dpi: f32) -> f32 {
    scale(size).max(0.6 * dpi / 96.0)
}

const BAR_HEIGHT: f32 = 80.0;
const BAR_BOTTOM: f32 = 48.0;
const BUTTON: f32 = 56.0;
const GAP: f32 = 12.0;
const ROW: f32 = 54.0;
const MENU_PAD: f32 = 8.0;
const MENU_GAP: f32 = 4.0;
const MENU_WIDTH: f32 = 436.0;
/// Longer source names are cut with an ellipsis.
pub const NAME_MAX: f32 = 480.0;

/// Unscaled text widths, measured by the painter.
#[derive(Default)]
pub struct Widths {
    pub name: f32,
    pub kind: f32,
    pub choices: Vec<f32>,
}

#[derive(Default, Debug)]
pub struct Layout {
    pub scale: f32,
    pub bar: Area,
    pub name: Area,
    pub kind: Area,
    pub chevron: Area,
    pub menu: Option<Area>,
    /// Everything that can be pressed, in keyboard order.
    pub targets: Vec<(Target, Area)>,
}

impl Layout {
    pub fn new(c: &Controls, widths: &Widths, size: (u32, u32), dpi: f32) -> Self {
        let source_width = widths.name.min(NAME_MAX)
            + if c.kind.is_empty() { 0.0 } else { GAP + widths.kind }
            + if c.chooser { GAP + 24.0 } else { 0.0 };
        let buttons: Vec<Target> = [
            c.sound.map(|_| Target::Volume),
            Some(Target::FullScreen),
            c.disconnect.then_some(Target::Disconnect),
        ]
        .into_iter()
        .flatten()
        .collect();
        let buttons_width = buttons.len() as f32 * (BUTTON + GAP);
        let width = 24.0 + source_width + 24.0 + buttons_width + 12.0;
        let (w, h) = (size.0 as f32, size.1 as f32);
        // A long name must not push the bar out of a narrow window.
        let s = control_scale(size, dpi).min(w / (width + 32.0));

        // Whole pixels keep the panel edges sharp.
        let left = ((w - width * s) / 2.0).round();
        let top = (h - (BAR_BOTTOM + BAR_HEIGHT) * s).round();
        let at = |x: f32, y: f32, w: f32, h: f32| Area { x: left + x * s, y: top + y * s, w: w * s, h: h * s };
        let bar = at(0.0, 0.0, width, BAR_HEIGHT);
        let mut x = 24.0;
        let name = at(x, 24.5, widths.name.min(NAME_MAX), 31.0);
        x += widths.name.min(NAME_MAX) + GAP;
        let kind = at(x, 24.5, widths.kind, 31.0);
        if !c.kind.is_empty() {
            x += widths.kind + GAP;
        }
        let chevron = at(x, 28.0, 24.0, 24.0);

        let mut targets = Vec::new();
        let mut menu = None;
        if let Some(m) = &c.menu {
            let rows = m.choices.len() as f32;
            let widest = widths.choices.iter().copied().fold(0.0, f32::max).min(NAME_MAX);
            let mw = MENU_WIDTH.max(widest + 2.0 * (MENU_PAD + 16.0) + GAP + 24.0);
            let mh = 2.0 * MENU_PAD + rows * ROW + (rows - 1.0).max(0.0) * MENU_GAP;
            let my = -16.0 - mh;
            menu = Some(at(0.0, my, mw, mh));
            for i in 0..m.choices.len() {
                let y = my + MENU_PAD + i as f32 * (ROW + MENU_GAP);
                targets.push((Target::Choice(i), at(MENU_PAD, y, mw - 2.0 * MENU_PAD, ROW)));
            }
        }
        if c.chooser {
            targets.push((Target::Source, at(12.0, 12.0, source_width + 24.0, BUTTON)));
        }
        let mut x = 24.0 + source_width + 24.0 + GAP;
        for b in buttons {
            targets.push((b, at(x, 12.0, BUTTON, BUTTON)));
            x += BUTTON + GAP;
        }
        Self { scale: s, bar, name, kind, chevron, menu, targets }
    }

    pub fn hit(&self, x: f32, y: f32) -> Option<Target> {
        let panel = || self.bar.contains(x, y) || self.menu.is_some_and(|m| m.contains(x, y));
        self.targets
            .iter()
            .find(|(_, a)| a.contains(x, y))
            .map(|(t, _)| *t)
            .or_else(|| panel().then_some(Target::Panel))
    }

    /// The target after `from` in keyboard order, or before it when `back`.
    pub fn next(&self, from: Option<Target>, back: bool) -> Option<Target> {
        let n = self.targets.len();
        if n == 0 {
            return None;
        }
        let i = match from.and_then(|f| self.targets.iter().position(|(t, _)| *t == f)) {
            Some(i) if back => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
            None if back => n - 1,
            None => 0,
        };
        Some(self.targets[i].0)
    }
}

/// "iPhone18,3" becomes "iPhone".
pub fn device_name(model: &str) -> String {
    let kind: String = model.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    match kind.as_str() {
        "iPhone" | "iPad" | "iPod" => kind,
        k if k.contains("Mac") => "Mac".into(),
        k if k.starts_with("AppleTV") => "Apple TV".into(),
        k if k.starts_with("RealityDevice") => "Vision Pro".into(),
        _ => "Device".into(),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn airplay() -> Controls {
        Controls {
            name: "iPhone".into(),
            kind: "AirPlay",
            chooser: false,
            sound: Some(Sound::On),
            full_screen: false,
            disconnect: true,
            menu: None,
            hover: None,
            focus: None,
        }
    }

    pub fn usb() -> Controls {
        Controls {
            name: "HD Webcam".into(),
            kind: "USB",
            chooser: true,
            menu: Some(Menu {
                choices: vec!["HD Webcam".into(), "Sony Camera (Imaging Edge)".into(), "Standby".into()],
                chosen: 0,
            }),
            ..airplay()
        }
    }

    const FULL_HD: (u32, u32) = (1920, 1080);

    #[test]
    fn matches_the_figma_frames() {
        let l = Layout::new(&airplay(), &Widths { name: 77.0, kind: 78.0, choices: vec![] }, FULL_HD, 96.0);
        assert_eq!((l.bar.w, l.bar.h, l.bar.y), (431.0, 80.0, 952.0));
        let at = |t| l.targets.iter().find(|(x, _)| *x == t).unwrap().1;
        assert_eq!(at(Target::Volume).x - l.bar.x, 971.5 - 744.5);
        assert_eq!(at(Target::Disconnect).x - l.bar.x, 1107.5 - 744.5);

        let widths = Widths { name: 138.0, kind: 48.0, choices: vec![136.0, 316.0, 92.0] };
        let l = Layout::new(&usb(), &widths, FULL_HD, 96.0);
        assert_eq!(l.bar, Area { x: 711.0, y: 952.0, w: 498.0, h: 80.0 });
        assert_eq!(l.menu, Some(Area { x: 711.0, y: 750.0, w: 436.0, h: 186.0 }));
        assert_eq!(l.chevron, Area { x: 945.0, y: 980.0, w: 24.0, h: 24.0 });
        assert_eq!(l.targets[2], (Target::Choice(2), Area { x: 719.0, y: 874.0, w: 420.0, h: 54.0 }));
    }

    #[test]
    fn stays_inside_a_small_window_with_a_long_name() {
        let widths = Widths { name: 5000.0, kind: 48.0, choices: vec![5000.0] };
        for size in [(480, 300), (720, 405), (400, 900)] {
            let l = Layout::new(&usb(), &widths, size, 96.0);
            assert!(l.bar.x >= 0.0 && l.bar.x + l.bar.w <= size.0 as f32, "{size:?} {l:?}");
        }
    }

    #[test]
    fn clicks_and_keys_find_their_target() {
        let widths = Widths { name: 138.0, kind: 48.0, choices: vec![136.0, 316.0, 92.0] };
        let l = Layout::new(&usb(), &widths, FULL_HD, 96.0);
        assert_eq!(l.hit(1100.0, 990.0), Some(Target::FullScreen));
        assert_eq!(l.hit(800.0, 990.0), Some(Target::Source));
        assert_eq!(l.hit(800.0, 840.0), Some(Target::Choice(1)));
        assert_eq!(l.hit(712.0, 953.0), Some(Target::Panel));
        assert_eq!(l.hit(100.0, 100.0), None);
        assert_eq!(l.next(None, false), Some(Target::Choice(0)));
        assert_eq!(l.next(Some(Target::Disconnect), false), Some(Target::Choice(0)));
        assert_eq!(l.next(Some(Target::Choice(0)), true), Some(Target::Disconnect));
    }

    #[test]
    fn names_devices_by_kind() {
        assert_eq!(device_name("iPhone18,3"), "iPhone");
        assert_eq!(device_name("iPad13,16"), "iPad");
        assert_eq!(device_name("MacBookPro18,1"), "Mac");
        assert_eq!(device_name("Mac14,2"), "Mac");
        assert_eq!(device_name(""), "Device");
    }
}
