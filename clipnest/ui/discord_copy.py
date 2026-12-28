"""Copy for Discord: make a small copy of a clip in the background and put the file on the clipboard, ready to paste."""
from pathlib import Path
import shutil
import tempfile
import time

from PySide6.QtCore import QMimeData, QObject, QUrl, Slot
from PySide6.QtWidgets import QApplication

from ..clips.media import discord_edit, export_clip, probe
from ..config import DATA
from .editor import Job
from .gallery import gallery_tools

KEEP_SECONDS = 86400  # the clipboard only points at the file, so a copy must outlive the paste


def copy_file(path):
    """Put the file itself on the clipboard, as Ctrl+C in a folder does."""
    data = QMimeData()
    data.setUrls([QUrl.fromLocalFile(str(path))])
    QApplication.clipboard().setMimeData(data)


def copy_work(path, ffmpeg, ffprobe):
    """A Job action that makes the small copy and returns its path. Copies older than a day are removed first."""
    def run(job):
        folder = DATA / 'discord'
        folder.mkdir(parents=True, exist_ok=True)
        for old in folder.iterdir():
            if time.time() - old.stat().st_mtime > KEEP_SECONDS:
                shutil.rmtree(old, ignore_errors=True)
        info = probe(path, ffprobe, job.cancel)
        target = Path(tempfile.mkdtemp(dir=folder)) / (Path(path).stem + '.mp4')
        return export_clip(info, discord_edit(info), ffmpeg, target, job.cancel, job.progress.emit)
    return run


class CopyResult(QObject):
    """Receives the job's result on the main thread, where the clipboard lives: a child of the job."""
    def __init__(self, job, notify):
        super().__init__(job)
        self.notify = notify
        job.result.connect(self.made)
        job.failed.connect(self.failed)

    @Slot(object)
    def made(self, path):
        copy_file(path)
        megabytes = Path(path).stat().st_size / 1e6
        self.notify(dict(title='Copied for Discord', detail=f'{megabytes:.1f} MB. Press Ctrl+V in a chat.', sound=True, tone='saved'))

    @Slot(str)
    def failed(self, text):
        self.notify(dict(title='Not copied for Discord', detail=text, tone='error'))


def start_copy(path, host):
    """The main window owns the work, as for Combine, so it carries on while the user browses other clips."""
    owner = host
    while owner is not None and not hasattr(owner, 'capture_notice'):
        owner = owner.parent()
    window = owner or host
    notify = owner.capture_notice if owner is not None else (lambda notice: None)
    if any(job.isRunning() for job in window.findChildren(Job, 'discord')):
        notify(dict(title='Already copying a clip', detail='Wait for the current copy to finish.', tone='error'))
        return None
    ffmpeg, ffprobe = gallery_tools()
    if not ffmpeg:
        notify(dict(title='Not copied for Discord', detail='Set File → FFmpeg folder in the editor first.', tone='error'))
        return None
    job = Job(copy_work(path, ffmpeg, ffprobe), window)
    job.setObjectName('discord')
    CopyResult(job, notify)
    job.finished.connect(job.deleteLater)
    notify(dict(title='Copying for Discord', detail='Making a copy under 20 MB'))
    job.start()
    return job
