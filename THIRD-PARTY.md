# Third-party parts

| Part | Licence | Notes |
|---|---|---|
| [shairplay](https://crates.io/crates/shairplay) 0.13.0 | LGPL-3.0-or-later; `src/raop/config.rs` is GPL-3.0-only | In `vendor/shairplay`, changed; the changes are listed in `docs/design.md`. The origin of its FairPlay code is unclear |
| [FFmpeg](https://ffmpeg.org) n8.1.4-54-gc9f829d653 | LGPL-3.0 | Unmodified shared libraries, [BtbN build](https://github.com/BtbN/FFmpeg-Builds). Source: <https://github.com/FFmpeg/FFmpeg/tree/c9f829d653> |
| [Geist](https://github.com/vercel/geist-font) font | SIL Open Font License 1.1 (`Geist-OFL.txt`) | Built into the program |
| [Lucide](https://lucide.dev) icons | ISC (`Lucide-ISC.txt`) | Built into the program |
| Rust libraries | See `Cargo.lock` | Mostly MIT or Apache-2.0 |

AirPlay, iPhone and iPad are trademarks of Apple Inc. This project is not connected with Apple.
