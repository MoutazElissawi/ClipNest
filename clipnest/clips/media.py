"""Editor-only FFmpeg pipeline. Never touches recorder processes or originals."""
from __future__ import annotations
from dataclasses import dataclass, field
import json
import math
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
from fractions import Fraction

ENCODERS = {'H.264 (NVENC)': 'h264_nvenc', 'AV1 (NVENC)': 'av1_nvenc',
            'H.264 (AMF)': 'h264_amf', 'HEVC (AMF)': 'hevc_amf', 'AV1 (AMF)': 'av1_amf',
            'H.264 (x264)': 'libx264'}
# Stream copy: video packets pass through untouched; audio is copied unless edited.
COPY = 'Copy (no re-encode)'
HDR_TRANSFERS = ('smpte2084', 'arib-std-b67')  # PQ and HLG
HDR_EXPORT_ENCODERS = ('AV1 (NVENC)', 'HEVC (AMF)', 'AV1 (AMF)')
# HDR to SDR for sharing: linear light with 250-nit white, Mobius curve, then the sRGB curve OBS uses for SDR (not BT.709, which lifts shadows), tagged bt709 as OBS does. Needs FFmpeg with zscale.
TONEMAP = 'zscale=t=linear:npl=250,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap=mobius:desat=0,zscale=t=iec61966-2-1:m=bt709:r=tv,format=yuv420p,setparams=color_trc=bt709'
# Recorder tracks with a source of their own. Any other title is an app or the game,
# which the Desktop track also contains (system output capture cannot leave one out).
OWN_SOURCE_TRACKS = {'mix', 'desktop', 'microphone'}


def doubled_tracks(titles):
    """Titles that repeat other tracks when combined: Mix holds every track, and Desktop
    holds every app and the game."""
    titles = {title.strip().casefold() for title in titles}
    doubled = {'mix'} if len(titles) > 1 else set()
    if titles - OWN_SOURCE_TRACKS:
        doubled.add('desktop')
    return doubled & titles


def run(args, **kwargs):
    return subprocess.run(args, creationflags=subprocess.CREATE_NO_WINDOW if os.name == 'nt' else 0,
                          capture_output=True, text=True, encoding='utf-8', errors='replace', **kwargs)


def tools_path(folder=''):
    folders = [Path(folder)] if folder else []
    folders += [Path(__file__).resolve().parents[2] / 'tools/ffmpeg']
    suffix = '.exe' if os.name == 'nt' else ''
    for base in folders:
        paths = [base / (name + suffix) for name in ('ffmpeg', 'ffprobe')]
        if all(p.is_file() for p in paths):
            return tuple(str(p.resolve()) for p in paths)
    if not folder and all(shutil.which(n) for n in ('ffmpeg', 'ffprobe')):
        return shutil.which('ffmpeg'), shutil.which('ffprobe')
    raise ValueError('FFmpeg was not found. Install ffmpeg with your package manager, or choose the folder with ffmpeg and ffprobe using File → FFmpeg folder. Recording does not require it.')


def probe(path, ffprobe, cancel=None):
    args = [ffprobe, '-v', 'error', '-show_streams', '-show_data', '-show_format', '-of', 'json', str(path)]
    if cancel is None:
        result = run(args, timeout=30)
        if result.returncode:
            raise ValueError(result.stderr[-2000:] or 'Cannot inspect this clip.')
        info = json.loads(result.stdout)
    else:
        from .editor_assets import captured_file
        with tempfile.TemporaryFile() as data:
            captured_file(args, data, cancel, 30)
            data.seek(0)
            info = json.load(data)
    video = next((s for s in info.get('streams', []) if s['codec_type'] == 'video' and not s.get('disposition', {}).get('attached_pic')), None)
    if not video:
        raise ValueError('This file has no video stream.')
    duration = float(info.get('format', {}).get('duration', video.get('duration', 0)))
    if not math.isfinite(duration) or duration <= 0:
        raise ValueError('This clip has no finite duration. Finish recording before opening it.')
    return dict(path=str(Path(path).resolve()), duration=duration, video=video,
                audio=[s for s in info['streams'] if s['codec_type'] == 'audio'])


