# Clips

- No Qt here. These modules work on files and run FFmpeg/FFprobe (found by `media.tools_path`).
- Never modify a user's original clip. Exports and combined clips are written into a temp folder inside the destination, checked, then published with a hard link that fails if the name exists. A confirmed replace uses an atomic rename, only if the target is unchanged.
- `join.py` copies streams when every clip's video/audio signature matches, otherwise re-encodes. It sorts by the time in the file name and checks track counts before publishing.
- HDR (PQ) sources: an SDR copy uses `media.TONEMAP`, tuned to match OBS's own SDR output (sRGB curve). Thumbnails use the same conversion. Keeping HDR needs an AV1 or HEVC encoder.
- Long jobs take a cancel `threading.Event` and must stop promptly when it is set.
- Tests run real FFmpeg on tiny generated clips; keep new ones a few seconds long.

Tests for this folder: `..\.venv\Scripts\python -m pytest $(grep -lE 'clipnest\.clips' tests/*.py) -q`
