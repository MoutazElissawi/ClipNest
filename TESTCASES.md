# ClipNest test cases

The installer builder ends with "Windows acceptance tests in TESTCASES.md must pass before publishing". This is that list. Part A runs on any Windows PC with no game or recorder needed. Part B needs the real recorder on Windows, and some of it needs particular games or apps.

The release notes from v1.7 to v1.8.1 that used to live in this file are in the git history (commit 7c80107).

## Part A: automated tests

Requirements: Python 3.11–3.13 on Windows, plus FFmpeg and FFprobe on `PATH` (the replay tests build real two-second segments with them).

From the folder that contains `clipnest/` and `tests/`:

```
python -m venv .venv
.venv\Scripts\python -m pip install -r requirements.txt pytest
.venv\Scripts\python -m pytest tests -q
```

Only the audit regression tests:

```
.venv\Scripts\python -m pytest tests/test_audit_fixes.py -v
```

Everything must pass. The tests use a fake recorder host and fixtures, so they never capture the screen or touch your own settings, clips or journal.

### What `tests/test_audit_fixes.py` covers

| Audit item | Tests |
|---|---|
| 1. Replay cache stays bounded after a bad segment | `test_audit_sequence_one_corrupt_then_eleven_valid_leaves_only_the_damage`, `test_long_run_without_saving_keeps_the_buffer_bounded_on_disk`, `test_a_later_healthy_replay_still_saves_and_finished_clips_are_kept`, `test_recovery_files_have_their_own_budget_and_clips_are_never_pruned`, `test_settings_show_replay_recovery_usage` |
| 2. "Games only" means games only | `test_fullscreen_obsidian_never_replaces_helldivers`, `test_registered_game_still_works`, `test_fullscreen_guessing_is_a_separate_opt_in_that_is_off_by_default` |
| 3. Classic is the new-install default | `test_classic_is_the_new_install_default_and_saved_modes_are_kept`, `test_continuous_saves_two_seconds_apart_give_six_then_two_without_a_warning`, `test_missing_footage_warning_only_for_a_genuine_gap` |
| 4. A frozen window never restarts a healthy recorder | `test_twenty_second_gui_stall_with_a_healthy_recorder_changes_nothing`, `test_confirmed_capture_failure_after_a_stall_still_recovers`, `test_recorder_that_stops_answering_after_a_stall_recovers`, `test_real_suspend_and_resume_still_recover` |
| 5. Each replay completion matches its own request | `test_late_completion_after_a_timeout_lands_in_its_own_folder`, `test_duplicate_and_stale_callbacks_never_complete_another_request`, `test_recorder_names_each_classic_save_after_its_request` |

## Part B: Windows acceptance with the real recorder

Use a fresh install, or a copy of your settings, and note the result of each check. Check each saved clip by playing it and by its length in the file's properties.

### Replay modes (audit item 3)

1. **Fresh install default.** With no `%LOCALAPPDATA%\ClipNest\settings.json`, open Settings → Capture. Replay behavior shows **Classic · last X seconds**.
2. **Existing install keeps its mode.** Update over an install that was on Continuous. It is still Continuous.
3. **Classic, two saves.** Set replay to 90 seconds, play for over 90 seconds, then save twice about 10 seconds apart. Both clips are about 90 seconds long, give or take a keyframe (2 seconds).
4. **Continuous, two saves.** Same as 3 in Continuous. The first clip is about 90 seconds and the second about 10 seconds. No "missing footage" message appears.

### Replay cache (audit item 1)

5. **Cache stays small.** In Continuous, play for 10 minutes without saving. `_Unsorted\_ReplayCache` stays near one replay length of files. It doesn't grow for the whole session.
6. **Recovery usage shown.** Settings → Capture → Replay recovery files shows the cache size and the 2 GB cap. Your clip folders are never touched.

### Games only (audit item 2)

7. **Non-game fullscreen app.** In Games only, start Helldivers 2, then switch to a fullscreen non-game app such as Obsidian, and save a clip. The clip shows Helldivers 2 (or black if the game is minimized), never Obsidian.
8. **Registered game.** Run a game ClipNest doesn't know, choose Register game folder, and save a clip. It records that game, in its registered folder.
9. **Opt-in.** Tick "Also treat unknown fullscreen programs as games". Now an unknown fullscreen program is followed. Untick it again afterwards.

### Recorder health after a frozen window (audit item 4)

10. **Frozen window.** Start a manual recording and the replay. Freeze ClipNest's window for over 20 seconds while the recorder keeps running, for example by holding its title bar or pausing the process in a debugger. Then save a replay and stop the recording. The recording is one file covering the whole time, the replay includes footage from before the freeze, and no "Capture recovered" notification appears.
11. **Still scene.** Repeat 10 on a game paused on a still screen. Nothing restarts.
12. **Real sleep.** Sleep and wake the PC during replay. Capture recovers in a fresh session, with the usual notification.
13. **Lock.** Lock and unlock Windows. Capture pauses and resumes in a fresh session.

### Saves matched to their requests (audit item 5)

14. **Back-to-back saves in different games.** Save in one game, alt-tab to another game within a few seconds and save again. Each clip lands in its own game's folder, once.
15. **Slow save.** On a slow or very full drive, save a long replay, then save in another game before the first finishes. Each clip is still filed under its own game, even if the first takes over 45 seconds.

### Notifications

20. **Pill.** Settings → Notifications → Style: Pill. Save a clip: a notification with a green download arrow appears in the chosen corner. While a save is in progress a green arc spins. Cause an error (for example unplug a pinned microphone) for the red circle with a white cross. The text is never cut off for normal messages.
21. **Icon only.** Switch Style to Icon only and repeat 20. Only the small round icon appears, with no text.

### HDR

22. **HDR recording.** Turn on Windows HDR, choose NVIDIA AV1 and tick Record in HDR (10-bit), then Apply. Save a clip in an HDR game. It plays with bright highlights on your HDR screen, and its gallery thumbnail has normal colors, not washed out.
23. **HDR needs AV1 or HEVC.** Switch the encoder to NVIDIA H.264: the HDR box unticks and greys out.
24. **SDR copy.** Open the HDR clip in the editor. The caption says HDR and an HDR row shows "SDR copy for sharing". Export it and send it on Discord or play it on a phone: colors and brightness look normal.
25. **Keep HDR.** Export the same clip with HDR set to Keep HDR and NVIDIA AV1. It plays as HDR on your screen. With CPU H.264, ClipNest refuses and explains why.
26. **Restart.** Close and reopen ClipNest. Record in HDR is still ticked.

### Everyday checks

16. **Startup.** ClipNest opens, starts replay (if set) and shows the Capture page.
17. **Recording.** Start and stop a recording. It plays with every audio track.
18. **Editor.** Trim and export one clip in H.264 and one in AV1. Both play.
19. **Exit.** Close from the X and from the tray during replay and recording. ClipNest exits within about 25 seconds and nothing restarts on its own.
