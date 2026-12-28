"""Cancellable editor analysis; bounded memory and no recorder interaction."""
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import time


def captured_file(args, output, cancel, timeout=120, cwd=None):
    with tempfile.TemporaryFile() as errors:
        process = subprocess.Popen(args, stdout=output, stderr=errors, cwd=cwd,
            creationflags=subprocess.CREATE_NO_WINDOW if os.name == 'nt' else 0)
        deadline = time.monotonic()+timeout
        try:
            while process.poll() is None:
                if cancel.wait(.05):
                    raise ValueError('Analysis cancelled.')
                if time.monotonic() > deadline:
                    raise ValueError('Analysis timed out.')
            if process.returncode:
                errors.seek(0)
                raise ValueError(errors.read()[-1500:].decode('utf-8', 'replace') or 'Cannot analyse this clip.')
        finally:
            if process.poll() is None:
                process.kill()
            process.wait()


def waveform(info, index, ffmpeg, cancel, bins=1600):
    import numpy as np  # the editor alone needs it; the recorder starts without it
    with tempfile.TemporaryFile() as data:
        captured_file([ffmpeg, '-v', 'error', '-nostdin', '-i', info['path'], '-map', f'0:{index}',
            '-vn', '-ac', '1', '-ar', '8000', '-f', 'f32le', '-'], data, cancel)
        count = data.tell()//4
        if not count:
            return []
        data.seek(0)
        peaks = np.zeros(bins, dtype=np.float32)
        offset = 0
        while chunk := data.read(65536):
            if cancel.is_set():
                raise ValueError('Analysis cancelled.')
            values = np.abs(np.frombuffer(chunk, dtype='<f4'))
            positions = np.minimum(bins-1, (np.arange(len(values))+offset)*bins//count)
            np.maximum.at(peaks, positions, values)
            offset += len(values)
        maximum = float(peaks.max())
        return (peaks/max(.001, maximum)).tolist()


def thumbnail(path, ffmpeg, cache, cancel):
    path = Path(path)
    stat = path.stat()
    key = hashlib.sha256(f'fullhd-v2:{path.resolve()}:{stat.st_size}:{stat.st_mtime_ns}'.encode()).hexdigest()
    cache.mkdir(parents=True, exist_ok=True)
    target = cache/(key+'.jpg')
    if target.exists():
        return str(target)
    from .media import HDR_TRANSFERS, TONEMAP, run
    # HDR clips get the same SDR conversion as shared exports; untouched they look washed out.
    ffprobe = Path(ffmpeg).with_name(Path(ffmpeg).name.replace('ffmpeg', 'ffprobe'))
    transfer = run([str(ffprobe), '-v', 'error', '-select_streams', 'v:0', '-show_entries', 'stream=color_transfer',
                    '-of', 'csv=p=0', str(path)], timeout=10).stdout.strip()
    scale = "scale=w='min(1920,iw)':h='min(1080,ih)':force_original_aspect_ratio=decrease"
    with tempfile.TemporaryFile() as data:
        captured_file([ffmpeg, '-v', 'error', '-nostdin', '-i', str(path), '-frames:v', '1',
            '-vf', f'{TONEMAP},{scale}' if transfer in HDR_TRANSFERS else scale, '-q:v', '2', '-an', '-f', 'image2pipe', '-vcodec', 'mjpeg', '-'], data, cancel, 10)
        data.seek(0)
        image = data.read()
    if image:
        # No partial thumbnails are visible to another browser instance.
        with tempfile.NamedTemporaryFile(dir=cache, suffix='.tmp', delete=False) as temp:
            temp.write(image)
            name = temp.name
        os.replace(name, target)
    return str(target)


def scan_clips(root, cancel, limit=10000):
    from ..ui.preview import VIDEO_EXTENSIONS
    from .library import media_files
    clips = []
    errors = []
    for path, stat in media_files(root, cancel, VIDEO_EXTENSIONS, lambda exc: errors.append(str(exc))):
        clips.append(dict(path=path, name=os.path.basename(path), folder=os.path.relpath(os.path.dirname(path), root),
                          modified=stat.st_mtime, size=stat.st_size))
        if len(clips) >= limit:
            return clips, True, errors
    if cancel.is_set():
        return [], False, errors
    return clips, False, errors