def audio_rates(path, ffprobe, duration):
    """Each audio stream's real average rate in kb/s, from its packet sizes: silent tracks are only a few kb/s."""
    result = run([ffprobe, '-v', 'error', '-select_streams', 'a', '-show_entries', 'packet=stream_index,size',
                  '-of', 'csv=p=0', str(path)], timeout=30)
    totals = {}
    for line in result.stdout.splitlines():
        index, _, size = line.partition(',')
        if index.isdigit() and size.strip().isdigit():
            totals[int(index)] = totals.get(int(index), 0) + int(size)
    return {index: total * 8 / duration / 1000 for index, total in totals.items()} if result.returncode == 0 else {}


def available_encoders(ffmpeg, cancel=None):
    """Actually encode two frames: listing an encoder does not prove GPU support."""
    available, failures = [], {}
    for label, encoder in ENCODERS.items():
        try:
            args = [ffmpeg, '-v', 'error', '-f', 'lavfi', '-i', 'color=s=1280x720:r=30',
                    '-frames:v', '2', '-c:v', encoder, '-pix_fmt', 'yuv420p', '-f', 'null', '-']
            if cancel is not None:
                if cancel.is_set():
                    raise ValueError('Encoder inspection cancelled.')
                from .editor_assets import captured_file
                with tempfile.TemporaryFile() as output:
                    captured_file(args, output, cancel, 20)
                available.append(label)
                continue
            result = run(args, timeout=20)
            if result.returncode == 0:
                available.append(label)
            else:
                failures[label] = result.stderr[-1200:]
        except (OSError, subprocess.TimeoutExpired, ValueError) as exc:
            if cancel is not None and cancel.is_set():
                raise ValueError('Encoder inspection cancelled.') from exc
            failures[label] = str(exc)
    return available, failures


def source_rate(video):
    """The stream's average frame rate as 'num/den', or None when ffprobe does not know it."""
    for value in (video.get('avg_frame_rate'), video.get('r_frame_rate')):
        try:
            rate = Fraction(value)
        except (TypeError, ValueError, ZeroDivisionError):
            continue
        if 0 < rate <= 1000:
            return f'{rate.numerator}/{rate.denominator}'
    return None


class EncoderProbeCache:
    """Short-lived editor capability checks; manual recheck always bypasses."""
    def __init__(self, inspect):
        self.inspect = inspect
        self.entry = None
        self.lock = threading.Lock()

    @staticmethod
    def key(ffmpeg):
        path = Path(ffmpeg).resolve()
        try:
            stat = path.stat()
            return (str(path), stat.st_size, stat.st_mtime_ns)
        except OSError:
            return (str(path),)

    def cached(self, ffmpeg):
        """The last result for this ffmpeg and whether it is still fresh, or None; never runs the test.
        Lock-free, so opening a clip does not wait behind a background re-test."""
        entry = self.entry
        if not entry or entry[0] != self.key(ffmpeg):
            return None
        labels, errors = entry[2]
        return (list(labels), dict(errors)), time.monotonic() < entry[1]

    def get(self, ffmpeg, force=False):
        key = self.key(ffmpeg)
        with self.lock:
            now = time.monotonic()
            if not force and self.entry and self.entry[0] == key and now < self.entry[1]:
                labels, errors = self.entry[2]
                return list(labels), dict(errors)
            labels, errors = self.inspect(ffmpeg)
            # A busy/unavailable GPU can recover quickly; don't pin failures.
            self.entry = (key, time.monotonic()+(30 if errors else 300), (list(labels), dict(errors)))
            return list(labels), dict(errors)


def normalize_ranges(ranges, duration=None):
    """Sorted, merged (start, end) ranges; empty or reversed ranges are dropped."""
    cleaned = []
    for a, b in ranges:
        a, b = float(a), float(b)
        if duration is not None:
            a, b = max(0.0, a), min(float(duration), b)
        if math.isfinite(a) and math.isfinite(b) and b - a > 1e-6:
            cleaned.append((a, b))
    merged = []
    for a, b in sorted(cleaned):
        if merged and a <= merged[-1][1] + 1e-6:
            merged[-1] = (merged[-1][0], max(merged[-1][1], b))
        else:
            merged.append((a, b))
    return merged


