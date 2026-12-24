# Recorder

- `native_host.py` runs in its own process (`python -m clipnest.recorder.native_host`) and is the only code that calls libobs (`libobs.py`). A crash there must never take the app down.
- `native_client.py` talks to it over pipes: one JSON object per line. Requests carry an id and get one reply; events have no id. Every call has a timeout; quitting has a hard deadline, then the process is killed.
- `engine.py` is the one thread that owns the recorder. Others queue commands; it reports back through Qt signals. Shutdown drops queued work and refuses new work.
- Saves: each gets an id (recorder session + counter) carried in the file name, so a late or duplicate completion can only finish its own save. Journal first, write into `_Unsorted`, then move; a failed move retries up to 10 times and leaves the clip in place.
- `replay.py` continuous mode: about 2 s segments split on keyframes; a bad segment is quarantined, never blocks pruning.
- `catalog.py` names games from the program first, the window title only as a fallback. Unknown fullscreen programs count only with the opt-in.
- Mic "Default" means Windows' default recording device, never the communications device (that one switches Bluetooth headsets into call mode).
- Tests use a fake host. A change to capture, encoding or saving also needs a short real-recorder run in a throwaway data folder (display capture, CPU encoder).

Tests for this folder: `..\.venv\Scripts\python -m pytest $(grep -lE 'clipnest\.recorder' tests/*.py) -q`
