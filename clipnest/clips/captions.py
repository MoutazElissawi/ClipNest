"""Auto captions: whisper.cpp turns the voices in a clip into words on this PC, and FFmpeg draws them on the export."""
from dataclasses import replace
import hashlib
import json
import math
import os
from pathlib import Path
import shutil
import tempfile
import urllib.request
import wave

from ..config import DATA
from .editor_assets import captured_file
from .media import COPY, export_clip, is_hdr, mute_filter

# Pinned to one commit of the whisper.cpp model repository. 190 MB, any language.
MODEL = 'ggml-small-q5_1.bin'
MODEL_URL = f'https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/{MODEL}'
MODEL_SHA256 = 'ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb'
VOICES = {'microphone', 'discord'}  # track titles with people talking, rather than a game's characters or a song
QUIET = 0.003  # -50 dB: below this nobody is talking


def whisper_tool():
    """whisper-cli from the installer or the Linux package, else from PATH; None when there is none."""
    bundled = Path(__file__).resolve().parents[2] / 'tools/whisper' / ('whisper-cli.exe' if os.name == 'nt' else 'whisper-cli')
    return str(bundled) if bundled.is_file() else shutil.which('whisper-cli')


def model_ready():
    return (DATA / 'captions' / MODEL).is_file()  # only a checked download gets this name


