# AGENTS.md

Guidance for coding agents working in this repository.

## Project

Lazy Media Tools — a Linux-native desktop toolbox (Rust, edition 2024, egui/eframe 0.38) for image and video jobs. It shells out to the device's own `ffmpeg`/`ffprobe` and ships as an AppImage. App ID, desktop file, and icon share the name `dev.asadn.LazyMediaTools`. Repo: `Asad-Naseer/lazymediatools`, branch `main`.

Status: v1.0.1 (unreleased) — Image page (target-size compression, resize, format conversion), Video page (target-size compression, resize, format conversion) and Editor page (clip timeline with trim/split/reorder, speed, black-box and text overlays, scrubbing/playback preview with rendered smooth-motion cache, undo, single-pass export) and in-app GitHub Releases updater work.

## Be succinct

- Answer first, then only the detail needed to act.
- No preamble, no recap of the request, no filler or sign-offs.
- When reporting work: what changed, where, and how it was verified. Don't narrate the steps.
- Prefer short bullets over paragraphs. Use a table only when comparing options.
- In code, comment only non-obvious "why", never restate what the code does.
- Don't write docs, README sections, or summaries unless asked.

## Commands

`cargo` lives in `~/.cargo/bin` (rustup stable, Rust 1.95+).

| Task | Command |
| --- | --- |
| Run | `cargo run` |
| Dev loop | `./scripts/dev.sh` (rebuilds + relaunches on save) |
| Test | `cargo test` |
| Lint | `cargo clippy --all-targets -- -D warnings` |
| Format | `cargo fmt` / `cargo fmt --check` |
| Build AppImage | `./scripts/build-appimage.sh` → `dist/LazyMediaTools-<version>-x86_64.AppImage` |
| Validate packaging | `desktop-file-validate assets/linux/dev.asadn.LazyMediaTools.desktop` and `appstreamcli validate --no-net assets/linux/dev.asadn.LazyMediaTools.metainfo.xml` |

Launching the app opens a real window on the user's desktop; keep smoke tests brief and kill the process afterwards.

**Dev loop:** start `./scripts/dev.sh` in a visible terminal window (e.g. `kitty --title "lazymediatools dev" ...`) so the user can stop it with Ctrl+C — never detach/background it.

## Layout

- `src/main.rs` — window setup (app ID, icon, size) and `eframe::run_native`.
- `src/app.rs` — all UI: sidebar, Home, runtime check, tool pages, theme helpers, tests.
- `src/ffmpeg.rs` — PATH lookup and version probing for `ffmpeg`/`ffprobe`; unit-tested.
- `src/update.rs` — GitHub Releases update checks, download, checksum verification and AppImage replacement; unit-tested.
- `src/image.rs` — image probing and ffmpeg export pipeline (target-size compression, resizing, conversion); unit-tested.
- `src/video.rs` — video probing and ffmpeg export pipeline (2-pass target-size encoding, height presets, MP4/MKV H.264/AAC conversion); unit-tested.
- `src/editor.rs` — timeline model, preview frame decoding and single-pass ffmpeg timeline export (trims, audio levels/fades, drawbox/drawtext overlays); unit-tested.
- `src/tools/{mod,image,video,editor}.rs` — `Section` enum and static section metadata (`ToolPage`).
- `assets/` — icon SVG/PNG, `.desktop` entry, AppStream metainfo.
- `scripts/build-appimage.sh` — release build, AppDir staging, appimagetool (cached in `~/.cache/lazymediatools`).
- `scripts/dev.sh` — incremental rebuild + relaunch watcher for UI iteration.

## Conventions and gotchas

- **egui 0.38 API:** panels and `CentralPanel` are shown on the `Ui` passed to `App::ui`. Don't copy older examples that pass `&Context`; `Context::run` is now `run_ui`.
- **Emoji glyphs:** `egui` is a direct dependency only to enable `monochrome_emoji_fonts`. Add every new UI glyph to `ui_symbols_are_covered_by_the_default_fonts` in `src/app.rs`; the bundled fonts lack many symbols (for example `→`).
- **Theming:** custom colors come from helper functions taking `dark: bool` in `src/app.rs`. Use them so System, Dark, and Light modes stay legible, and check both themes when changing the UI.
- **ffmpeg:** always call the user's `ffmpeg`/`ffprobe` as subprocesses found on `PATH`. Never bundle, link, or vendor codecs. When they are missing, surface `INSTALL_HINT` from `src/ffmpeg.rs`.
- **Dependencies:** keep `Cargo.toml` minimal; the toolchain warns on unused deps. Commit `Cargo.lock`. Ask before adding a crate.
- **Identity:** `APP_ID` (`dev.asadn.LazyMediaTools`), binary `lazymediatools`, and version stay in sync across `Cargo.toml`, the `.desktop` file, the metainfo `<releases>`, and the AppImage.
- **Packaging:** the binary relies on system glibc, OpenGL, X11/Wayland, and ffmpeg; don't bundle them. `APPIMAGE_EXTRACT_AND_RUN=1` lets appimagetool run without FUSE.
- **Git:** concise Conventional Commits (`feat:`, `fix:`, `chore:`, `docs:`). Only commit or push when asked or when a task explicitly includes it; never force-push.

## Definition of done

1. `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` pass.
2. Rebuild the AppImage (`./scripts/build-appimage.sh`) when UI, dependencies, version, or packaging files change; validate desktop/metainfo when touched.
3. Report what changed and how it was verified — briefly.
