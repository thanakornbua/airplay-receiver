# AirPlay receiver: agreed design

## What it is

A small Windows app that shows an iPhone, iPad or Mac screen sent over Wi-Fi with AirPlay, and
shows any webcam or HDMI capture card plugged in over USB. One source at a time, with sound, in a
window or full screen.

## Goals

- Low delay and low load: the graphics card decodes and draws, and late frames are dropped so delay
  cannot build up.
- A calm standby screen: gray with a clock, and a status line only when there is something to say.
  No branding (owner's decision, 2026-12-31; the Figma file still shows the wordmark).
- The interface follows the owner's edited Figma file, using the tcas design system:
  <https://www.figma.com/design/b0pIRXx86rEzlwgUYtZGH2>

## Not goals

- AirPlay over a USB cable. An iPhone on a cable does not appear as a webcam; it needs an HDMI
  adapter and a capture card.
- Protected video (Netflix, Apple TV+ and similar). Apple does not send it to receivers like this.
- Several devices at once.

## How it behaves

1. Standby until something connects.
2. A device that connects over AirPlay takes over the screen.
3. When it disconnects, the app returns to the USB view if one was open, otherwise to standby.

## Approaches considered

| | Approach | Trade-off |
|---|---|---|
| **A (chosen)** | Rust library `shairplay`, patched here | All Rust, small, no Visual Studio needed. Young library |
| B (fallback) | Rust app around UxPlay's C code | Better proven with iPhones. Harder to build on Windows |

If picture and sound do not both work with the owner's iPhone under A, the project moves to B.

## Parts

| Part | File |
|---|---|
| Window, input, AirPlay handlers | `src/main.rs` |
| What to show and when (no Windows calls) | `src/state.rs` |
| Picture thread, statistics | `src/stage.rs` |
| Layout of the controls and menu | `src/ui.rs` |
| Drawing the interface (Direct2D) | `src/paint.rs` |
| Media Foundation decoding, Direct3D 11 drawing | `src/video.rs` |
| USB cameras and their sound | `src/camera.rs` |
| Checking whether the firewall blocks the app | `src/firewall.rs` |
| AAC-ELD decoding (FFmpeg), WASAPI output | `src/audio.rs` |
| Stream format conversion | `src/nal.rs` |
| Stable receiver identity | `src/identity.rs` |
| Playing a recorded stream for checks | `src/replay.rs` |
| AirPlay protocol | `vendor/shairplay/` |

Changes made to `shairplay` 0.13.0: it had no mirroring sound, so `src/raop/mirror_audio.rs` was
added; ending one stream no longer closes the whole connection; the timing task survives Windows
connection-reset errors; the app is told the sender's model (`on_sender`) and can end a connection
(`Disconnector`).

## Building and installing

See the README. The installer puts the app in Program Files with its FFmpeg libraries in `ffmpeg\`,
adds a Start menu shortcut and one firewall rule (private networks, local subnet only). The log and
identity live in `%LOCALAPPDATA%\AirPlayReceiver`.

Do not run the app from a folder with a Low integrity label (some sandbox tools set one): Windows
gives programs there reduced rights and refuses the camera with "Access is denied".

## Licence

`shairplay` declares LGPL-3.0-or-later, but `vendor/shairplay/src/raop/config.rs` is marked
GPL-3.0-only. Treat the whole app as GPL-3.0 if it is ever given to others. The origin of its
FairPlay code is also unclear. Personal use is not affected.
