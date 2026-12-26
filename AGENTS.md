# AGENTS.md

Guidance for coding agents working in this repository.

## Project

Lazy Media Tools — a Linux-native desktop toolbox (Rust, edition 2024, egui/eframe 0.38) for image and video jobs. It shells out to the device's own `ffmpeg`/`ffprobe` and ships as an AppImage. App ID, desktop file, and icon share the name `dev.asadn.LazyMediaTools`. Repo: `Asad-Naseer/lazymediatools`, branch `main`.

Status: v1.0.2 released — Image page (target-size compression, resize, format conversion), Video page (target-size compression, resize, format conversion), Editor page (timeline with trim/split/reorder/duplicate, speed, box and text overlays, scrubbing/playback preview with rendered smooth-motion cache, undo, single-pass export), theme (System/Dark/Light), and in-app GitHub Releases updater work.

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
| Smoke-test AppImage | `APPIMAGE_EXTRACT_AND_RUN=1 timeout 3s dist/LazyMediaTools-<version>-x86_64.AppImage` (exit 124 on timeout is expected) |

Launching the app opens a real window on the user's desktop; keep smoke tests brief and kill the process afterwards.

**Dev loop:** start `./scripts/dev.sh` in a visible terminal window (e.g. `kitty --title "lazymediatools dev" ...`) so the user can stop it with Ctrl+C — never detach/background it.

**Tests:** `cargo test` includes ffmpeg-backed pipeline tests, font glyph coverage checks, and updater tests against local mock release feeds/servers (no GitHub access needed).

## Layout

- `src/main.rs` — window setup (app ID, icon, size), Wayland/X11 file-drag workaround, `eframe::run_native`.
- `src/app.rs` — all UI: sidebar, Home, runtime check, tool pages, theme helpers, button helpers, preview/overlay interaction, tests.
- `src/tools/{mod,image,video,editor}.rs` — `Section` enum, `APP_NAME`/`APP_ID`/`APP_VERSION` constants, and static section metadata (`ToolPage`).
- `src/ffmpeg.rs` — PATH lookup and version probing for `ffmpeg`/`ffprobe`, `INSTALL_HINT`; unit-tested.
- `src/update.rs` — GitHub Releases update checks, download, size/SHA-256 verification, AppImage replacement, relaunch; unit-tested.
- `src/image.rs` — image probing and ffmpeg export pipeline (target-size compression, resizing, conversion); unit-tested.
- `src/video.rs` — video probing and ffmpeg export pipeline (2-pass target-size encoding, height presets, MP4/MKV H.264/AAC conversion); unit-tested.
- `src/editor.rs` — timeline model, preview frame decoding, smooth-motion render cache, playback, and single-pass ffmpeg timeline export (trims, audio levels/fades, speed, drawbox/drawtext overlays); unit-tested.
- `assets/lazymediatools.{svg,png}` — icon source and 256x256 PNG used by the window and AppImage.
- `assets/linux/` — `.desktop` entry and AppStream metainfo.
- `scripts/build-appimage.sh` — release build, AppDir staging, appimagetool (cached in `~/.cache/lazymediatools`); writes atomically beside the destination so a running AppImage does not block rebuilds.
- `scripts/dev.sh` — incremental rebuild + relaunch watcher for UI iteration.
- `dist/` — gitignored AppImage output directory.

## UI style

- Sharp corners (`CornerRadius::ZERO`), terminal/monospace look (Hack first, fallback fonts), lowercase button labels, ASCII tags (`// preview`, `[box]`, `[text]`).
- Dark mode is near-black neutral with green accent `#3DDC84`; light mode uses darker green `#15803D` and matching legibility. System theme is the default, persisted to `$XDG_CONFIG_HOME/<APP_ID>/theme` (fallback `~/.config/...`), and follows live OS theme changes.
- Editor layout: preview header keeps `// preview` plus fps/time; a control row sits below preview/inspector and above the timeline with `play`/`pause`, `<`, `>`, then symbol buttons `✂` cut, `⎘` duplicate, `🗑` remove. The top toolbar keeps `add clips`, `+ box`, `+ text`, `undo`, `redo`, `zoom -`, `zoom +`, `reset zoom`. Per-clip inspector buttons stay in the inspector.
- Terminology: use `box` (not "black box"), `reset zoom` (not "fit"), `move up`/`move down` for overlay order, `check for updates` for the updater button.

## Conventions and gotchas