def add_range(ranges, a, b, duration=None):
    return normalize_ranges(list(ranges) + [(a, b)], duration)


def remove_range(ranges, a, b):
    result = []
    for x, y in normalize_ranges(ranges):
        if y <= a or x >= b:
            result.append((x, y))
            continue
        if x < a:
            result.append((x, a))
        if y > b:
            result.append((b, y))
    return normalize_ranges(result)


def keep_only_range(a, b, duration):
    """Mute everything on a track except a..b ("trim" that track)."""
    return normalize_ranges([(0.0, a), (b, duration)], duration)


def mute_filter(ranges, start, end):
    """volume filter silencing source-time ranges inside an export that begins at start."""
    parts = []
    for a, b in normalize_ranges(ranges):
        a, b = max(a, start) - start, min(b, end) - start
        if b - a > 1e-6:
            parts.append(f'between(t,{a:.6f},{b:.6f})')
    return f"volume=0:enable='{'+'.join(parts)}'" if parts else ''


@dataclass
class Edit:
    start: float
    end: float
    encoder: str = 'H.264 (x264)'
    bitrate: int = 20000
    # stream index, title, gain: each remains a separate output track
    audio: list = field(default_factory=list)
    crop: tuple | None = None  # x, y, width, height
    brightness: float = 0.0
    contrast: float = 1.0
    saturation: float = 1.0
    remix: bool = False
    resolution: tuple | None = None
    fps: int = 0
    upscale: bool = False
    # stream index -> muted (start, end) ranges in source seconds; the track keeps its length
    mutes: dict = field(default_factory=dict)
    # HDR sources only: True makes an SDR copy for sharing, False keeps 10-bit HDR
    sdr: bool = True
    # the finished file must stay under this many MB; 0 for no limit. Set bitrate with fitted_bitrate.
    limit_mb: int = 0
    # fill the space around the picture with a blurred copy of it instead of black
    blur: bool = False
    # an .ass subtitle file drawn on the picture; FFmpeg runs in its folder, so its path needs no escaping
    captions: str = ''


LIMIT_KBITS = 8000 * .93  # per MB; the rest covers the container and one second of bitrate above average


def fitted_bitrate(limit_mb, seconds, audio_tracks, highest):
    """The video bitrate (kbps) that keeps this many seconds under limit_mb, at most `highest`."""
    return min(highest, int(limit_mb * LIMIT_KBITS / max(seconds, .1) - 192 * audio_tracks))


def discord_edit(info):
    """The whole clip under Discord's free 20 MB limit, as the editor's Discord preset exports it. One audio track:
    the Mix when there is one, else the tracks that do not repeat each other."""
    tracks = [(a['index'], a.get('tags', {}).get('title', f'Audio {i+1}'), 1.0) for i, a in enumerate(info['audio'])]
    mix = [t for t in tracks if t[1].strip().casefold() == 'mix'][:1]
    doubled = doubled_tracks(title for _, title, _ in tracks)
    audio = mix or [t for t in tracks if t[1].strip().casefold() not in doubled]
    size = (720, 1280) if info['video']['height'] > info['video']['width'] else (1280, 720)
    return Edit(0.0, info['duration'], bitrate=fitted_bitrate(20, info['duration'], min(1, len(audio)), 8000), audio=audio,
                remix=True, resolution=size, fps=30, limit_mb=20)


