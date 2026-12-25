# Lazy Media Tools

A local-first Linux desktop toolbox for everyday image and video jobs, built with **Rust** and **egui/eframe** and shipped as an **AppImage**.

**[Download the latest release](https://github.com/Asad-Naseer/lazymediatools/releases)** — grab the Linux x86_64 AppImage from the releases page.

Everything runs on your machine using your existing `ffmpeg`/`ffprobe` installation. Nothing is uploaded and no codecs are bundled.

## Features

- **Image:** compress to a target file size, resize, and convert formats.
- **Video:** compress to a target file size, resize, and convert formats.
- **Editor:** trim, split, reorder, and duplicate clips; adjust speed; add black-box and text overlays; scrub and preview with audio; export in a single pass.
- **Updates:** checks GitHub Releases on launch; the `check for updates` button next to the version downloads, verifies, installs, and restarts into a newer AppImage. Offline checks show a red `offline` indicator for 5 seconds.

## Requirements

- `ffmpeg` and `ffprobe` on `PATH` (`sudo pacman -S ffmpeg` on Arch/CachyOS, `sudo apt install ffmpeg` on Debian/Ubuntu).
- A Linux desktop with OpenGL and X11 or Wayland.
- `kdialog` or `zenity` for file dialogs, and `pw-play`, `paplay`, or `aplay` for editor playback audio.
- `curl` or `wget` for in-app updates.

## Run the AppImage

```bash
chmod +x LazyMediaTools-<version>-x86_64.AppImage
./LazyMediaTools-<version>-x86_64.AppImage
```

Without FUSE 2, run it with `--appimage-extract-and-run`.

## Build from source

Rust stable is required (install via [rustup](https://rustup.rs)). On Arch/CachyOS, install build dependencies with:

```bash
sudo pacman -S --needed base-devel pkgconf libx11 libxcursor libxi libxrandr libxkbcommon wayland mesa
```

```bash
cargo run                      # launch in development
cargo test                     # run tests
cargo clippy --all-targets -- -D warnings
cargo fmt --check
./scripts/build-appimage.sh    # writes dist/LazyMediaTools-<version>-x86_64.AppImage
```

## Notes

- The AppImage does **not** bundle ffmpeg; using the system installation is intentional.
- Linux x86_64 AppImage is the only release format.
- Source layout: `src/app.rs` (UI), `src/image.rs`, `src/video.rs`, `src/editor.rs` (pipelines), `src/ffmpeg.rs` (tool detection), `src/update.rs` (in-app updater).

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
