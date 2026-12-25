# Lazy Media Tools

A Linux desktop toolbox for everyday media jobs — compress images and videos to a target file size, convert formats, and make small edits in a minimal video editor. Everything is handled by the `ffmpeg` installation already on your machine: nothing is uploaded and no codec packs are bundled.

Built with **Rust** and **egui/eframe** (OpenGL via `glow`, X11 + Wayland) and packaged as an **AppImage**.

> **Status:** early scaffold. The app shell, section navigation, ffmpeg/ffprobe detection and AppImage build pipeline are in place. The tool pages are placeholders until their exact features are specified.

## Planned tools

| Section | Planned tools |
| --- | --- |
| **Image** | Compress to a target size (for example 25 MB down to 10 MB), convert & resize, batch jobs |
| **Video** | Compress to a target size, convert format/codec, quick trims and frame grabs |
| **Editor** | Minimal clip timeline, trim & reorder, single-pass export |

## Requirements

- **Runtime:** `ffmpeg` and `ffprobe` on `PATH`, plus a normal desktop Linux graphics stack (OpenGL/EGL, X11 or Wayland).
- **Build:** Rust stable (pinned in `rust-toolchain.toml`; install via [rustup](https://rustup.rs)), a C linker and the usual X11/Wayland/OpenGL development packages (`pkg-config`, `libx11`, `libxcursor`, `libxi`, `libxrandr`, `libxkbcommon`, `wayland`, Mesa). On Arch/CachyOS: `sudo pacman -S --needed base-devel pkgconf libx11 libxcursor libxi libxrandr libxkbcommon wayland mesa`.

## Development

```bash
cargo run            # launch the app
cargo test           # run unit tests
cargo clippy         # lints
cargo fmt            # format
```

## Building the AppImage

```bash
./scripts/build-appimage.sh
```

The script builds the release binary and writes `dist/LazyMediaTools-<version>-x86_64.AppImage`. On the first run it downloads `appimagetool` into `${XDG_CACHE_HOME:-$HOME/.cache}/lazymediatools`.

Notes:

- The AppImage does **not** bundle ffmpeg — using the device's own ffmpeg installation is a core design choice.
- Systems without FUSE 2 can still run it with `./LazyMediaTools-*.AppImage --appimage-extract-and-run`.

## Project layout

```text
src/
  main.rs              window setup (title, icon, app ID) and entry point
  app.rs               egui UI: sidebar, Home, runtime check, placeholder pages
  ffmpeg.rs            locates ffmpeg/ffprobe and reads their versions
  tools/               section metadata and planned feature lists
assets/
  lazymediatools.svg   icon source
  lazymediatools.png   256×256 icon used for the window and AppImage
  linux/               .desktop entry and AppStream metainfo
scripts/
  build-appimage.sh    release build + AppImage packaging
```

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