def centred_crop(aspect, size):
    """The largest even-sized box of this aspect ratio in the middle of the picture, as (x, y, width, height)."""
    (aw, ah), (width, height) = aspect, size
    w, h = (height * aw // ah, height) if width * ah > height * aw else (width, width * ah // aw)
    w, h = w // 2 * 2, h // 2 * 2
    return (width - w) // 4 * 2, (height - h) // 4 * 2, w, h


def is_hdr(video):
    return video.get('color_transfer') in HDR_TRANSFERS


def export_args(info, edit, ffmpeg, destination):
    audio_codec = {'.mp3': 'libmp3lame', '.wav': 'pcm_s16le', '.flac': 'flac', '.m4a': 'aac'}.get(Path(destination).suffix.lower())
    if not (math.isfinite(edit.start) and math.isfinite(edit.end) and 0 <= edit.start < edit.end <= info['duration'] + .001):
        raise ValueError('Choose a start before the end, inside the clip.')
    copy = edit.encoder == COPY and not audio_codec
    if edit.limit_mb and not audio_codec and edit.bitrate < 1000:
        tracks = min(1, len(edit.audio)) if edit.remix else len(edit.audio)
        longest = int(edit.limit_mb * LIMIT_KBITS / (1000 + 192 * tracks))
        raise ValueError(f'This selection is too long for {edit.limit_mb} MB. Trim it to {longest} seconds or less, or choose a larger preset.')
    if not audio_codec and not copy and (edit.encoder not in ENCODERS or not 1000 <= edit.bitrate <= 200000):
        raise ValueError('Choose an available encoder and valid bitrate.')
    blocking = [name for name, active in (
        ('crop (Filters → Reset filters)', edit.crop),
        ('color changes (Filters → Reset filters)', (edit.brightness, edit.contrast, edit.saturation) != (0.0, 1.0, 1.0)),
        ('resolution', edit.resolution), ('FPS', edit.fps), ('upscaling', edit.upscale), ('captions', edit.captions)) if active]
    if copy and blocking:
        raise ValueError('Copy keeps the original video untouched, so it cannot apply your '
                         + ' and '.join(blocking) + '. Reset that, or choose an encoder to re-encode.')
    hdr = is_hdr(info['video']) and not audio_codec and not copy
    keep_hdr = hdr and not edit.sdr
    if keep_hdr and edit.encoder not in HDR_EXPORT_ENCODERS:
        raise ValueError('Keeping HDR needs an AV1 or HEVC encoder. Choose one, or export an SDR copy for sharing.')
    dest, source = Path(destination), Path(info['path'])
    if dest.resolve() == source.resolve() or (dest.exists() and source.exists() and dest.samefile(source)):
        raise ValueError('Export must use a new filename; the original is protected.')
    filters = []
    if edit.crop:
        x, y, w, h = edit.crop
        video = info['video']
        if any(type(v) is not int or v < 0 or v % 2 for v in edit.crop) or min(w, h) < 2 or x+w > video['width'] or y+h > video['height']:
            raise ValueError('Crop must use even pixels and stay inside the source image.')
        filters.append(f'crop={w}:{h}:{x}:{y}')
    if not (-1 <= edit.brightness <= 1 and 0 <= edit.contrast <= 2 and 0 <= edit.saturation <= 2):
        raise ValueError('Invalid color filter values.')
    if edit.resolution:
        if len(edit.resolution) != 2 or any(type(v) is not int or v < 2 or v > 4096 or v % 2 for v in edit.resolution):
            raise ValueError('Export resolution must use even dimensions from 2 to 4096.')
        w, h = edit.resolution
        # Always preserve the selected canvas/aspect ratio. Without explicit
        # opt-in, fit inside BOTH the canvas and original cropped dimensions.
        sw, sh = edit.crop[2:] if edit.crop else (info['video']['width'], info['video']['height'])
        try:
            sar = float(Fraction(info['video'].get('sample_aspect_ratio', '1:1').replace(':', '/')))
            sw *= sar if math.isfinite(sar) and sar > 0 else 1
        except (ValueError, ZeroDivisionError, AttributeError):
            pass
        scale = min(w/sw, h/sh)
        if not (edit.upscale or edit.blur):
            scale = min(1.0, scale)
        fw, fh = max(2, int(sw*scale)//2*2), max(2, int(sh*scale)//2*2)
        if max(w - fw, h - fh) <= 4:
            fw, fh = w, h  # an even-sized 9:16 crop is a pixel off: stretch it rather than leave thin black lines
        if edit.blur:
            bw, bh = max(2, w//12*2), max(2, h//12*2)  # blurring a small copy is fast, and enlarging it blurs it more
            filters.append(f'split[back][front];[back]scale={bw}:{bh}:force_original_aspect_ratio=increase,crop={bw}:{bh},'
                           f'boxblur=4:2,scale={w}:{h},setsar=1[blurred];[front]scale={fw}:{fh}:flags=lanczos,setsar=1[clip];'
                           f'[blurred][clip]overlay=(W-w)/2:(H-h)/2' + (':format=yuv420p10' if hdr else ''))
        else:
            filters += [f'scale={fw}:{fh}:flags=lanczos', 'setsar=1', f'pad={w}:{h}:(ow-iw)/2:(oh-ih)/2']
    if edit.fps not in (0, 24, 30, 60):
        raise ValueError('Choose source FPS, 24, 30 or 60.')
    # After -ss the first frame can land a few ms after 0 s. Signal reads the frame at exactly 0 s for its
    # preview and size, so pad from 0 with copies of the first frame (audio stays in sync).
    if hdr and edit.sdr:
        filters.append(TONEMAP)
    rate = edit.fps or source_rate(info['video'])
    if rate:
        filters.append(f'fps={rate}:start_time=0')
    # eq is 8-bit only, so a kept HDR export skips it unless the colors were changed.
    if not keep_hdr or (edit.brightness, edit.contrast, edit.saturation) != (0.0, 1.0, 1.0):
        filters.append(f'eq=brightness={edit.brightness}:contrast={edit.contrast}:saturation={edit.saturation}')
    if edit.captions:
        filters.append('ass=' + Path(edit.captions).name)
    filters += ['pad=ceil(iw/2)*2:ceil(ih/2)*2', 'format=p010le' if keep_hdr else 'format=yuv420p']
    args = [ffmpeg, '-hide_banner', '-v', 'error', '-nostdin', '-n', '-ss', f'{edit.start:.6f}', '-i', info['path'],
            '-t', f'{edit.end-edit.start:.6f}', '-map', f"0:{info['video']['index']}"]
    if copy:
        # Copied video must start on a keyframe, so it begins at the keyframe before Start.
        # Shifting every stream by the same offset keeps re-encoded audio in sync.
        args += ['-c:v', 'copy', '-avoid_negative_ts', 'make_zero']
    else:
        args += ['-vf', ','.join(filters), '-c:v', ENCODERS.get(edit.encoder, 'libx264'), '-b:v', f'{edit.bitrate}k']
        if edit.limit_mb:
            args += ['-maxrate', f'{edit.bitrate}k', '-bufsize', f'{edit.bitrate}k']  # never far above the average
        if keep_hdr:
            args += ['-color_primaries', 'bt2020', '-color_trc', 'smpte2084', '-colorspace', 'bt2020nc']
            if edit.encoder == 'HEVC (AMF)':
                args += ['-profile:v', 'main10']
        elif hdr:
            args += ['-color_primaries', 'bt709', '-color_trc', 'bt709', '-colorspace', 'bt709']
    indexes = {s['index'] for s in info['audio']}
    if audio_codec:
        if not edit.audio:
            raise ValueError('Select an audio track to export.')
        if len(edit.audio) > 1 and not edit.remix:
            raise ValueError('Audio exports need one track. Select one track or enable combining audio tracks.')
        args = [ffmpeg, '-hide_banner', '-v', 'error', '-nostdin', '-n', '-ss', f'{edit.start:.6f}', '-i', info['path'],
                '-t', f'{edit.end-edit.start:.6f}', '-vn']
    if not audio_codec and not copy and ENCODERS[edit.encoder].endswith('_amf'):
        args += ['-rc', 'cbr']
    seen = set()
    if edit.remix and len(edit.audio) > 1 and any(title.strip().casefold() == 'mix' for _, title, _ in edit.audio):
        raise ValueError('Uncheck the existing Mix track before combining isolated tracks; otherwise audio is doubled.')
    if edit.remix and 'desktop' in doubled_tracks(title for _, title, _ in edit.audio):
        raise ValueError('Desktop already contains the game and every app. Uncheck Desktop, or the Game and app tracks, '
                         'before combining tracks; otherwise they are doubled.')
    mix_filters = []
    for ranges in (edit.mutes or {}).values():
        if any(not (math.isfinite(a) and math.isfinite(b) and 0 <= a < b <= info['duration'] + .001) for a, b in ranges):
            raise ValueError('Muted audio ranges must lie inside the clip.')
    for i, (index, title, gain) in enumerate(edit.audio):
        if index not in indexes or index in seen or not math.isfinite(gain) or not 0 <= gain <= 2:
            raise ValueError('Invalid audio track or volume.')
        seen.add(index)
        mutes = mute_filter((edit.mutes or {}).get(index, ()), edit.start, edit.end)
        chain = ','.join(f for f in (f'volume={gain}', mutes) if f)
        if edit.remix:
            mix_filters.append(f'[0:{index}]{chain}[audio{i}]')
        else:
            args += ['-map', f'0:{index}']
            if copy and gain == 1 and not mutes:
                args += [f'-c:a:{i}', 'copy']
            else:
                args += [f'-filter:a:{i}', chain]
                if copy:
                    args += [f'-c:a:{i}', 'aac', f'-b:a:{i}', '192k']
            args += [f'-metadata:s:a:{i}', f'title={title}', f'-disposition:a:{i}', 'default' if i == 0 else '0']
    if edit.remix and edit.audio:
        inputs = ''.join(f'[audio{i}]' for i in range(len(edit.audio)))
        mix_filters.append(f'{inputs}amix=inputs={len(edit.audio)}:normalize=0:dropout_transition=0,alimiter=limit=0.98:level=false:latency=true[remix]')
        args += ['-filter_complex', ';'.join(mix_filters), '-map', '[remix]', '-metadata:s:a:0', 'title=Remix', '-disposition:a:0', 'default']
    if not copy:
        args += ['-c:a', audio_codec or 'aac']
        if audio_codec not in ('pcm_s16le', 'flac'):
            args += ['-b:a', '192k']
    elif edit.remix and edit.audio:
        args += ['-c:a:0', 'aac', '-b:a:0', '192k']
    args += ['-map_metadata', '-1', '-map_chapters', '-1', '-progress', 'pipe:1', '-nostats']
    if Path(destination).suffix.lower() == '.mp4':
        args += ['-movflags', '+faststart']
    return args + [str(destination)]


def file_identity(path):
    stat = Path(path).stat()
    return (stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtime_ns, stat.st_ctime_ns)


def run_ffmpeg(args, duration, cancel, progress, cancelled, failed, cwd=None):
    """Run an FFmpeg command that writes -progress to stdout, reporting 0-99% of `duration` seconds.
    Cancelling stops FFmpeg and raises ValueError(cancelled); a failure raises FFmpeg's error text, or `failed`."""
    with tempfile.TemporaryFile() as errors:
        process = subprocess.Popen(args, stdout=subprocess.PIPE, stderr=errors, text=True, cwd=cwd,
                                   creationflags=subprocess.CREATE_NO_WINDOW if os.name == 'nt' else 0)
        def read_progress():
            for line in process.stdout:
                if line.startswith('out_time_us='):
                    try:
                        progress(min(99, max(0, int(float(line.split('=')[1]) / (duration * 10000)))))
                    except ValueError:
                        pass
        reader = threading.Thread(target=read_progress, daemon=True)
        reader.start()
        try:
            while process.poll() is None:
                if cancel.wait(.1):
                    process.terminate()
                    try:
                        process.wait(3)
                    except subprocess.TimeoutExpired:
                        process.kill()
                    break
            process.wait()
            reader.join(3)
            if cancel.is_set():
                raise ValueError(cancelled)
            if process.returncode:
                errors.seek(0)
                raise ValueError(errors.read().decode('utf-8', 'replace')[-3000:] or failed)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            reader.join(3)
            process.stdout.close()


def publish_new(partial, target):
    """Give a finished file its final name, never replacing another file. A hard link does both in one step;
    exFAT and FAT32 drives have none, so there the file is moved instead."""
    try:
        os.link(partial, target)
    except FileExistsError:
        raise
    except OSError:
        if os.path.lexists(target):  # on Windows the move itself refuses too
            raise FileExistsError(f'{target} already exists.') from None
        os.rename(partial, target)


def export_clip(info, edit, ffmpeg, target, cancel=None, progress=None, *, overwrite=False, expected_target=None):
    target = Path(target).resolve()
    if target.suffix.lower() not in ('.mkv', '.mp4', '.mp3', '.wav', '.flac', '.m4a'):
        raise ValueError('Choose an MKV, MP4, MP3, WAV, FLAC or M4A filename.')
    if target.exists() and not overwrite:
        raise ValueError('That file already exists. Confirm replacement or choose a new filename.')
    approved = expected_target
    if overwrite:
        current = file_identity(target) if target.exists() else None
        if approved is None:
            approved = current
        if current is None or current != approved:
            raise ValueError('The destination changed since confirmation. Export again to confirm the current file.')
    export_args(info, edit, ffmpeg, target)  # validate before allocating files
    cancel = cancel or threading.Event()
    target.parent.mkdir(parents=True, exist_ok=True)
    # Private sibling directory keeps promotion on the same filesystem.
    with tempfile.TemporaryDirectory(prefix='.clipnest-export-', dir=target.parent) as temp:
        partial = Path(temp) / target.name
        run_ffmpeg(export_args(info, edit, ffmpeg, partial), edit.end-edit.start, cancel, progress or (lambda percent: None),
                   'Export cancelled. Original unchanged.', 'Export failed.', str(Path(edit.captions).parent) if edit.captions else None)
        if not partial.exists() or partial.stat().st_size == 0:
            raise ValueError('Export failed.')
        # A confirmed replacement is published only after successful encoding.
        # Unconfirmed new destinations retain exclusive no-overwrite publication.
        try:
            if overwrite:
                export_args(info, edit, ffmpeg, target)  # recheck source identity before replacement
                if not target.exists() or file_identity(target) != approved:
                    raise ValueError('The destination changed during export. It was not replaced.')
                os.replace(partial, target)
            else:
                publish_new(partial, target)
        except OSError as exc:
            raise ValueError(f'Cannot publish export safely. Choose a new name or another folder. {exc}') from exc
        if progress:
            progress(100)
    return str(target)


def estimated_size(edit, info=None):
    if edit.encoder == COPY and info:
        # Copy keeps the source bitrate; the keyframe pre-roll adds a little.
        try:
            return os.path.getsize(info['path']) * max(0, edit.end-edit.start) / info['duration']
        except (OSError, KeyError, ZeroDivisionError):
            return 0
    # Exports re-encode audio at 192 kb/s, but a silent track comes out at a few kb/s, as it was recorded.
    rates = (info or {}).get('audio_kbps', {})
    kbps = [min(192, rates.get(track[0], 192)) for track in edit.audio]
    audio = (max(kbps) if edit.remix else sum(kbps)) if kbps else 0
    return max(0, edit.end-edit.start) * (edit.bitrate + audio) * 1000/8


class ExportETA:
    """Smoothed throughput from FFmpeg's encoded media progress."""
    def __init__(self):
        import time
        self.clock = time.monotonic
        self.reset()

    def reset(self):
        self.started = self.previous = self.clock()
        self.percent = 0
        self.rate = None

    def update(self, percent):
        now = self.clock()
        elapsed = now-self.previous
        if percent > self.percent and elapsed > 0:
            rate = (percent-self.percent)/elapsed
            self.rate = rate if self.rate is None else .25*rate + .75*self.rate
            self.percent, self.previous = percent, now
        if now-self.started < 2 or not self.rate or percent <= 0:
            return None
        return max(0, (100-percent)/self.rate)
