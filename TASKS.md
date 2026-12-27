# Open work

Claim by replacing `[ ]` with `[claude]` or `[codex]` and landing that on main (see AGENTS.md). `[x]` = done.

## Claude: UI (phase 4 and editor UI)
- [x] Wire the new Clips buttons in `ui/app.slint` (favourite toggle, delete) in `src/bin/clipnest.rs`; delete moves to the Recycle Bin with an "Undo" toast.
- [x] Wire the notification settings (show, corner, seconds) and position toasts by corner.
- [x] Appearance settings and the Dial theme.
- [ ] Frosted glass window look and its tint slider (Python's ui_theme "glass"); not ported yet.
- [x] Theme fonts: loaded from the theme's folder at run time (slint's `unstable-fontique-012` feature).
- [x] Missing Python features: notification order, screen, icon-only style, no focus / click-through / kept out of recordings; export beep; Register game folder; Reconnect capture now; editor encoder checks; theme fonts.
- [x] Discord size presets and kept game icons, in step with the Python app.
- [ ] The Dial's gallery, missed in the 2026-12-26 parity list: clip player with Strip and Grid views, favourite games (Python's game_gallery.py).
- [x] Tag editing and Combine in the Clips page.
- [x] First-run setup and error dialogs. (Real download not yet run: `cargo test --lib runtime::tests::real_download -- --ignored` when the user is not playing.)
- [x] Editor UI (phase 5), first version: open from a clip's Edit button, scrub preview (player.rs), set start/end,
  per-track include and gain, format/encoder/bitrate/size/fps, size estimate, export with progress and cancel.
- [x] Editor extras: playback with sound, crop (16:9 / 9:16 / 1:1 centred, shown on the preview) and colour, muted
  parts per track on a waveform, saved presets shared with Python's editor.json, Preview export, default export folder,
  Export... with a save dialog that asks before replacing.
- [x] Editor, last Python features: HDR export choice (SDR copy / keep HDR, shown for HDR clips), combine tracks into one
  (unticks what the Mix already holds, as Python), allow upscaling, free-form crop by dragging on the picture,
  frame step (buttons and Left/Right keys), recent clips (editor.json "recent", shared with Python).

## Codex: engine, clip tools, tests, packaging
- [x] Add the FFmpeg folder picker and the advisory clip storage limit with low-space and limit feedback.
- [x] Expose advanced capture and audio settings in Slint, including recording resolution and HDR, capture methods, and application audio tracks.
- [x] Keep the OBS runtime and default clip output of disposable CLIPNEST_DATA sessions inside their own data folder.
- [x] Editor playback backend (phase 5): new `src/player.rs` that decodes frames (ffmpeg) for a given time, with a small API the UI can poll.
- [x] Port the Python tests' behaviour (phase 6): go through `ClipNest\tests`, add Rust tests for behaviour not yet covered.
- [x] Real-OBS check script (example or ignored test) for host Initialize/replay/save/shutdown in a throwaway data folder. Run only when the user says they are not playing.
- [x] Installer for the Rust build in `packaging/` (Inno Setup, like the Python one), installing beside or replacing ClipNest 2.4.3 only after the user approves.
