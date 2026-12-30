from __future__ import annotations

import copy
import json
import logging
from pathlib import Path
import queue
import re
import threading
import time
import uuid

from PySide6.QtCore import QThread, Signal
from PySide6.QtMultimedia import QMediaDevices

from .catalog import Catalog, archive_file, foreground
from ..config import DATA, ENGINE, GAME_TRACK, SETTINGS, atomic_json, track_layout, validate
from .. import platforms
from . import fullscreen
from .native_client import NativeClient, NativeError as ObsError

log = logging.getLogger("clipnest")
SCENE, SCREEN, DESKTOP, MIC = "Capture", "CN Screen", "CN Desktop", "CN Microphone"
APP_AUDIO = "CN App Audio"
GAME_AUDIO = "CN Game Audio"
APP_TRACK = "CN App Track {}"  # one per chosen app in the "one track per app" layout
GAME_LAYER = "CN Game Layer"


def input_kind(kinds, prefix, default=None):
    """Newest registered OBS source id for prefix (e.g. game_capture or game_capture_v2)."""
    return next((k for k in reversed(kinds) if k == prefix or k.startswith(prefix + "_v")), default)


def placement(x, y, width, height):
    """Scene-item transform that fits a source into a rectangle of the canvas."""
    return {"positionX": x, "positionY": y, "alignment": 5, "boundsType": "OBS_BOUNDS_SCALE_INNER",
            "boundsAlignment": 0, "boundsWidth": width, "boundsHeight": height}
GAME_LAYER_SETTINGS = {"capture_mode": "any_fullscreen", "capture_cursor": True, "anti_cheat_hook": True,
                       "capture_audio": False, "allow_transparency": False}
# Games only: one hook that follows the focused game and never shows another window.
GAME_CAPTURE_SETTINGS = {"capture_mode": "window", "window": "", "priority": 2, "capture_cursor": True,
                         "anti_cheat_hook": True, "capture_audio": False, "allow_transparency": False}
# Settings the GUI uses on its own; changing only these never restarts capture.
LIVE_SETTINGS = {"replay_key", "record_key", "ptt_key", "mic_mode", "mic_volume", "notifications_enabled",
                 "notification_corner", "notification_seconds", "notification_style", "notification_screen", "ui_theme", "glass_tint",
                 "theme_file", "storage_limit_gb", "export_sound", "games", "guess_fullscreen_games",
                 "launch_at_login", "auto_replay", "close_to_tray"}
# A classic save names its file after the request: Replay_<session>-<n>_<time>.mkv.
REPLAY_REQUEST = re.compile(r'^Replay_([0-9a-z]+-[0-9]+)_')
# After a long GUI stall, output frame counts are compared this many seconds apart.
HEALTH_SAMPLE_SECONDS = 2
# SystemEvents' reason for WM_DISPLAYCHANGE, which fullscreen games cause on Alt-Tab.
DISPLAY_CHANGED = "Display configuration changed"
AUTO_START_RETRY_SECONDS = 5
RECOVERY_RETRIES = 3  # after a GPU hang the killed host can hold its files for several seconds
LOST_RESTART_SECONDS = 60  # a recorder that dies again this soon stays stopped
ENDED_BY_WINDOWS = 0x40010004  # exit code of a process Windows closes while shutting down
RECOVERY_FAILED = ('Replay is not running', 'ClipNest could not restart the recorder. Press Start engine to try again.', 'error')
AUTO_START_RETRIES = 6  # about half a minute for devices to appear after sign-in
JOURNAL = DATA / "pending.json"
POLL_SECONDS = .8  # recorder status
FOCUS_SECONDS = .2  # the focused game, for the game layer and Games only
WAKE = "wake"  # queued by the recorder's reader and the replay worker when something arrives


def track_flags(tracks):
    """OBS's per-track switches for a source recording to `tracks` (1-6)."""
    return {str(i): i in tracks for i in range(1, 7)}


