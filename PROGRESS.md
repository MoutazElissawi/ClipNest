# ClipNest Rust rewrite: progress

Started 2026-12-19 18:55. Estimate at start: 36-59 h of work for full parity, a usable first build after 12-18 h.
UI toolkit: Slint (user's choice). The Python app stays the shipping version until this matches it.

## Rules while the user is playing (they record with the installed ClipNest)
- Build with `cargo` at Idle priority and `-j 2`, from PowerShell:
  `$p = Start-Process cargo.exe -ArgumentList 'test','-j','2' -WorkingDirectory <here> -RedirectStandardOutput build-out.log -RedirectStandardError build-err.log -PassThru -NoNewWindow; $p.PriorityClass='Idle'; $p.WaitForExit()`
- Never run anything that loads OBS or starts a real recorder (GPU encoder contention with their live recording).
- Never touch the installed ClipNest, its `clipnest-host.exe`, or the user's settings/clips. Tests use temp folders.
- No computer-use screen control (user rule): verify through logs and tests.

## Phases
| # | Phase | Estimate | Status (2026-12-19 19:37) |
|---|---|---|---|
| 1 | Rust setup, OBS bindings, recorder host | 3-5 h | Code done, unit-tested. Not yet run against real OBS. |
| 2 | Recorder engine: replay, saves/journal, hotkeys, catalogue, recovery, system events | 8-12 h | Code done, unit-tested. Not yet run against real OBS. |
| 3 | Clip tools: export, combine, probe, thumbnails, library, tags | 2-4 h | Code done, unit-tested; export args verified identical to Python. |
| 4 | Slint UI: Capture, Clips/gallery, Settings, tray, notifications, themes | 12-20 h | Builds (20:00): `ui/app.slint` + `bin/clipnest.rs` with Capture, Clips list (thumbnails shared with DATA/thumbnails, game filter, search, favourites-only from clips.sqlite3), Settings (capture target, display/window/mic/desktop pickers from the recorder's device lists, replay mode, encoder, fps, bitrate, shortcuts, startup options), tray menu, toasts, hotkeys, PTT, system events, autostart (installed copy only), single-instance guard, CLIPNEST_DATA test folder. Never launched yet (user playing). Missing: notification/appearance settings + toast corner, Dial theme, tag editing/favourite toggle/combine/delete-with-undo UI, first-run setup, error dialogs. |
| 5 | Editor with video playback and trimming | 6-10 h | FFmpeg preview backend ready for editor integration. It decodes scaled RGBA frames on demand and cancels obsolete seeks. |
| 6 | Port the Python tests' behaviour, installer, release | 5-8 h | Backend regression tests and side-by-side installer built. Live recorder and installation checks await user approval. |

## Module map (src/)
- `obs.rs` libobs bindings (dynamic load of obs.dll 32.2.2). `tasks.rs` OBS UI-task thread.
- `host.rs` + `bin/clipnest-host.rs`: the recorder process, same JSON-lines protocol as `native_host.py`.
- `client.rs`: starts the host as `engine/bin/64bit/clipnest3-host.exe` (NOT clipnest-host.exe: that is the Python
  app's, and it is running), pipes, timeouts, shutdown deadline. `copy_if_changed` keeps mtime.
- `engine/` (mod, sources, focus): port of engine.py. `Engine::new(settings, Paths, Sender<Event>) -> (Engine, Sender<Command>)`,
  then `engine.run()` on its own thread. Client events are queued and drained after each call.
- `replay.rs` continuous replay segments (own Matroska reader, ffprobe fallback, 2 GB recovery budget).
- `catalog.rs` game naming/archiving (`ArchiveError::{Refused, Io}`; Io retries 10x in the engine).
- `fullscreen.rs` windows/monitors/game-layer rules. `hotkeys.rs` own message-loop thread + modifier watch + PTT.
- `audio.rs` IMMDeviceEnumerator via vtables: default recording device (AirPods fix) and endpoint signature.
- `system_events.rs` hidden window thread: sleep/lock/display/stall/audio-change -> engine Commands (`Lifecycle` is testable).
- `config.rs` validate, defaults, `load_settings` (repair + migrations), `atomic_json`, encoder settings, track layout.
- `media.rs` probe, ranges, `export_args` (identical to Python), `run_ffmpeg`, `export_clip`, estimates, ETA.
- `join.rs` combine + thumbnails (sha256 cache key) + waveform. `library.rs` scan, tags/favourites in DATA/clips.sqlite3
  (`clip_key` verified identical to Python on a real clip, so the user's 24 annotated clips carry over), storage, exports list.
- `process.rs` child processes with timeout/cancel, no console window.
- `player.rs` editor preview worker for polling the latest requested frame. It scales and optionally tone maps in FFmpeg.
- `packaging/` builds the side-by-side Inno Setup preview with a private OBS runtime. Installation awaits user approval.
- Disposable `CLIPNEST_DATA` sessions keep their runtime in `engine` and their default output in `clips` under that data folder. A subprocess regression test verifies both paths.
- Slint Settings now exposes recording resolution, HDR, NVIDIA effort, display and window methods, game capture options, audio bitrates, and per-app track routing. The headless UI check verifies settings round-trip, device choices, and the HDR encoder guard.
- Settings can choose FFmpeg and FFprobe together or restore automatic tool discovery. The library limit is advisory. The clip scan reports the limit, replay-cache usage, and independent low-space and quota warnings.
- The Python backend regression port covers clip archiving, storage accounting, saved defaults and migrations, libobs ABI, pipe events and errors, session lock, late saves, export formats and track mutes, combine cancellation, and continuous replay rollover and recovery. The FFmpeg checks use generated media. Python Qt-specific tests still refer to the shipping UI, and live recorder checks are deferred separately.

## Findings to tell the user
- Python bug: `library_filter` builds clip keys from scandir stats, whose st_ino is always 0 on Windows, so the full-library
  search by tag/favourite cannot match stored annotations (stored keys use os.stat's file index). Rust uses one key everywhere.
- Python bug: replay and manual recording share one video encoder (native_host.py make_outputs; tests/test_native.py asserts
  it), so a recording started while replay runs gets no video until the replay encoder's next keyframe and loses up to 2 s
  at its start. Rust gives each output its own video encoder.

## Next
1. Phase 4: `src/bin/clipnest.rs` app with Slint: window, tray (tray-icon crate), toast notifications, engine thread,
   hotkeys, system events, autostart. Design decision pending: current Classic/Dial look vs one of the 2026-12-15 concepts.
2. Real-OBS checks when the user is not playing: host Initialize/replay/save/shutdown in a throwaway LOCALAPPDATA,
   then the engine end to end. The ignored `tests/obs_smoke.rs` check covers the host sequence and has been compiled.
3. Phase 5 editor UI integration with the FFmpeg preview worker.

- 2026-12-20 (Claude): Clips favourite toggle (in place, keeps thumbnails) and delete with a 6 s Undo bar; the file goes to the Recycle Bin (SHFileOperationW) when the window ends. Built and unit tests pass; not run in the live app yet (would start OBS).
- 2026-12-20 (Claude): notification settings (show, corner, seconds) wired; toasts sit in the chosen corner of the work area, 2-10 s, errors at least 6 s, like Python. A failed Recycle Bin move shows in the window's message line.
- 2026-12-20 (Claude): themes and the Dial. `src/theme.rs` loads v1/v2 theme files with Python's checks and messages (6 tests,
  incl. the shipped dial.json). Every colour in app.slint is now a Palette role; a theme recolours window and toast by role.
  Sora is built in (assets/Sora.ttf, OFL); other theme fonts fall back with a note. Dial layout: Capture page (cards, replay
  ring, slide switches, themed gain slider, free space, meters) and games in the left menu. Appearance settings: Load theme
  (Windows file dialog), Reload, Built-in colors, saved live. Std widgets forced to the dark scheme. Clip rows: star button.
  `clipnest --snapshot <folder> [theme.json]` renders every page and the toast to JPEGs offscreen (no engine/OBS): use it to
  check UI changes while the user plays.
- 2026-12-20 (Claude): first-run setup and error dialogs. `src/runtime.rs` ports bootstrap.py (OBS 32.2.2 zip via Windows'
  curl.exe, SHA-256 check, unpack with tar.exe into a staging folder, activate, version file); 4 tests + 1 ignored real
  download. The app's engine thread waits for setup; progress shows in the window; closing cancels; failure shows a dialog
  and quits (retry on next launch). Error dialogs: startup failure, theme load failure, a crash message box (panic hook);
  engine errors also raise the "ClipNest needs attention" notification as in Python.
- 2026-12-20 (Claude): tags and Combine. Clip rows have a tick box and show tags; a selection bar edits tags (replaces on
  all ticked, like Python) and combines ("Combine N clips", one at a time, progress in the message line, result as a
  notification, new clip appears via Event::Saved). `join::combined_name` and `join::combine_clips` (port of
  join_dialog.py) are in join.rs with tests; one makes two 1 s clips with the user's FFmpeg and joins them by copy.
- 2026-12-20 (Claude): editor, first version (page 3). `src/editor.rs` (tracks, Edit from choices, never-replacing export
  name, timecode; 5 tests incl. a real 3 s -> 1 s CPU export). Clips rows get Edit; the page scrubs Codex's Player
  (40 ms poll), sets start/end at the playhead, includes/gains tracks, picks format/encoder/size/fps, estimates size and
  exports to library::export_folder on a thread (progress, cancel, notification, register_export).
- 2026-12-20 (Claude): editor playback with sound. `src/playback.rs`: FFmpeg -> 30 fps rawvideo frames, a second FFmpeg mixes
  the included tracks at their gains to 48 kHz s16le for waveOut (windows-sys Win32_Media_Audio); the first audio buffer
  starts the shared clock; late frames are dropped. Play / Pause and Play selection in the editor. 5 tests: args, sizes,
  real silent playback in real time, and the real mix command producing 1 s of PCM. Not yet heard: waveOut output itself.
- 2026-12-20 (Claude): editor extras. editor.rs: Choice/valid_choice/quick_presets/saved_presets (Python's editor.json
  rules), read/write_prefs keeping unknown keys, centred_crop, add_mute (merge); 15 editor tests incl. a real export with
  crop + colour + a muted part. UI: Filters card (crop with overlay on the preview, brightness/contrast/saturation),
  per-track "Mute" opens a waveform (join::waveform) to drag a selection and mute it, presets (quick + saved, save/delete),
  Export... (save dialog, replace asks, existing kept until done), Preview export (CPU temp file, default player),
  Default folder... (SHBrowseForFolderW, editor.json export_folder). Right column scrolls.
- 2026-12-20 (Claude): last editor features. editor.rs: frame_rate, frame_step, remix_unticks (media::doubled_tracks),
  push_recent/recent, dragged_crop (rounded even pixels; a test caught 1-0.9 truncating to 190 px); 20 editor tests.
  UI: recent clips in the header, Combine tracks into one, Allow upscaling, HDR choice for HDR clips, -1/+1 frame and
  Left/Right keys (FocusScope around the editor page), drag on the picture for a Custom crop.
- 2026-12-20 (Claude): `clipnest --ui-check` + tests/ui_check.rs. Drives the real editor code headlessly (software renderer,
  synthetic pointer and key events, a generated HDR test clip, throwaway CLIPNEST_DATA): drag-to-crop, the export using
  that crop, Right/Left frame steps, first-frame stop, HDR choice shown and SDR default, Keep HDR + upscaling reaching the
  export; also saves editor renders. It also proved the preview pipeline shows real decoded (tone-mapped) frames.
  open_editor's loaded half is now editor_opened (callable without an event loop); offscreen()/draw() shared with --snapshot.
- 2026-12-24 (Claude): the user retested the live-test fixes and they work. Landed as one commit per fix (dialog owners,
  toast slide/fade, Go to start/end, editor tabs + window growth) plus tests/live_engine.rs, so each is a clean before/after
  point for the planned checker. The 5 s recording that came out 3.3 s is still open. main is now pushed to GitHub's `rust` branch.
- 2026-12-24 (Claude): accessibility. The custom Slint components had no accessible properties, so UI Automation tools
  (Inspect, pywinauto) and screen readers saw no buttons. Tabs, buttons (with labels such as "Add to favourites" for the
  star), radio groups for the switches, named sliders, level meters, the replay dial and named clip rows are now exposed.
  `controls_are_exposed_to_accessibility_tools` checks them headlessly (i-slint-backend-testing dev-dependency; build.rs
  emits Slint debug info in debug builds). Controls scrolled out of view stay invisible to UI Automation (AccessKit drops
  hidden nodes), so a checker must bring a control on screen first. Not yet exposed: the crop drag and waveform selection.
- 2026-12-24 (Claude): live UI Automation check passed on the real window (test copy, fake runtime, driven only through
  accessibility actions): tabs select pages, the clip row's Edit opens the editor, the Export tab's buttons are reachable.
  It found the built-in ComboBox/LineEdit widgets unnamed; all 43 now carry the label beside them (plus "Select <clip>"
  checkboxes and the Clips/Games lists). The accessibility test fails on any unnamed button, checkbox, dropdown, slider,
  tab or text field on the Capture, Settings and Export views (verified by removing a name: it failed).
- 2026-12-24 (Claude): GitHub Actions CI. `.github/workflows/rust.yml` runs `cargo test --locked` on windows-latest for
  every push and pull request to `rust`, with the runner's own Rust (1.100.1, as here), Swatinem/rust-cache, and
  AnimMouse/setup-ffmpeg putting BtbN's FFmpeg/FFprobe on PATH so the FFmpeg tests run rather than skip. #[ignore]d
  tests stay off. Its manual "Run workflow" button only appears once a workflow is on the default branch (master).
- 2026-12-24 (Claude): the short recording is fixed. Recording shared the replay's video encoder, and libobs gives an output
  that joins a running encoder no video until that encoder's next keyframe (keyint 2 s): 5 s came out 3.3 s (libobs log: 300
  of 463 drawn frames). Recording and replay now have their own video encoders; the record encoder starts only with a
  recording, so the GPU encodes twice only while both run. `host::tests::recording_and_replay_have_their_own_video_encoders`
  checks it against a fake libobs (`Api::fake`), and tests/live_engine.rs asserts 5 +/- 0.3 s. Live run (user approved, NVIDIA
  AV1 1080p90, continuous replay): 5.055 s, 453 of 465 drawn frames.
- 2026-12-26 (Claude): the Python features still missing. Notifications: `src/toast.rs` holds the order, 3 s duplicate rule,
  timing, placement and screen choice (monitor names as Python's settings store them; else the active app's screen, else the
  primary); the window takes no focus, lets clicks through and is left out of capture (slint's `unstable-winit-030` window
  hook), so slint is held at ~1.19. Settings: style, display, preview, export beep. "Register game folder" (Clips page, last
  active app, as Python; also kept in the window's settings, or the next Apply would drop it), "Reconnect capture now", "Open
  app data and logs", editor "Check encoders" / "Diagnostics" (failed encoders leave the export list), "Instant replay
  saving..." at once on save, theme fonts from the theme's folder. `clipnest --toast-check` shows two notifications for about
  a second each and checks focus, click-through, visibility and capture exclusion: passed on a 125% monitor. Not run live yet:
  the saving notification (now in tests/live_engine.rs), registering a game and reconnecting with a real recorder. Python's
  "Display with the active app" compares monitor names with GDI names, so it always picks the primary screen; Rust does not.
  Still missing: the frosted glass look (left for the redesign).
- 2026-12-27 (Claude): "Quick: Discord 20 MB" / "Discord 100 MB" export presets. `Edit::limit_mb` with
  `media::fitted_bitrate` picks the bitrate from the trimmed length (93% of the limit, maxrate and a one second buffer), and
  follows the trim until the user changes the encoder, bitrate, size or rate. They export MP4, H.264, SDR, one audio track;
  below 1,000 kbps the export says how long the selection may be (124 s for 20 MB with sound). `src/icons.rs`: the Dial's
  menu shows game icons from ClipNest's own copies (DATA/game_icons/<game>.png, shared with Python), so they survive an
  uninstall; a game that moved is searched for in Steam, Epic and Riot. Correction to 2026-12-26: more than the frosted
  glass was still missing versus Python; see the open Dial gallery task.
