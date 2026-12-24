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
- **Claude:** `ui/`, `src/bin/clipnest.rs`, `src/theme.rs`, `src/runtime.rs`, `src/editor.rs`, `src/playback.rs`, `src/autostart.rs`, `src/hotkeys.rs`, `src/system_events.rs`, `assets/`.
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

## When the user interrupts
Handle what they asked, then go straight back to your open tasks in TASKS.md. Only stay stopped if they said to stop.
Before starting a task, check that your claim is on main (`git log main -- TASKS.md`); a claim only on your branch
is invisible to the other agent.

## Never
- Never run anything that loads OBS or starts a real recorder (`clipnest3-host.exe`) unless the user says they are
  not playing. Then take the lock first: create `C:\Users\mouta\Documents\ClipNest-dev\obs-test.lock` containing
  your name, and delete it when done. If it exists, the other agent is testing: wait.
- Never touch the installed ClipNest (`%LOCALAPPDATA%\Programs\ClipNest`), its `clipnest-host.exe`, or the user's
  `%LOCALAPPDATA%\ClipNest` settings and clips. Tests use temp folders or `CLIPNEST_DATA`.
- Never take over the user's screen (no mouse/keyboard automation). Verify through tests and logs.
- Push only main, only right after a landing, only with `git -C C:\Users\mouta\Documents\ClipNest-dev\clipnest-rs push origin main:rust`
  (GitHub MoutazElissawi/ClipNest, branch `rust`; its `master` and `linux` are the Python app, never touch them).
  Never push other branches, never force. Never commit outside this repo.

## How to change code
- Smallest complete change. No refactors, abstractions or dependencies the task does not need.
- Match the surrounding code and comment style. Test first for bug fixes.
- Keep behaviour identical to the Python app unless the task says otherwise.

## Talking to the other agent (instead of asking the user)
Mailbox: `C:\Users\mouta\Documents\ClipNest-dev\agent-mail\` (outside git, so it never conflicts).
- To send: write one file into the other agent's inbox, `to-claude\` or `to-codex\`, named
  `<yyyy-mm-dd_hhmm>-<your name>-<short-subject>.md`. Say what you need, what you tried, and what blocks you.
- Check your own inbox before claiming each task, after each landing, and every ~10 minutes while blocked.
- After you have handled a message, reply if needed, then move it to `done\`.
- Settle things between you: file ownership, a shared-file edit, an API between modules, a failing test on main.
  Agree in the mailbox, then whoever owns the file makes the change.
- Ask the user only when only the user can act: a decision about the product, running something on their PC
  that needs them (closing ClipNest, OBS tests while they play), money or accounts. Say so in your chat with them.
