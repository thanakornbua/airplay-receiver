# AirPlay receiver for Windows

Shows an iPhone or iPad screen over Wi-Fi with AirPlay, with sound, and any webcam or HDMI capture
card plugged in over USB. Written in Rust; the graphics card does the decoding and drawing.

## Install

1. Download the `.msi` from the latest release and open it. Windows asks for administrator approval.
   The installer is not signed, so Windows may warn first: choose **More info**, then **Run anyway**.
2. The app opens when the installer finishes, and is in the Start menu as **AirPlay Receiver**.
3. On the iPhone or iPad, open Control Centre, tap **Screen Mirroring** and choose this PC's name.
   Both must be on the same network, and Windows must have that network set to **Private**.

## Use

| To | Do this |
|---|---|
| Choose a USB camera | Move the mouse, then click **Standby** |
| Full screen | F11 or double-click; Esc leaves |
| Mute | M, or the speaker button |
| Disconnect | The X button |

AirPlay takes over the screen when a device connects. Afterwards the app returns to the USB camera or
the clock. USB microphones start muted so they do not howl through the speakers.

**Limits:** one device at a time. Protected video (Netflix, Apple TV+) is not sent by Apple. An iPhone
on a USB cable does not appear as a camera; that needs an HDMI adapter and a capture card.

**If something fails**, the log is `%LOCALAPPDATA%\AirPlayReceiver\airplay-receiver.log`.

## Build

Needs the Rust toolchain named in `rust-toolchain.toml`; Visual Studio is not needed. Copy the DLLs
from `ffmpeg-dlls.zip` in the release into `vendor/ffmpeg/`. They come from the BtbN FFmpeg build
`ffmpeg-n8.1.4-54-gc9f829d653-win64-lgpl-shared-8.1`.

```powershell
cargo test --release --workspace
powershell -ExecutionPolicy Bypass -File packaging\build-msi.ps1
```

The second command builds the app and writes the installer to `target\`. `docs/design.md` explains the
design and the changes made to the vendored AirPlay library.

## Licence

GPL-3.0; see `LICENSE` and `THIRD-PARTY.md`.