def download_model(cancel, progress):
    folder = DATA / 'captions'
    folder.mkdir(parents=True, exist_ok=True)
    partial = folder / (MODEL + '.part')
    digest = hashlib.sha256()
    try:
        with urllib.request.urlopen(MODEL_URL, timeout=60) as source, open(partial, 'wb') as out:
            total, done = int(source.headers.get('Content-Length') or 0), 0
            while chunk := source.read(1 << 20):
                if cancel.is_set():
                    raise ValueError('Download cancelled.')
                out.write(chunk)
                digest.update(chunk)
                done += len(chunk)
                progress(min(99, done * 100 // total) if total else 0)
        if digest.hexdigest() != MODEL_SHA256:
            raise ValueError('The speech model did not match its published checksum. Try again.')
        partial.replace(folder / MODEL)
        progress(100)
    except OSError as exc:
        raise ValueError(f'The speech model could not be downloaded: {exc}') from exc
    finally:
        partial.unlink(missing_ok=True)


def speech_tracks(info, edit):
    """The stream indexes to listen to: the voices that can be heard in the export, else every track in it."""
    titles = {a['index']: a.get('tags', {}).get('title', '').strip().casefold() for a in info['audio']}
    heard = [index for index, _, gain in edit.audio if gain > 0]
    if any(titles.get(index) == 'mix' for index in heard):
        heard += [index for index in titles if index not in heard]  # Mix holds every track
    return sorted(index for index in heard if titles.get(index) in VOICES) or [index for index, _, gain in edit.audio if gain > 0]


def words(raw):
    """(word, seconds) pairs from whisper-cli's full JSON. One letter of a word can be split over two tokens, so the
    bytes are read one by one (Latin-1) and turned into text only once a word is whole."""
    found = []
    for segment in json.loads(raw.decode('latin-1'))['transcription']:
        for token in segment['tokens']:
            text = token['text']
            if text.startswith('[_') or token.get('t_dtw', -1) < 0:
                continue
            # A space starts a word; the length keeps languages without spaces from becoming one endless word.
            if found and not text.startswith(' ') and len(found[-1][0]) < 60:
                found[-1][0] += text
            else:
                found.append([text, token['t_dtw'] / 100])
    whole = [(text.encode('latin-1').decode('utf-8', 'replace').strip(), at) for text, at in found]
    return [(text, at) for text, at in whole if text]


def audible(spoken, path):
    """Without the words whisper invents for silence, such as "Thank you for watching!"."""
    import numpy as np
    with wave.open(str(path), 'rb') as sound:
        rate = sound.getframerate()
        samples = np.frombuffer(sound.readframes(sound.getnframes()), dtype='<i2') / 32768
    loud = lambda part: len(part) and float(np.sqrt(np.mean(np.square(part)))) > QUIET
    return [(text, at) for text, at in spoken if loud(samples[max(0, int((at - .3) * rate)):int((at + .2) * rate)])]


def phrases(spoken, letters):
    """(start, end, text): a new phrase after a sentence or a pause. A sentence longer than `letters` is split into
    parts of about the same length, so no single word is left over at the end."""
    sentences = []
    for text, at in spoken:
        if sentences and at - sentences[-1][-1][1] < .8 and sentences[-1][-1][0][-1] not in '.!?؟。':
            sentences[-1].append((text, at))
        else:
            sentences.append([(text, at)])
    groups = []
    for sentence in sentences:
        length = len(' '.join(w for w, _ in sentence))
        part = length / math.ceil(length / letters)
        groups.append([])
        for word in sentence:
            size = len(' '.join(w for w, _ in groups[-1] + [word]))
            if groups[-1] and (size > letters or size - len(word[0]) / 2 > part):
                groups.append([])
            groups[-1].append(word)
    starts = [max(0.0, group[0][1] - .12) for group in groups] + [float('inf')]
    return [(start, min(group[-1][1] + .7, following), ' '.join(w for w, _ in group))
            for group, start, following in zip(groups, starts, starts[1:])]


def subtitles(timed, size, hdr=False):
    """An ASS file for a picture of this size: bold white with a black outline. Vertical videos keep the captions above
    the buttons TikTok and Shorts draw. White is dimmed for HDR, where full white is as bright as the screen gets."""
    width, height = size
    tall = height > width
    text = round(min(width, height) * .065)
    white = '&H00949494' if hdr else '&H00FFFFFF'
    clock = lambda s: f'{int(s // 3600)}:{int(s // 60) % 60:02}:{s % 60:05.2f}'
    lines = ['[Script Info]', 'ScriptType: v4.00+', f'PlayResX: {width}', f'PlayResY: {height}', 'WrapStyle: 0', '', '[V4+ Styles]',
             'Format: Name, Fontname, Fontsize, PrimaryColour, OutlineColour, BackColour, Bold, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding',
             f'Style: Caption,Segoe UI,{text},{white},&H00000000,&H00000000,-1,1,{max(2, text // 14)},0,2,{width // 15},{width // 15},{round(height * (.24 if tall else .08))},1',
             '', '[Events]', 'Format: Layer, Start, End, Style, Text']
    clean = lambda words: words.replace('\\', '/').replace('{', '(').replace('}', ')').replace('\n', ' ')
    return '\n'.join(lines + [f'Dialogue: 0,{clock(a)},{clock(b)},Caption,{clean(words)}' for a, b, words in timed]) + '\n'


def captioned_export(info, edit, ffmpeg, target, cancel, progress, **options):
    """export_clip with the clip's speech drawn on the picture. A clip nobody talks in is exported without captions."""
    tracks, tool = speech_tracks(info, edit), whisper_tool()
    if not tool:
        raise ValueError('The caption tool (whisper-cli) is missing. The ClipNest download includes it.')
    if edit.encoder == COPY:
        raise ValueError('Copy keeps the original video untouched, so it cannot add captions. Choose an encoder.')
    if not tracks:
        return export_clip(info, edit, ffmpeg, target, cancel, progress, **options)
    # Next to the model, so whisper gets plain relative names: it cannot open every path a Windows user name can make.
    with tempfile.TemporaryDirectory(prefix='work-', dir=DATA / 'captions') as work:
        work = Path(work)
        chain = [f"[0:{index}]{mute_filter(edit.mutes.get(index, ()), edit.start, edit.end) or 'anull'}[v{i}]" for i, index in enumerate(tracks)]
        mix = ''.join(f'[v{i}]' for i in range(len(tracks))) + f'amix=inputs={len(tracks)}:normalize=0[voices]'
        run = lambda args, out, seconds, cwd=None: captured_file(args, out, cancel, seconds, cwd)
        with tempfile.TemporaryFile() as nothing:
            run([ffmpeg, '-v', 'error', '-nostdin', '-ss', f'{edit.start:.6f}', '-t', f'{edit.end - edit.start:.6f}', '-i', info['path'],
                 '-filter_complex', ';'.join(chain + [mix]), '-map', '[voices]', '-ac', '1', '-ar', '16000', '-c:a', 'pcm_s16le', str(work / 'voices.wav')],
                nothing, 600)
            run([tool, '-m', f'../{MODEL}', '-f', 'voices.wav', '-l', 'auto', '-sns', '-nf', '-np', '-nfa', '-dtw', 'small', '-ojf', '-of', 'words'],
                nothing, 3600, work)
        video = info['video']
        size = edit.resolution or (edit.crop[2:] if edit.crop else (video['width'], video['height']))
        timed = phrases(audible(words((work / 'words.json').read_bytes()), work / 'voices.wav'), 24 if size[1] > size[0] else 36)
        if timed:
            (work / 'captions.ass').write_text(subtitles(timed, size, is_hdr(video) and not edit.sdr), encoding='utf-8')
            edit = replace(edit, captions=str(work / 'captions.ass'))
        return export_clip(info, edit, ffmpeg, target, cancel, progress, **options)