class Engine(QThread):
    state = Signal(dict)
    devices = Signal(dict)
    message = Signal(str)
    error = Signal(str)
    saved = Signal(str)
    notification = Signal(dict)
    meters = Signal(dict)
    applied = Signal(dict)
    shutdown_done = Signal(bool)

    def __init__(self, settings):
        super().__init__()
        self.settings = copy.deepcopy(settings)
        self.commands = queue.Queue()
        self.rpc = None
        self.retiring_clients = []
        self.running = True
        self.shutting_down = False
        self.shutdown_started = None
        self.shutdown_failures = 0
        self.catalog = Catalog(self.settings["games"])
        self.catalog.guess_fullscreen = bool(self.settings.get("guess_fullscreen_games"))
        self.recording = False
        self.replay = False
        self.announced_active = {'record': False, 'replay': False}
        self.expected_stops = set()
        self.failed_outputs = set()
        self.record_context = None
        self.pending_replays = {}  # request id -> save context, until its file is filed
        self.session = 's0'  # one id per recorder session, part of every request id
        self.save_count = 0
        self.processed = set()
        self.muted = None
        self.meter_levels = {}
        self.last_meter = 0
        self.meters_shown = False  # the window shows the meters; the recorder only measures then
        self.last_poll = 0
        self.continuous = None
        self.replay_started = None
        self.archive_retry = []
        self.next_retry = 0
        self.recovery_intent = None
        self.last_lost_restart = float('-inf')
        self.capture_missing_since = None
        self.last_health_recovery = 0.0
        self.system_suspended = False
        self.game_layer_on = None
        self.game_layer_device = None
        self.last_layer_check = 0.0
        self.last_layer_window = None
        self.last_layer_reset = 0.0
        self.stitch = None
        self.layer_rects = {}
        self.layer_placed = None
        self.layer_hooked = False  # OBS hooks while the layer's scene item is visible
        self.layer_hwnd = None  # the hiding window the hook is for
        self.game_visible = None  # None outside Games only
        self.game_audio = False  # Games only option: the game's audio replaces system output
        self.game_track = False  # the game's audio also gets its own track (Games only option, or One track per app)
        self.game_target = None
        self.game_key = None
        self.focused = (None, None)
        if JOURNAL.exists():
            try:
                data = json.loads(JOURNAL.read_text())
                self.record_context = data.get("record")
                replays = data.get("replays")
                self.pending_replays = replays if isinstance(replays, dict) else (
                    {"legacy": data["replay"]} if data.get("replay") else {})
            except (OSError, ValueError):
                log.exception("Could not read pending-save journal")

    def submit(self, command, data=None):
        if command == "shutdown":
            self.begin_shutdown()
        if not self.shutting_down or command == "shutdown":
            self.commands.put((command, data))

    def wake(self):
        self.commands.put((WAKE, None))

    def next_wait(self):
        """Seconds until the next periodic check, or None to sleep until a command or a wake."""
        if not self.rpc:
            return None
        due = [self.last_poll + POLL_SECONDS]
        if self.game_layer_on is not None or self.game_visible is not None or self.game_track:
            due.append(self.last_layer_check + FOCUS_SECONDS)
        if self.archive_retry:
            due.append(self.next_retry)
        return max(0, min(due) - time.monotonic() + .005)  # Windows timeouts can end a little early

    def begin_shutdown(self):
        self.shutting_down = True
        if self.shutdown_started is None:
            self.shutdown_started = time.monotonic()
        elapsed = time.monotonic()-self.shutdown_started
        for client in [self.rpc, *list(self.retiring_clients)]:
            if client is not None and hasattr(client, 'begin_shutdown'):
                client.begin_shutdown(timeout=max(.01, 20-elapsed))
        if self.continuous is not None and hasattr(self.continuous, 'begin_shutdown'):
            self.continuous.begin_shutdown(timeout=max(.01, 25-elapsed))

    def finish_shutdown(self):
        jobs, self.archive_retry = self.archive_retry, []
        for path, ctx, kind, _ in jobs:
            self.finish_file(path, ctx, kind, 10)
        self.recording = self.replay = False
        self.state.emit({"connected": False})
        self.running = False
        self.shutdown_done.emit(True)

    def abort_shutdown(self):
        """Last-resort cleanup after bounded retries; never resume capture."""
        for client in [self.rpc, *list(self.retiring_clients)]:
            if client is None:
                continue
            try:
                client.force_stop()
                client.disconnect()
            except Exception:
                log.exception('Could not complete native recorder cleanup')
        self.rpc = None
        self.retiring_clients.clear()
        if self.continuous is not None:
            try:
                self.continuous.abort()
                self.continuous.close()
                self.drain_continuous()
            except Exception:
                log.exception('Replay cache retained after interrupted cleanup')
            self.continuous = None
        self.message.emit('Closing after a recorder timeout. Unfinished files remain in _Unsorted; check recorder logs.')
        self.finish_shutdown()

    def shutdown_failed(self, exc):
        log.exception('Shutdown still finishing')
        self.shutdown_failures += 1
        if self.shutdown_failures >= 3 or time.monotonic()-self.shutdown_started >= 28:
            self.abort_shutdown()
        else:
            self.message.emit(f'Still closing the recorder: {exc}')
            self.msleep(250)

    @property
    def pending_replay(self):
        """The newest replay save still waiting for its file, or None. Timed-out saves keep
        their own entry so a late file still lands in its game's folder."""
        waiting = [c for c in self.pending_replays.values() if not c.get('timed_out')]
        return waiting[-1] if waiting else None

    @pending_replay.setter
    def pending_replay(self, context):
        if context is None:
            self.pending_replays.clear()
        else:
            self.pending_replays[context.setdefault('request', self.new_request())] = context

    def new_request(self):
        self.save_count += 1
        return f'{self.session}-{self.save_count}'

    def journal(self):
        atomic_json(JOURNAL, {"record": self.record_context, "replay": self.pending_replay,
                              "replays": self.pending_replays})

    def run(self):
        try:
            self.catalog.discover()
        except Exception:
            log.exception("Game discovery failed")
        while self.running:
            if self.shutting_down:
                try:
                    self.handle("shutdown", None)
                except Exception as exc:
                    self.shutdown_failed(exc)
                continue
            try:
                command, data = self.commands.get(timeout=self.next_wait())
            except queue.Empty:
                command = None
            if command and command != WAKE:
                try:
                    self.handle(command, data)
                except Exception as exc:
                    log.exception("Command failed: %s", command)
                    if command == "shutdown":
                        self.shutdown_failed(exc)
                        continue
                    self.expected_stops.clear()
                    self.error.emit(str(exc))
            if self.shutting_down:
                continue
            self.drain_continuous()
            if self.rpc:
                try:
                    self.rpc.pump()
                    now = time.monotonic()
                    if now - self.last_poll >= POLL_SECONDS:
                        self.poll()
                        self.last_poll = now
                    if now - self.last_layer_check >= FOCUS_SECONDS:
                        self.last_layer_check = now
                        self.update_game_layer()
                        self.update_game_capture()
                    if self.archive_retry and now >= self.next_retry:
                        jobs, self.archive_retry = self.archive_retry, []
                        for path, ctx, kind, attempts in jobs:
                            self.finish_file(path, ctx, kind, attempts)
                        self.next_retry = now + 1
                except Exception as exc:
                    log.exception("Recorder connection failed")
                    active = [name for name, active in (('record', self.recording), ('replay', self.replay))
                              if active or self.announced_active[name]]
                    if active:
                        self.notify('Capture stopped unexpectedly', 'Recorder connection lost. Check recorder logs.', 'error')
                        self.failed_outputs.update(active)
                        self.announced_active = {'record': False, 'replay': False}
                    else:
                        self.notify('Recorder disconnected', 'The recorder connection was lost. Check recorder logs.', 'error')
                    code = self.rpc.process.returncode
                    self.drop_client()
                    self.error.emit(f"Native recorder connection lost: {exc}. Check _Unsorted for completed files and native-engine.log for details.")
                    self.restart_lost_recorder(active, code)

    def restart_lost_recorder(self, active, code):
        """Bring back a recorder that died while capturing. Without this, replay stayed off until someone noticed."""
        now = time.monotonic()
        if not active or code == ENDED_BY_WINDOWS or now - self.last_lost_restart < LOST_RESTART_SECONDS:
            return
        self.last_lost_restart = now
        self.recovery_intent = {name: name in active for name in ('record', 'replay')}
        self.submit('retry_recovery', ('The recorder stopped', RECOVERY_RETRIES))

    def drop_client(self):
        """Disconnect a failed recorder; one that will not exit stays tracked until shutdown."""
        old, self.rpc = self.rpc, None
        try:
            old.disconnect()
        except Exception as cleanup_error:
            self.retiring_clients.append(old)
            self.error.emit(str(cleanup_error))
        self.state.emit({"connected": False})

    def drain_continuous(self):
        if self.continuous is None:
            return
        while True:
            try:
                kind, value, context, gap = self.continuous.results.get_nowait()
            except queue.Empty:
                return
            if kind == "saved":
                self.finish_file(value, context, "Replay")
                if gap:  # only a damaged interval; normal rollover of old footage is expected
                    self.message.emit("A replay segment failed before this save, so the footage around it is missing from this clip. The damaged part was kept in _Unsorted/_ReplayCache.")
            else:
                self.error.emit("Continuous replay: " + value + ". Cache segments are retained under _Unsorted/_ReplayCache.")
                if context and kind != 'aborted' and not self.shutting_down:
                    self.pending_replays.pop(context.get('request', 'legacy'), None)
                    self.journal()

    def prepare_continuous(self):
        if self.continuous is not None:
            self.continuous.close()
        from ..clips.media import tools_path
        from .replay import ContinuousReplay
        try:
            prefs = json.loads((DATA / "editor.json").read_text(encoding="utf-8"))
        except (OSError, ValueError):
            prefs = {}
        ffmpeg, ffprobe = tools_path(prefs.get("ffmpeg_folder", ""))
        self.continuous = ContinuousReplay(ffmpeg, ffprobe, Path(self.settings["output"])/"_Unsorted",
                                           self.settings["replay_seconds"], wake=self.wake)

    def call(self, method, **args):
        if not self.rpc:
            raise RuntimeError("Click Start engine first.")
        return self.rpc.call(method, **args)

    def capture_app(self):
        if self.settings.get("capture_target") == "games" and self.game_target:
            # Clips belong to the hooked game even when saved from another app.
            return dict(self.game_target["app"])
        if self.settings.get("capture_target") in ("window", "game"):
            return self.catalog.window_app(self.settings.get("window_value", ""))
        return self.catalog.poll()

    def context(self, replay=False):
        app = self.capture_app()
        if replay and self.settings.get('capture_target', 'display') in ('display', 'displays') and hasattr(self.catalog, 'replay_app'):
            seconds = self.settings.get('replay_seconds', 90)
            if self.replay_started is not None:
                seconds = min(seconds, max(0, time.monotonic() - self.replay_started))
            app = self.catalog.replay_app(seconds)
        context = {"output": self.settings["output"], "category": app["category"], "requested": time.time()}
        log.info("Save context pid=%s name=%r exe=%r category=%r requested=%s", app.get("pid"),
                 app.get("name"), app.get("exe"), context["category"], context["requested"])
        log.info("Save capture target=%s display=%r configured_method=%s window=%r title=%r replay=%s",
                 self.settings.get('capture_target', 'display'), self.settings.get('monitor_value'),
                 self.settings.get('window_method' if self.settings.get('capture_target') == 'window' else 'capture_method'),
                 self.settings.get('window_value'), app.get('title'), replay)
        if self.game_layer_on is not None:
            window, hook = self.last_layer_window or {}, self.game_layer_state() or {}
            log.info("Save game layer drawn=%s hooked=%s hooked_exe=%r hooked_size=%s foreground_fullscreen=%s foreground_monitor=%r capture_monitor=%r display_affinity=%s",
                     self.game_layer_on, hook.get('hooked'), hook.get('executable'), hook.get('size'), window.get('fullscreen'),
                     window.get('device'), self.game_layer_device, window.get('affinity'))
        if self.game_visible is not None:
            hook = self.game_layer_state(SCREEN) or {}
            log.info("Save games-only target=%r shown=%s hooked=%s hooked_exe=%r hooked_size=%s",
                     (self.game_target or {}).get("app", {}).get("category"), self.game_visible,
                     hook.get('hooked'), hook.get('executable'), hook.get('size'))
        return context

    def setup_game_capture(self):
        """Games only: start black and keep the last game, so a reconnect keeps following it."""
        if self.settings.get("capture_target") != "games":
            self.game_visible = self.game_key = None
            if self.game_track and self.game_target:
                self.target_game(self.game_target)  # the rebuilt Game track keeps the last game
            else:
                self.game_target = None
            return
        self.game_visible, self.game_key, self.focused = False, None, (None, None)
        self.call("SetInputEnabled", inputName=SCREEN, inputEnabled=False)
        if self.game_target:
            self.target_game(self.game_target)

    def target_game(self, target):
        """Point the hook at the game; the same game with a new title keeps its hook."""
        self.game_target = target
        key = (target["class"], target["exe"].casefold())
        if key == self.game_key:
            return
        window = {"window": target["window"], "priority": 2 if target["exe"] else 0}
        if self.game_visible is not None:  # Games only video; other capture modes follow the game for audio only
            self.call("SetInputSettings", inputName=SCREEN, inputSettings=window)
        if self.game_audio or self.game_track:
            self.call("SetInputSettings", inputName=GAME_AUDIO, inputSettings=window)
        self.game_key = key
        log.info("%s %r (exe=%r class=%r)", "Games only: following" if self.game_visible is not None else "Game track: following",
                 target["app"]["category"], target["exe"], target["class"])

    def update_game_capture(self):
        """Follow the focused game. Other apps never replace it: an unfocused game keeps
        showing its own frames (frozen if it stops drawing), a minimized one is black.
        Nothing here stops or restarts an output. Outside Games only, the Game track
        follows the focused game the same way, without touching the video.
        """
        if self.game_visible is None and not self.game_track:
            return
        window = fullscreen.foreground_window()
        if window:
            hwnd = window.get("hwnd")
            if hwnd != self.focused[0]:
                # Resolve the process once per focused window, not five times a second.
                self.focused = (hwnd, foreground())
            app = self.focused[1]
            category = self.catalog.game_category(app, window)
            if category and app.get("hwnd") == hwnd:
                exe = app.get("name") or (app.get("exe") or "").replace("\\", "/").rsplit("/", 1)[-1]
                self.target_game(dict(hwnd=hwnd, exe=exe, **{"class": window.get("class", "")},
                                      window=fullscreen.window_spec(app.get("title", ""), window.get("class", ""), exe),
                                      app=dict(app, category=category)))
        if self.game_visible is None:
            return
        shown =bool(self.game_target) and fullscreen.window_shown(self.game_target["hwnd"])
        if shown != self.game_visible:
            self.call("SetInputEnabled", inputName=SCREEN, inputEnabled=shown)
            self.game_visible = shown
            log.info("Games only: %s %s", (self.game_target or {}).get("app", {}).get("category", "no game"),
                     "shown" if shown else "minimized or closed; recording black")

    def game_layer_state(self, name=GAME_LAYER):
        try:
            return self.call("GetGameLayerState", inputName=name)
        except ObsError:
            return None

    def update_game_layer(self):
        """Hook only games that hide from display capture, and draw the hooked game only while
        it is the focused fullscreen window on the captured monitor.

        Every other game is already in the display capture, and closing a DirectX 12 game with
        the hook inside it hung the GPU. The hook stays attached while the layer is not drawn,
        so returning from Alt-Tab is immediate.
        """
        if self.game_layer_on is None:
            return
        window = fullscreen.foreground_window()
        self.last_layer_window = window
        draw = False
        if fullscreen.layer_wanted(window, self.game_layer_device):
            if fullscreen.hides_from_capture(window) or (self.layer_hwnd and window.get('hwnd') == self.layer_hwnd):
                self.layer_hwnd = window.get('hwnd')  # keeps its hook if it stops hiding
                self.hook_game_layer(True, window)
                hook = self.game_layer_state() or {}
                if hook.get('hooked') and not fullscreen.same_window_app(window, hook):
                    # OBS keeps its first hook in "any fullscreen" mode; re-hook the focused game.
                    if time.monotonic() - self.last_layer_reset > 3:
                        self.last_layer_reset = time.monotonic()
                        log.info("Game layer re-hooking: hooked %r, focused class=%r", hook.get('executable'), window.get('class'))
                        self.call("SetSceneItemEnabled", sceneName=SCENE, sceneItemId=GAME_LAYER, sceneItemEnabled=False)
                        self.call("SetSceneItemEnabled", sceneName=SCENE, sceneItemId=GAME_LAYER, sceneItemEnabled=True)
                else:
                    draw = bool(hook.get('hooked')) and (hook.get('size') or [0])[0] > 0
            else:
                self.hook_game_layer(False, window)
        elif self.layer_hooked and not (self.game_layer_state() or {}).get('hooked'):
            self.hook_game_layer(False, window)  # the hooked game closed while another window had focus
        if draw and self.layer_rects:
            device = (window.get('device') or '').casefold()
            if device in self.layer_rects and device != self.layer_placed:
                x, y, w, h = self.layer_rects[device]
                self.call("SetSceneItemTransform", sceneName=SCENE, sceneItemId=GAME_LAYER,
                          sceneItemTransform=placement(x, y, w, h))
                self.layer_placed = device
        if draw == self.game_layer_on:
            return
        self.call("SetInputEnabled", inputName=GAME_LAYER, inputEnabled=draw)
        self.game_layer_on = draw
        log.info("Game layer %s (foreground class=%r monitor=%r affinity=%s)", "drawn" if draw else "not drawn",
                 (window or {}).get('class'), (window or {}).get('device'), (window or {}).get('affinity'))

    def hook_game_layer(self, on, window):
        """OBS hooks the focused fullscreen game while the layer's scene item is visible."""
        if on == self.layer_hooked:
            return
        self.call("SetSceneItemEnabled", sceneName=SCENE, sceneItemId=GAME_LAYER, sceneItemEnabled=on)
        self.layer_hooked = on
        if not on:
            self.layer_hwnd = None
        log.info("Game layer hook %s (foreground class=%r affinity=%s)", "on" if on else "released",
                 (window or {}).get('class'), (window or {}).get('affinity'))

    def connect_engine(self):
        if self.rpc:
            return
        self.retiring_clients = [c for c in self.retiring_clients if c.process.poll() is None]
        if self.retiring_clients:
            raise RuntimeError("The previous native engine is still finishing. Wait before starting another session.")
        if platforms.LINUX:
            platforms.obs_layout()  # Raises with install instructions when OBS Studio is missing.
        elif not (ENGINE / "bin/64bit/obs.dll").exists():
            raise RuntimeError("Recorder libraries are missing. Close ClipNest and run Start_ClipNest.bat.")
        self.screen_permission_saved = False
        self.message.emit("Starting ClipNest's native recording engine...")
        self.stitch = self.stitch_layout()
        self.session = uuid.uuid4().hex[:8]
        self.rpc = NativeClient(self.host_settings(), self.on_event, wake=self.wake)
        try:
            self.recording = self.replay = False
            self.setup_sources()
            self.read_devices()
            self.call("SetInputVolume", inputName=MIC, inputVolumeMul=self.settings["mic_volume"] / 100)
            self.call("SetMetersShown", shown=self.meters_shown)
            if self.pending_replays or self.record_context:
                self.message.emit("An earlier session ended before sorting completed. Check _Unsorted for its files.")
            self.pending_replays = {}
            self.record_context = None
            self.journal()
            self.message.emit(f"Native engine ready with {self.settings['encoder']}. Start replay when you want to begin buffering.")
            self.poll()
        except Exception:
            self.drop_client()
            raise

    def setup_sources(self):
        scenes = self.call("GetSceneList")["scenes"]
        if not any(s["sceneName"] == SCENE for s in scenes):
            self.call("CreateScene", sceneName=SCENE)
        kinds = self.call("GetInputKindList", unversioned=False)["inputKinds"]
        inputs = {i["inputName"] for i in self.call("GetInputList")["inputs"]}
        self.call("SetCurrentProgramScene", sceneName=SCENE)
        window_capture = self.settings.get("capture_target") in ("window", "game", "games")
        video_kind = "game_capture" if self.settings.get("capture_target") in ("game", "games") else "window_capture" if window_capture else "monitor_capture"
        video_settings = ({"window": self.settings.get("window_value", ""), "method": self.settings.get("window_method", 2),
                           "priority": 2, "cursor": True, "client_area": True, "capture_audio": False, "force_sdr": True}
                          if window_capture else {"capture_cursor": True, "method": self.settings.get("capture_method", 2)})
        if platforms.LINUX:
            video_settings = platforms.screen_settings(self.settings)
        if self.settings.get("capture_target") == "game":
            video_settings = {"capture_mode": "window", "window": self.settings.get("window_value", ""),
                              "priority": 2, "capture_cursor": True, "anti_cheat_hook": True, "capture_audio": False}
        elif self.settings.get("capture_target") == "games":
            video_settings = dict(GAME_CAPTURE_SETTINGS)
        for name, prefix, settings in [(SCREEN, video_kind, video_settings),
                                       (DESKTOP, "wasapi_output_capture", {"device_id": self.settings["desktop_device"], "use_device_timing": False}),
                                       (MIC, "wasapi_input_capture", {"device_id": self.recording_device(self.settings["mic_device"]), "use_device_timing": False})]:
            if name not in inputs:
                kind = input_kind(kinds, platforms.source_kind(prefix))
                if not kind:
                    raise RuntimeError(f"The native engine is missing its capture component: {platforms.source_kind(prefix)}")
                self.call("CreateInput", sceneName=SCENE, inputName=name, inputKind=kind,
                          inputSettings=settings, sceneItemEnabled=True, meter=name != SCREEN)
            elif name != SCREEN:
                self.call("SetInputSettings", inputName=name, inputSettings=settings)
        if not window_capture and (not platforms.LINUX or platforms.monitor_property()):
            monitor_property = platforms.monitor_property() or self.settings["monitor_property"]
            monitors = self.call("GetInputPropertiesListPropertyItems", inputName=SCREEN,
                                 propertyName=monitor_property)["propertyItems"]
            monitors = [m for m in monitors if m.get("itemEnabled", True)]
            if not monitors:
                raise RuntimeError("OBS could not find a capture monitor. Check its display-capture source.")
            selected = self.settings["monitor_value"]
            if selected is None:
                selected = monitors[0]["itemValue"]
            elif selected not in [m["itemValue"] for m in monitors]:
                selected = monitors[0]["itemValue"]
                self.message.emit("The saved monitor is disconnected. Using the first available monitor; check Settings before capturing.")
            self.capture_monitor = (monitor_property, selected)
            self.call("SetInputSettings", inputName=SCREEN,
                      inputSettings={monitor_property: selected, "force_sdr": True, "method": self.settings.get("capture_method", 2)})
        routes, apps = self.audio_routes()
        for name in (DESKTOP, MIC):
            self.call("SetInputAudioTracks", inputName=name, inputAudioTracks=track_flags(routes[name]))
        self.call("SetInputMute", inputName=DESKTOP, inputMuted=not routes[DESKTOP])
        if track_layout(self.settings) is None:
            self.setup_app_audio(kinds)
            self.setup_game_audio(kinds)
        else:
            self.setup_app_tracks(kinds, routes[GAME_AUDIO], apps)
        self.muted = None
        self.set_mic(self.settings["mic_mode"] != "Always on")
        item = self.call("GetSceneItemId", sceneName=SCENE, sourceName=SCREEN)["sceneItemId"]
        self.call("SetSceneItemTransform", sceneName=SCENE, sceneItemId=item,
                  sceneItemTransform=placement(0, 0, self.settings["width"], self.settings["height"]))
        if self.stitch:
            self.setup_stitched_screens(kinds)
        self.setup_game_layer(kinds)
        self.setup_game_capture()

    def stitch_layout(self):
        """Monitor placement for 'All displays', read before the host sizes its canvas."""
        if self.settings.get("capture_target") != "displays":
            return None
        monitors = [m for m in fullscreen.monitor_layout() if m["id"]]
        if not monitors:
            raise RuntimeError("No displays were found for stitched capture. Check Windows display settings.")
        monitors.sort(key=lambda m: (m["rect"][0], m["rect"][1]))
        base, output, places = fullscreen.stitched_canvas([m["rect"] for m in monitors], self.settings["height"])
        log.info("Stitched capture: %s monitors, canvas %sx%s, output %sx%s", len(monitors), *base, *output)
        return {"base": base, "output": output, "monitors": [dict(m, place=p) for m, p in zip(monitors, places)]}

    def host_settings(self):
        settings = copy.deepcopy(self.settings)
        if self.stitch:
            settings.update(base_width=self.stitch["base"][0], base_height=self.stitch["base"][1],
                            width=self.stitch["output"][0], height=self.stitch["output"][1])
        return settings

    def setup_stitched_screens(self, kinds):
        """One display source per monitor, placed at its desktop position on the canvas."""
        available = {m["itemValue"] for m in self.call("GetInputPropertiesListPropertyItems", inputName=SCREEN,
                                                         propertyName="monitor_id")["propertyItems"]}
        monitors = [m for m in self.stitch["monitors"] if m["id"] in available]
        if not monitors:
            raise RuntimeError("OBS could not match any display for stitched capture. Use Refresh displays, then Apply.")
        self.stitch["monitors"] = monitors
        kind = input_kind(kinds, "monitor_capture", "monitor_capture")
        for i, monitor in enumerate(monitors):
            name = SCREEN if i == 0 else f"{SCREEN} {i + 1}"
            settings = {"monitor_id": monitor["id"], "force_sdr": True, "capture_cursor": True,
                        "method": self.settings.get("capture_method", 2)}
            if i == 0:
                self.call("SetInputSettings", inputName=name, inputSettings=settings)
            else:
                self.call("CreateInput", sceneName=SCENE, inputName=name, inputKind=kind,
                          inputSettings=settings, sceneItemEnabled=True)
            x, y, w, h = monitor["place"]
            self.call("SetSceneItemTransform", sceneName=SCENE, sceneItemId=name,
                      sceneItemTransform=placement(x, y, w, h))

    def audio_routes(self):
        """OBS tracks (1-6) the Desktop, Microphone and game sources record to, and the
        (track, window) of each chosen app in the "one track per app" layout."""
        layout = track_layout(self.settings)
        if layout is None:
            return {DESKTOP: (1, 2), MIC: (1, 3), GAME_AUDIO: ()}, []
        def tracks(*kinds):
            return tuple(i for i, (_, kind, _) in enumerate(layout, 1) if kind in kinds)
        apps = [(i, window) for i, (_, kind, window) in enumerate(layout, 1) if kind == "app"]
        return {DESKTOP: tracks("mix", "desktop"), MIC: tracks("mix", "mic"), GAME_AUDIO: tracks("game")}, apps

    def setup_app_tracks(self, kinds, game_tracks, apps):
        """"One track per app": the game and each chosen app record on their own tracks
        (Windows 10 2004+). Mix and Desktop, when chosen, still contain every app, because
        system output capture cannot exclude a process.
        """
        self.game_audio = self.game_track = False
        if not (game_tracks or apps):
            return
        kind = input_kind(kinds, "wasapi_process_output_capture")
        if not kind:
            self.message.emit("Separate app tracks need Windows 10 version 2004 or newer. Those tracks stay silent.")
            return
        sources = [(APP_TRACK.format(track), window, (track,)) for track, window in apps]
        if game_tracks:
            sources.append((GAME_AUDIO, "", game_tracks))  # target_game points it at the focused game
            self.game_track = True
        for name, window, tracks in sources:
            self.add_process_audio(name, kind, window, tracks)

    def add_process_audio(self, name, kind, window, tracks, meter=False):
        """One application's (or the followed game's) audio, recorded only on `tracks`."""
        self.call("CreateInput", sceneName=SCENE, inputName=name, inputKind=kind,
                  inputSettings={"window": window, "priority": 2}, sceneItemEnabled=True, meter=meter)
        self.call("SetInputAudioTracks", inputName=name, inputAudioTracks=track_flags(tracks))
        self.call("SetInputMute", inputName=name, inputMuted=False)

    def setup_app_audio(self, kinds):
        """Optional fourth track with one application's audio (Windows 10 2004+).

        The Desktop and Mix tracks still contain that application, because system
        output capture cannot exclude a process.
        """
        if not self.settings.get("app_audio"):
            return
        kind = input_kind(kinds, "wasapi_process_output_capture")
        if not kind:
            self.message.emit("Application audio capture needs Windows 10 version 2004 or newer. Recording continues with three tracks.")
            self.settings["app_audio"] = ""
            return
        self.add_process_audio(APP_AUDIO, kind, self.settings["app_audio"], (4,))

    def setup_game_audio(self, kinds):
        """Games only options (both off by default).

        game_audio_only: Mix and Desktop carry the followed game's audio instead of the
        whole system output, so browsers, music and calls stay out.
        game_audio_track: Mix and Desktop still record everything; the game alone goes on
        track 5, so the editor can leave music out later. System output capture cannot
        exclude a process, so Desktop still contains the game too.
        """
        self.game_audio = self.game_track = False
        only, separate = self.settings.get("game_audio_only"), self.settings.get("game_audio_track")
        if self.settings.get("capture_target") != "games" or not (only or separate):
            return
        kind = input_kind(kinds, "wasapi_process_output_capture")
        if not kind:
            self.message.emit("Game-only audio needs Windows 10 version 2004 or newer. Recording the whole system audio instead."
                              if only else "A separate game audio track needs Windows 10 version 2004 or newer. Recording without it.")
            return
        # With game-only audio the Desktop meter shows the game, so only then is it measured.
        self.add_process_audio(GAME_AUDIO, kind, "", (1, 2) if only else (GAME_TRACK,), meter=not separate)
        if separate:
            self.game_track = True
            return
        # The system output source stays for device lists and reconnects but records nothing.
        self.call("SetInputAudioTracks", inputName=DESKTOP, inputAudioTracks=track_flags(()))
        self.call("SetInputMute", inputName=DESKTOP, inputMuted=True)
        self.game_audio = True

    def setup_game_layer(self, kinds):
        """Game capture above display capture for games that hide from it; the display source stays as configured.

        The scene item starts hidden, so nothing is hooked until such a game has focus.
        """
        self.game_layer_on = None
        self.layer_hooked, self.layer_hwnd = False, None
        self.layer_rects, self.layer_placed = {}, None  # an earlier All displays layout
        if self.settings.get("capture_target", "display") not in ("display", "displays") or not self.settings.get("game_layer", True):
            return
        kind = input_kind(kinds, "game_capture")
        if not kind:
            log.warning("Game layer unavailable: the native engine has no game_capture source")
            return
        self.call("CreateInput", sceneName=SCENE, inputName=GAME_LAYER, inputKind=kind,
                  inputSettings=dict(GAME_LAYER_SETTINGS), sceneItemEnabled=False)
        self.call("SetInputEnabled", inputName=GAME_LAYER, inputEnabled=False)
        self.call("SetSceneItemTransform", sceneName=SCENE, sceneItemId=GAME_LAYER,
                  sceneItemTransform=placement(0, 0, self.settings["width"], self.settings["height"]))
        prop, monitor = getattr(self, "capture_monitor", (self.settings.get("monitor_property"), self.settings.get("monitor_value")))
        self.game_layer_device = fullscreen.monitor_device(monitor) if prop == "monitor_id" else None
        if self.stitch:
            # Every display is recorded; the layer moves to the monitor the game is on.
            self.game_layer_device = None
            self.layer_rects = {m["device"].casefold(): m["place"] for m in self.stitch["monitors"]}
            self.layer_placed = None
        self.game_layer_on = False
        log.info("Game layer ready for display %r", self.game_layer_device or "any monitor")

    def read_devices(self):
        result = {}
        for key, name in [("microphones", MIC), ("outputs", DESKTOP)]:
            result[key] = self.call("GetInputPropertiesListPropertyItems", inputName=name, propertyName="device_id")["propertyItems"]
        kinds = self.call("GetInputKindList", unversioned=False)["inputKinds"]
        def capture_kind(prefix):
            return input_kind(kinds, prefix, prefix)
        result["monitors"] = []
        if platforms.LINUX:
            # xshm lists X11 screens; on Wayland the portal dialog picks the display.
            prop = platforms.monitor_property()
            if prop:
                result["monitors"] = self.call("GetInputPropertiesListPropertyItems", inputName=SCREEN, propertyName=prop)["propertyItems"]
                result["monitor_property"] = prop
            result["windows"], result["audio_apps"] = [], []
            self.devices.emit(result)
            return
        for prop in ("monitor_id", "monitor"):
            try:
                items = self.call("GetInputPropertiesListPropertyItems", inputKind=capture_kind("monitor_capture"), propertyName=prop)["propertyItems"]
                if items:
                    result["monitors"] = items
                    result["monitor_property"] = prop
                    break
            except ObsError:
                continue
        result["windows"] = self.call("GetInputPropertiesListPropertyItems", inputKind=capture_kind("window_capture"), propertyName="window")["propertyItems"]
        try:
            result["audio_apps"] = self.call("GetInputPropertiesListPropertyItems", inputKind=capture_kind("wasapi_process_output_capture"), propertyName="window")["propertyItems"]
        except RuntimeError:
            result["audio_apps"] = []
        # Game capture includes minimized game windows omitted by Window capture.
        try:
            extra = self.call("GetInputPropertiesListPropertyItems", inputKind=capture_kind("game_capture"), propertyName="window")["propertyItems"]
            known = {item['itemValue'] for item in result['windows']}
            result['windows'].extend(item for item in extra if item['itemValue'] not in known)
        except RuntimeError:
            pass
        self.devices.emit(result)

    @staticmethod
    def recording_device(device):
        # OBS's "default" mic follows Windows' communications device, which Windows hands to a Bluetooth
        # headset's hands-free mic. Opening that drops the headset to call audio, so use the default recording device.
        if device == 'default':
            default = QMediaDevices.defaultAudioInput()
            return bytes(default.id()).decode() if not default.isNull() else device
        return device

    def set_mic(self, muted):
        if self.muted != muted:
            self.call("SetInputMute", inputName=MIC, inputMuted=bool(muted))
            self.muted = muted

    def remember_screen_permission(self):
        """Keep the Wayland portal's restore token so the share dialog is not shown every session.

        The portal issues a new single-use token each time OBS starts a screencast.
        """
        if not (platforms.LINUX and platforms.wayland()) or getattr(self, "screen_permission_saved", True):
            return
        token = self.call("GetInputSettings", inputName=SCREEN)["inputSettings"].get("RestoreToken") or ""
        if token and token != self.settings.get("pipewire_restore_token"):
            self.settings["pipewire_restore_token"] = token
            atomic_json(SETTINGS, self.settings)
            self.screen_permission_saved = True

    def poll(self):
        rec = self.call("GetRecordStatus")  # includes the replay buffer's state: one round trip per poll
        self.recording = rec["outputActive"]
        self.replay = rec["replayActive"]
        for kind, active in (('record', self.recording), ('replay', self.replay)):
            previous = self.announced_active[kind]
            if active and not previous:
                self.failed_outputs.discard(kind)
                self.notify('Recording started' if kind == 'record' else 'Instant replay started',
                            'Capturing your screen' if kind == 'record' else f"Keeping up to {self.settings['replay_seconds']} seconds")
            elif previous and not active and kind not in self.expected_stops:
                self.output_failed(kind, 'The output stopped unexpectedly. Check recorder logs.')
            elif previous and not active and kind == 'replay':
                self.notify('Instant replay stopped', 'No longer keeping footage')
            if not active:
                self.expected_stops.discard(kind)
            self.announced_active[kind] = active
        for context in self.pending_replays.values():
            if (not context.get('timed_out') and self.settings.get("replay_mode") != "continuous"
                    and time.time() - context["requested"] > 45):
                # Stop waiting, but keep the request: a late file still belongs to its own game and folder.
                context['timed_out'] = True
                self.message.emit("Replay save is taking longer than expected. Check _Unsorted and the recorder log.")
                self.journal()
        size = rec.get('sourceSize')
        now = time.monotonic()
        # A closed or minimized game/window legitimately has no size; restarting would
        # throw the replay buffer away. Only a display source losing its size is broken.
        display = self.settings.get('capture_target', 'display') in ('display', 'displays')
        if display and (self.recording or self.replay) and size is not None and (size[0] <= 0 or size[1] <= 0):
            if self.capture_missing_since is None:
                self.capture_missing_since = now
            elif now-self.capture_missing_since >= 4 and now-self.last_health_recovery > 60 and not self.shutting_down:
                self.capture_missing_since = None
                self.last_health_recovery = now
                self.notify('Capture source lost', 'Reconnecting the selected capture source; a fresh replay buffer will start.', 'error')
                self.handle('recover_capture', 'The selected capture source stopped supplying capture dimensions')
                return
        else:
            self.capture_missing_since = None
        self.remember_screen_permission()
        elapsed = time.monotonic() - self.replay_started if self.replay_started else None
        self.state.emit({"connected": True, "recording": self.recording, "replay": self.replay,
                         "timecode": rec["outputTimecode"], "app": self.capture_app(),
                         "replay_seconds": self.settings["replay_seconds"], "buffered": elapsed,
                         "capture_target": self.settings.get("capture_target", "display"),
                         "capture_attached": rec.get("captureAttached", False), "capture_method": rec.get("captureMethod", self.settings.get("capture_method", 2)),
                         "saving": self.pending_replay is not None, "muted": self.muted, "stats": rec.get("stats", {}),
                         "game_layer": bool(self.game_layer_on),
                         "game": (self.game_target or {}).get("app", {}).get("category"), "game_visible": bool(self.game_visible),
                         "game_audio": self.game_audio, "game_track": self.game_track})

    def on_event(self, kind, data):
        if kind == "NativeNotice":
            self.message.emit(data.get("message", ""))
        elif kind == "NativeWarning":
            if data.get('stopped') and data.get('output') in ('record', 'replay'):
                self.output_failed(data['output'], data.get('message', 'Output stopped.'))
            self.error.emit(data.get("message", "Native recorder warning"))
        elif kind == "InputVolumeMeters":
            for entry in data.get("inputs", []):
                channels = entry.get("inputLevelsMul", [])
                name = entry.get("inputName")
                if self.game_audio and name in (DESKTOP, GAME_AUDIO):
                    # The Desktop meter shows what the Desktop track records: the game.
                    name = DESKTOP if name == GAME_AUDIO else None
                if name in (MIC, DESKTOP):
                    self.meter_levels[name] = max((c[1] for c in channels if len(c) > 1), default=0)
            now = time.monotonic()
            if now - self.last_meter >= .08:
                self.last_meter = now
                self.meters.emit(dict(self.meter_levels))
        elif kind == "ReplaySaveFailed":
            if not self.shutting_down:
                for request in data.get("requests") or []:
                    self.pending_replays.pop(request, None)
                self.journal()
            self.error.emit(data.get("message", "Replay save failed."))
        elif kind == "ReplaySegmentClosed":
            if self.continuous is not None:
                contexts = [self.pending_replays[r] for r in data.get("save") or [] if r in self.pending_replays]
                self.continuous.add(data["path"], data.get("next"), contexts[0] if contexts else None)
                for extra in contexts[1:]:
                    # Saves that reach the same split share its footage; the first one files it.
                    self.pending_replays.pop(extra["request"], None)
                    self.message.emit("Two saves arrived together, so one clip was saved for both.")
                if contexts[1:]:
                    self.journal()
        elif kind == "ReplayBufferSaved":
            path = data["savedReplayPath"]
            match = REPLAY_REQUEST.match(Path(path).name)
            context = self.pending_replays.get(match.group(1)) if match else None
            if context:
                self.finish_file(path, context, "Replay")
            elif path not in self.processed:
                # A stale or unknown callback never completes or clears another request.
                self.message.emit("A replay this session did not request was saved in _Unsorted.")
        elif kind == "RecordStateChanged" and data.get("outputState") == "STOPPED":
            if data.get('code') or (self.announced_active['record'] and 'record' not in self.expected_stops):
                self.output_failed('record', f"Recording interrupted (code {data.get('code', 0)}). Check recorder logs.")
            self.recording = False
            if data.get("outputPath") and self.record_context:
                self.finish_file(data["outputPath"], self.record_context, "Recording")

    def notify(self, title, detail='', tone='success'):
        self.notification.emit(dict(title=title, detail=detail, tone=tone))

    def output_failed(self, kind, detail):
        if kind == 'record' and self.record_context:
            self.record_context['interrupted'] = True
        if kind not in self.failed_outputs:
            self.failed_outputs.add(kind)
            self.notify('Recording stopped unexpectedly' if kind == 'record' else 'Instant replay stopped unexpectedly', detail, 'error')

    def finish_file(self, path, context, kind, attempts=0):
        if path in self.processed:
            return
        try:
            destination = archive_file(path, context["output"], context["category"], kind)
        except OSError as exc:
            if attempts < 10:
                self.archive_retry.append((path, context, kind, attempts + 1))
                return
            self.error.emit(f"Clip saved but could not be moved. It is still at {path}. {exc}")
        except ValueError as exc:
            self.error.emit(str(exc))
        else:
            self.saved.emit(str(destination))
            title = 'Recording finished' if kind == 'Recording' else 'Clip saved'
            if kind == 'Recording' and context.get('interrupted'):
                title = 'Interrupted recording saved'
            self.notify(title, Path(destination).name, 'saved')  # a file landed: the saved icon
        self.processed.add(path)
        if kind == "Replay":
            self.pending_replays.pop(context.get('request', 'legacy'), None)
        else:
            self.record_context = None
        self.journal()

    def stop_record(self):
        ctx = self.record_context or self.context()
        self.expected_stops.add('record')
        try:
            result = self.call("StopRecord")
        except Exception:
            self.expected_stops.discard('record')
            raise
        self.recording = False
        if result.get("outputPath"):
            self.finish_file(result["outputPath"], ctx, "Recording")

    def retire_for_recovery(self, reason):
        """Finalize old files before rebuilding the D3D/WASAPI host after resume."""
        if self.recovery_intent is None:
            if not self.rpc:
                return
            self.recovery_intent = dict(record=self.recording, replay=self.replay)
        if self.record_context:
            self.record_context['interrupted'] = True
            self.journal()
        self.expected_stops.update(('record', 'replay'))
        self.message.emit(reason + '. Finalizing the previous capture session...')
        if self.rpc:
            client = self.rpc
            for kind, method in (('record', 'StopRecord'), ('replay', 'StopReplayBuffer')):
                try:
                    if self.call('GetRecordStatus' if kind == 'record' else 'GetReplayBufferStatus')['outputActive']:
                        if kind == 'record':
                            self.stop_record()
                        else:
                            self.call(method)
                except Exception:
                    log.exception('Output stop during recovery: %s', kind)
            try:
                client.close()
            except Exception:
                if client.process.poll() is None:
                    # Never create a second recorder while the old process still owns files.
                    raise
                if getattr(client, 'finalized', False):
                    log.warning('Old recorder stalled in teardown after closing its files; replaced it')
                else:
                    log.exception('Old recorder exited during recovery')
            self.rpc = None
        self.recording = self.replay = False
        self.replay_started = None
        self.announced_active = {'record': False, 'replay': False}
        self.state.emit({'connected': False})
        if self.continuous is not None:
            self.continuous.close()
            self.drain_continuous()
            self.continuous = None
        if self.pending_replay:
            self.error.emit('A replay save was interrupted by the display/session change. Check _Unsorted and _ReplayCache for recoverable files.')
        self.expected_stops.clear()

    def check_capture_health(self, data):
        """A long GUI stall alone is not a failed recorder. Restart only if the host stops answering
        or an active output stops producing frames; a motionless game scene still encodes frames."""
        if isinstance(data, dict):
            reason, before = data.get('reason', ''), data.get('frames')
        else:
            reason, before = str(data or ''), None
        if not self.rpc or self.system_suspended or self.shutting_down or self.recovery_intent is not None:
            return
        try:
            outputs = (self.call("GetRecordStatus").get("stats") or {}).get("outputs") or {}
        except Exception:
            log.exception('The recorder did not answer after a long pause')
            self.handle('recover_capture', reason)
            return
        frames = {name: value.get('frames', 0) for name, value in outputs.items()}
        if before is None:
            if frames:  # nothing is recording or buffering, so nothing could be lost
                timer = threading.Timer(HEALTH_SAMPLE_SECONDS, self.submit,
                                        ('check_capture_health', {'reason': reason, 'frames': frames}))
                timer.daemon = True
                timer.start()
            return
        stalled = [name for name, count in before.items() if name in frames and frames[name] <= count]
        if stalled:
            log.warning('Outputs stopped producing frames after a long pause: %s', ', '.join(stalled))
            self.handle('recover_capture', reason)
        else:
            log.info('The recorder kept producing frames through a long pause; capture continues without a restart')

    def recover_capture(self, reason, retries=None):
        if retries is None:
            self.retire_for_recovery(reason)
            retries = RECOVERY_RETRIES
        if self.recovery_intent is None or self.shutting_down:
            return
        if self.rpc:  # started by hand while a retry was waiting
            self.recovery_intent = None
            return
        intent = self.recovery_intent
        try:
            self.connect_engine()
        except Exception:
            # A few tries per Windows event, then it stays stopped instead of retrying forever.
            if not retries or self.shutting_down:
                self.recovery_intent = None
                raise
            log.exception("Capture recovery could not start the recorder; %s retries left", retries)
            self.message.emit(f"Recorder could not restart yet. Trying again in {AUTO_START_RETRY_SECONDS} seconds.")
            timer = threading.Timer(AUTO_START_RETRY_SECONDS, self.submit, ("retry_recovery", (reason, retries - 1)))
            timer.daemon = True
            timer.start()
            return
        self.recovery_intent = None
        if self.shutting_down:
            return
        if intent['replay']:
            self.handle('toggle_replay', None)
        if intent['record'] and not self.shutting_down:
            self.handle('toggle_record', None)
        self.notify('Capture recovered', 'A fresh session started. Footage across sleep/lock/display changes is not continuous.' if any(intent.values()) else 'Recorder devices reconnected.')

    def auto_start(self, retries):
        """Start the engine and replay when ClipNest opens. Right after Windows sign-in the
        audio and display devices can still be missing, so a failed start retries."""
        try:
            self.connect_engine()
        except Exception:
            if not retries or self.shutting_down:
                raise
            log.exception("Automatic engine start failed; %s retries left", retries)
            self.message.emit(f"Recorder not ready yet. Trying again in {AUTO_START_RETRY_SECONDS} seconds.")
            timer = threading.Timer(AUTO_START_RETRY_SECONDS, self.submit, ("auto_start", retries - 1))
            timer.daemon = True
            timer.start()
            return
        if not self.call("GetReplayBufferStatus")["outputActive"]:
            self.handle("toggle_replay", None)

    def save_settings(self, data):
        atomic_json(SETTINGS, data)
        self.settings = copy.deepcopy(data)
        self.catalog.custom = self.settings["games"]
        self.catalog.guess_fullscreen = bool(self.settings.get("guess_fullscreen_games"))
        self.applied.emit(copy.deepcopy(self.settings))

    def needs_reconnect(self, data):
        """Only settings the native recorder uses need a fresh recorder (and stopped outputs)."""
        changed = {key for key in set(data) | set(self.settings) if data.get(key) != self.settings.get(key)}
        if data.get("capture_target") not in ("window", "game"):
            changed.discard("window_value")  # an unrefreshed window list sends "" here
        return bool(changed - LIVE_SETTINGS)

    def apply_audio_devices(self, data=None, only=('desktop_device', 'mic_device')):
        proposed = {key: (data or self.settings).get(key, self.settings[key])
                    for key in ('desktop_device', 'mic_device')}
        if not all(isinstance(value, str) and value for value in proposed.values()):
            raise ValueError('Choose valid audio devices.')
        if self.rpc:
            sources = []
            unavailable = []
            routes, _ = self.audio_routes()
            for key, name in (('desktop_device', DESKTOP), ('mic_device', MIC)):
                mask = sum(1 << (track - 1) for track in routes[name])
                if key not in only:
                    continue
                device = proposed[key]
                devices = self.call('GetInputPropertiesListPropertyItems', inputName=name,
                                    propertyName='device_id')['propertyItems']
                if device != 'default' and not any(d['itemValue'] == device and d.get('itemEnabled', True) for d in devices):
                    detail = f'{name}: the selected device is disconnected. Reconnect it or choose System default in Audio settings.'
                    if data is not None:
                        raise ValueError(detail)
                    unavailable.append(detail)
                    continue
                # Game-only audio, or a layout without Mix and Desktop, keeps system output out.
                silent = name == DESKTOP and (self.game_audio or not mask)
                sources.append(dict(inputName=name, device_id=self.recording_device(device) if name == MIC else device, mixers=0 if silent else mask,
                                    volume=self.settings['mic_volume']/100 if name == MIC else 1.0,
                                    muted=bool(self.muted) if name == MIC else silent))
            if sources:
                self.call('ReconnectAudioSources', sources=sources)
            self.meter_levels.clear()
            self.meters.emit({})
            for detail in unavailable:
                self.notify('Audio device unavailable', detail, 'error')
                self.message.emit(detail)
        self.settings.update(proposed)
        atomic_json(SETTINGS, self.settings)
        if data is not None:
            self.applied.emit(copy.deepcopy(self.settings))
        if self.rpc:
            self.read_devices()
            self.message.emit('Available audio devices reconnected. Video capture continues; a brief audio gap during endpoint switching is expected.')
        else:
            self.message.emit('Audio device choices saved for the next capture session.')

    def handle(self, command, data):
        if self.shutting_down and command != "shutdown":
            return
        if command == 'suspend_capture':
            self.system_suspended = True
            self.retire_for_recovery(str(data))
            if self.recovery_intent and any(self.recovery_intent.values()):
                self.notify('Capture paused', str(data) + '. Capture will restart in a fresh session after unlock/resume.', 'error')
            return
        if command == 'check_capture_health':
            self.check_capture_health(data)
            return
        if command == 'recover_capture':
            if (data == DISPLAY_CHANGED and self.rpc and self.recovery_intent is None and not self.system_suspended
                    and self.settings.get('capture_target', 'display') not in ('display', 'displays')):
                # Game and window capture do not depend on the display mode, and Alt-Tab
                # from an exclusive fullscreen game changes it. Keep the replay running.
                log.info('Display configuration changed; %s capture continues without a restart',
                         self.settings.get('capture_target'))
                return
            self.system_suspended = False
            try:
                self.recover_capture(str(data or 'Display resumed'))
            except Exception:
                self.notify(*RECOVERY_FAILED)
                raise
            return
        if command == 'retry_recovery':
            if self.system_suspended:
                return  # unlock/resume restarts capture with the same intent
            try:
                self.recover_capture(*data)
            except Exception:
                self.notify(*RECOVERY_FAILED)
                raise
            return
        if self.system_suspended and command in ('connect', 'toggle_replay', 'toggle_record', 'save_replay'):
            self.message.emit('Capture is paused until Windows resumes and the session is unlocked.')
            return
        if command == "connect":
            self.connect_engine()
        elif command == "auto_start":
            self.auto_start(data)
        elif command == 'apply_audio':
            self.apply_audio_devices(data)
        elif command == 'audio_devices_changed':
            if self.rpc and not self.system_suspended:
                changed = data or {'inputs': True, 'outputs': True}
                # OBS's WASAPI sources already follow the Windows default endpoint;
                # rebuilding them only adds audio gaps. Pinned devices need a new client.
                keys = tuple(key for key, side in (('desktop_device', 'outputs'), ('mic_device', 'inputs'))
                             if changed.get(side) and (self.settings[key] != 'default' or key == 'mic_device'))
                if keys:
                    self.apply_audio_devices(only=keys)
                else:
                    log.info('Audio endpoints changed (%s); default-device sources follow Windows without a rebuild',
                             ', '.join(side for side in ('inputs', 'outputs') if changed.get(side)) or 'defaults')
        elif command == "toggle_replay":
            self.replay = self.call("GetReplayBufferStatus")["outputActive"]
            if self.replay and self.pending_replay:
                raise ValueError("Wait for the replay save to finish before stopping its buffer.")
            if not self.replay and self.settings.get("replay_mode") == "continuous":
                self.prepare_continuous()
            if self.replay:
                self.expected_stops.add('replay')
            try:
                self.call("StopReplayBuffer" if self.replay else "StartReplayBuffer")
            except Exception:
                self.expected_stops.discard('replay')
                raise
            self.replay_started = None if self.replay else time.monotonic()
            self.replay = not self.replay
            self.poll()
        elif command == "save_replay":
            if not self.rpc:  # e.g. recovery gave up; say so instead of failing inside the game-layer lookup
                self.notify('Replay is not running', 'Nothing was saved. Press Start engine to start replay.', 'error')
                return
            context = self.context(replay=True)
            request = context["request"] = self.new_request()
            self.pending_replays[request] = context
            self.journal()
            try:
                self.call("SaveReplayBuffer", token=request)
            except Exception:
                self.pending_replays.pop(request, None)
                self.journal()
                raise
            self.message.emit("Saving replay...")
        elif command == "toggle_record":
            self.recording = self.call("GetRecordStatus")["outputActive"]
            if self.recording:
                self.stop_record()
            else:
                self.record_context = self.context()
                self.journal()
                try:
                    self.call("StartRecord")
                except Exception:
                    self.record_context = None
                    self.journal()
                    raise
                self.recording = True
            self.poll()
        elif command == "mic":
            mode, volume, pressed = data
            changed = mode != self.settings["mic_mode"] or volume != self.settings["mic_volume"]
            self.settings.update(mic_mode=mode, mic_volume=volume)
            if self.rpc:
                self.set_mic(mode == "Muted" or (mode == "Push to talk" and not pressed))
                if changed:
                    self.call("SetInputVolume", inputName=MIC, inputVolumeMul=volume / 100)
            if changed:
                atomic_json(SETTINGS, self.settings)
        elif command == "meters":
            self.meters_shown = bool(data)
            if self.rpc:
                self.call("SetMetersShown", shown=self.meters_shown)
            if not self.meters_shown:
                self.meter_levels.clear()
                self.meters.emit({})
        elif command == "apply":
            validate(data)
            if self.rpc and not self.needs_reconnect(data):
                # Shortcuts, notifications and appearance apply live; capture keeps running.
                self.save_settings(data)
                self.message.emit("Settings saved.")
                return
            if self.rpc:
                status = self.call("GetRecordStatus")
                if status["outputActive"] or status["replayActive"]:
                    raise ValueError("Stop recording and replay before applying capture settings.")
            if self.pending_replay or self.archive_retry:
                raise ValueError("Wait for the pending clip save before applying settings.")
            self.save_settings(data)
            if self.rpc:
                old = self.rpc
                self.rpc = None
                self.state.emit({"connected": False})
                try:
                    old.close()
                except Exception:
                    if old.process.poll() is None:
                        self.retiring_clients.append(old)
                        raise
                    self.message.emit("Settings saved. The inactive old engine exited unexpectedly; starting a fresh engine.")
            self.message.emit("Settings saved. Reconnecting the recorder...")
            self.connect_engine()
        elif command == "map_game":
            path, name = data
            self.settings["games"][path.casefold()] = name
            self.catalog.custom = self.settings["games"]
            atomic_json(SETTINGS, self.settings)
            self.message.emit(f"Future clips from this application will use {name}.")
        elif command == "refresh_devices":
            self.read_devices()
        elif command == "shutdown":
            self.begin_shutdown()
            self.expected_stops.update(("record", "replay"))
            if self.rpc:
                client = self.rpc
                if not client.closed:
                    # A failed stop must not skip the other output or host cleanup.
                    try:
                        if self.call("GetRecordStatus")["outputActive"]:
                            self.stop_record()
                    except Exception:
                        log.exception("Recording stop failed; continuing native shutdown")
                    deadline = min(time.monotonic() + 12, self.shutdown_started + 12)
                    while self.pending_replay and time.monotonic() < deadline:
                        try:
                            client.pump()
                        except Exception:
                            break
                        self.drain_continuous()
                        self.msleep(30)
                    try:
                        if self.call("GetReplayBufferStatus")["outputActive"]:
                            self.call("StopReplayBuffer")
                    except Exception:
                        log.exception("Replay stop failed; continuing native shutdown")
                try:
                    client.close()
                except Exception:
                    if client.process.poll() is None:
                        raise
                    log.exception("Native host exited without a clean shutdown reply")
                if getattr(client, 'forced', False) and self.continuous is not None:
                    self.continuous.abort()
                    self.message.emit('The recorder stalled while closing. Unfinished files and replay cache have been retained in _Unsorted.')
                self.rpc = None
            # Clients retired after a connection failure also belong to this app.
            for client in list(self.retiring_clients):
                client.disconnect()
                self.retiring_clients.remove(client)
            if self.continuous is not None:
                self.continuous.close()
                self.drain_continuous()
                self.continuous = None
            # Retry sorting only after native file handles and replay jobs finish.
            self.finish_shutdown()
