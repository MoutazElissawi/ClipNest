# Open work

Claim by replacing `[ ]` with `[claude]` or `[codex]` and landing that on main (see AGENTS.md). `[x]` = done.

## Claude: UI (phase 4 and editor UI)
- [x] Wire the new Clips buttons in `ui/app.slint` (favourite toggle, delete) in `src/bin/clipnest.rs`; delete moves to the Recycle Bin with an "Undo" toast.
- [x] Wire the notification settings (show, corner, seconds) and position toasts by corner.
- [x] Appearance settings and the Dial theme.
- [ ] Frosted glass window look and its tint slider (Python's ui_theme "glass"); not ported yet.
- [ ] Theme fonts other than the built-in Sora: Slint has no public runtime font loading in 1.19, so they fall back to the system font with a note.
- [x] Tag editing and Combine in the Clips page.
- [x] First-run setup and error dialogs. (Real download not yet run: `cargo test --lib runtime::tests::real_download -- --ignored` when the user is not playing.)
- [x] Editor UI (phase 5), first version: open from a clip's Edit button, scrub preview (player.rs), set start/end,
  per-track include and gain, format/encoder/bitrate/size/fps, size estimate, export with progress and cancel.
- [ ] Editor, still missing vs Python (playback with sound is done): crop and colour, muted ranges with waveform, saved presets,
  "Preview export", choosing the export folder, replacing an existing export (today it always picks a new name).

## Codex: engine, clip tools, tests, packaging
- [x] Editor playback backend (phase 5): new `src/player.rs` that decodes frames (ffmpeg) for a given time, with a small API the UI can poll.
- [codex] Port the Python tests' behaviour (phase 6): go through `ClipNest\tests`, add Rust tests for behaviour not yet covered.
- [x] Real-OBS check script (example or ignored test) for host Initialize/replay/save/shutdown in a throwaway data folder. Run only when the user says they are not playing.
- [x] Installer for the Rust build in `packaging/` (Inno Setup, like the Python one), installing beside or replacing ClipNest 2.4.3 only after the user approves.
