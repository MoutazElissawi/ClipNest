# ClipNest Rust rewrite: rules for every agent

Two agents work on this project at the same time: **Claude** (Claude Code) and **Codex** (ChatGPT).
Neither directs the other. Coordinate only through git and `TASKS.md`.

## Where you work
| Agent | Folder | Branch |
|---|---|---|
| Claude | `C:\Users\mouta\Documents\ClipNest-dev\clipnest-rs-claude` | `claude` |
| Codex  | `C:\Users\mouta\Documents\ClipNest-dev\clipnest-rs-codex`  | `codex` |
| (finished work only) | `C:\Users\mouta\Documents\ClipNest-dev\clipnest-rs` | `main` |

- Edit files only inside your own folder. Never edit the other agent's folder or `clipnest-rs` (main) directly.
- Read `PROGRESS.md` first: it has the module map and the background of every module.
- The Python app being ported is `C:\Users\mouta\Documents\ClipNest-dev\ClipNest` (read only, it is the shipping version).

## Who owns what
Edit files you own. If a task needs a file the other agent owns, keep the change minimal and say so in the commit message.
- **Claude:** `ui/`, `src/bin/clipnest.rs`, `src/autostart.rs`, `src/hotkeys.rs`, `src/system_events.rs`, `assets/`.
- **Codex:** `src/engine/`, `src/host.rs`, `src/bin/clipnest-host.rs`, `src/client.rs`, `src/obs.rs`, `src/tasks.rs`,
  `src/replay.rs`, `src/catalog.rs`, `src/media.rs`, `src/join.rs`, `src/library.rs`, `src/process.rs`, `src/audio.rs`,
  `src/fullscreen.rs`, `src/config.rs`, `tests/`, `examples/`, any new `src/player.rs`, `packaging/`.
- **Shared, edit sparingly:** `Cargo.toml`, `Cargo.lock`, `src/lib.rs`, `build.rs`, `PROGRESS.md`, `TASKS.md`, this file.

## Claiming work
1. `git fetch` is not needed: main is a local branch. Run `git rebase main` in your folder.
2. Pick an open task in `TASKS.md` that is in your area, change `[ ]` to `[claude]` or `[codex]`, commit only that.
3. Land the claim on main right away (see "Landing work"). If the landing fails because main moved, rebase and
   check the task is still free before trying again.

## Landing work on main
Only work that builds and passes every test reaches main.
1. Commit on your branch (small commits, clear messages).
2. `git rebase main`, fix any conflicts.
3. Run the full test suite (see "Building" below). It must pass.
4. From the main folder: `git -C C:\Users\mouta\Documents\ClipNest-dev\clipnest-rs merge --ff-only <your-branch>`.
5. If that fails, main moved: go back to step 2. Never force, never use a merge commit, never rewrite main.
6. Mark the task `[x]` in `TASKS.md` and add a line to `PROGRESS.md` in the same landing.

## Building (the user games and records with the installed ClipNest while you work)
- Build and test at Idle priority with 2 jobs, from PowerShell in your own folder:
  `$p = Start-Process cargo.exe -ArgumentList 'test','-j','2' -WorkingDirectory (Get-Location) -RedirectStandardOutput build-out.log -RedirectStandardError build-err.log -PassThru -NoNewWindow; $p.PriorityClass='Idle'; $p.WaitForExit()`
- Each folder has its own `target\`. Do not set `CARGO_TARGET_DIR` to share one.

## Never
- Never run anything that loads OBS or starts a real recorder (`clipnest3-host.exe`) unless the user says they are
  not playing. Then take the lock first: create `C:\Users\mouta\Documents\ClipNest-dev\obs-test.lock` containing
  your name, and delete it when done. If it exists, the other agent is testing: wait.
- Never touch the installed ClipNest (`%LOCALAPPDATA%\Programs\ClipNest`), its `clipnest-host.exe`, or the user's
  `%LOCALAPPDATA%\ClipNest` settings and clips. Tests use temp folders or `CLIPNEST_DATA`.
- Never take over the user's screen (no mouse/keyboard automation). Verify through tests and logs.
- Never push anywhere. Never commit outside this repo.

## How to change code
- Smallest complete change. No refactors, abstractions or dependencies the task does not need.
- Match the surrounding code and comment style. Test first for bug fixes.
- Keep behaviour identical to the Python app unless the task says otherwise.