- **egui 0.38 API:** panels and `CentralPanel` are shown on the `Ui` passed to `App::ui`. Don't copy older examples that pass `&Context`; `Context::run` is now `run_ui`.
- **Emoji glyphs:** `egui` is a direct dependency only to enable `monochrome_emoji_fonts`. Add every new UI glyph to `ui_symbols_are_covered_by_the_default_fonts` in `src/app.rs`; the bundled fonts lack many symbols (for example `→`).
- **Theming:** custom colors come from helper functions taking `dark: bool` in `src/app.rs` (`accent_*`, `text_*`, `border*`, `card_bg`, `button_hover_fill`, `accent_hover_fill`, etc.). Use them so System, Dark, and Light modes stay legible, and check both themes when changing the UI.
- **Button hover states:** every button must visibly change color on hover. Use `primary_button`, `neutral_button`, `toggle_button`, or `styled_button` with `ButtonPalette` in `src/app.rs`; don't set `.fill()`/`.stroke()` inline on `egui::Button` (it bypasses the hover/active visuals). Plain `egui::Button::new` is fine for symbol/compact controls that inherit global widget visuals.
- **Overlay resizing:** use the shared `overlay_handle_hit_rect`/`preview_overlay_hit` helpers for press, cursor, and paint hit-testing. Visual handle is 12×12 px with a 24×24 px hit area so corners remain grabbable at/beyond the canvas edge; highlight the handle on hover and drag.
- **Preview cache:** the smooth-motion render cache is preview-only; export always re-renders from the source. Bump the cache key version in `src/editor.rs` when cached render settings or filters change.
- **Wayland drag-and-drop:** `src/main.rs` prefers X11/XWayland when `DISPLAY` is set (winit's Wayland backend lacks file drag-and-drop), then restores `WAYLAND_*` vars so child processes (e.g. file dialogs) still see Wayland.
- **ffmpeg:** always call the user's `ffmpeg`/`ffprobe` as subprocesses found on `PATH`. Never bundle, link, or vendor codecs. When they are missing, surface `INSTALL_HINT` from `src/ffmpeg.rs`.
- **Updater:** checks GitHub latest release on launch in a background thread using `curl`/`wget`; verifies asset size and SHA-256 (`sha256sum`); atomically replaces `$APPIMAGE`, chmods, relaunches. Installing only works from the AppImage (`$APPIMAGE` set); dev builds can check but fail install with a clear message. `LAZY_MEDIA_TOOLS_UPDATE_API` overrides the latest-release URL for local mock-feed testing.
- **Updater UI:** `check for updates` sits below the version (row was too cramped); when up to date it shows version + `latest`; offline checks show a red `offline` box/text for 5 seconds, then return to `check for updates`. Offline detection relies on curl/wget network error codes.
- **Dependencies:** keep `Cargo.toml` minimal; the toolchain warns on unused deps. Commit `Cargo.lock`. Ask before adding a crate.
- **Identity:** `APP_NAME` (`Lazy Media Tools`), `APP_ID` (`dev.asadn.LazyMediaTools`), binary `lazymediatools`, and version stay in sync across `src/tools/mod.rs`, `Cargo.toml`, `Cargo.lock`, the `.desktop` `X-AppImage-Version`, the metainfo `<releases>`, and the AppImage filename.
- **Packaging:** the binary relies on system glibc, OpenGL, X11/Wayland, and ffmpeg; don't bundle them. `APPIMAGE_EXTRACT_AND_RUN=1` lets appimagetool (and smoke tests) run without FUSE. `dist/` is gitignored.
- **Git:** concise Conventional Commits (`feat:`, `fix:`, `chore:`, `docs:`). Only commit or push when asked or when a task explicitly includes it; never force-push.

## Releases

Only release when the user explicitly asks. Flow:

1. Bump version in `Cargo.toml`, `Cargo.lock`, `.desktop` (`X-AppImage-Version`), metainfo (`<release version=... date=...>`), and `AGENTS.md` status (mark unreleased while work is in progress).
2. Run checks in Definition of done, then `./scripts/build-appimage.sh`.
3. Commit, tag `vX.Y.Z`, push `main` and the tag.
4. Publish the AppImage asset named `LazyMediaTools-<version>-x86_64.AppImage` (the updater matches `LazyMediaTools-*-x86_64.AppImage` and checks its `sha256:` digest and size):
   `gh release create vX.Y.Z dist/LazyMediaTools-X.Y.Z-x86_64.AppImage --title vX.Y.Z --notes "…"`
5. Update `AGENTS.md` status to mark the version released.

Release notes describe what changed only. Do **not** include requirement blurbs such as "Requires ffmpeg and ffprobe on PATH" in release notes.

## Definition of done

1. `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` pass.
2. Rebuild the AppImage (`./scripts/build-appimage.sh`) when UI, dependencies, version, or packaging files change; validate desktop/metainfo when touched.
3. Smoke-test the built AppImage briefly (see Commands) if a window can be opened.
4. Report what changed and how it was verified — briefly.
