"""Private libobs host, using inherited pipes. No socket or OBS frontend."""
from __future__ import annotations
import ctypes as C
import faulthandler
from datetime import datetime
import json
import math
import os
from pathlib import Path
import re
import sys
import threading
import time
import traceback
from ..config import DATA, ENGINE, ENCODERS, validate
from .libobs import LibObs, VideoInfo, AudioInfo, Vec2, SIGNAL, METER, P, utf8, obs_path, decode
from .. import platforms


OBS_ORDER_MOVE_BOTTOM = 3  # enum obs_order_movement


def video_info(settings, graphics):
    """Stitched displays render on a full-size base canvas and encode a scaled output.
    HDR is 10-bit P010 in Rec. 2100 PQ; SDR is 8-bit NV12 in Rec. 709. Both use limited range."""
    hdr = settings.get("hdr", False)
    return VideoInfo(graphics, settings["fps"], 1, settings.get("base_width", settings["width"]),
                     settings.get("base_height", settings["height"]), settings["width"], settings["height"],
                     18 if hdr else 2, 0, True, 4 if hdr else 2, 1, 2)


class NativeEngine:
    def __init__(self, emit):
        self.emit = emit
        self.lib = None
        self.started = False
        self.scene = None
        self.inputs, self.items, self.outputs = {}, {}, {}
        self.encoders, self.callbacks, self.meters = [], [], []
        self.ui_tasks = None
        self.source_meters = {}
        self.meters_shown = True  # detached meters cost OBS's audio thread nothing
        self.input_settings = {}
        self.screen_transform = None
        self.screen_transforms = {}
        self.stop_events, self.stop_codes = {}, {}
        self.stopping = set()
        self.record_path = ""
        self.record_start = 0
        self.settings = {}
        self.com_initialized = False
        self.capture_attached = False
        self.capture_method = 2
        self.segment_path = ""
        self.segment_save_requests = []

    def initialize(self, settings):
        validate(settings)
        self.settings = settings
        self.capture_method = settings.get("window_method" if settings.get("capture_target") == "window" else "capture_method", 2)
        print(f"Capture target: {settings.get('capture_target', 'display')}; method: {self.capture_method}; window: {settings.get('window_value', '')}", file=sys.stderr, flush=True)
        if os.name == "nt":
            user32 = C.WinDLL("user32", use_last_error=True)
            user32.SetProcessDpiAwarenessContext.argtypes = [P]
            user32.SetProcessDpiAwarenessContext.restype = C.c_bool
            if not user32.SetProcessDpiAwarenessContext(P(-4)):
                print(f"DPI awareness request returned {C.get_last_error()}", file=sys.stderr, flush=True)
            result = C.windll.ole32.CoInitializeEx(None, 2)
            if result not in (0, 1):
                raise RuntimeError(f"Windows COM initialization failed: {result}")
            self.com_initialized = True
        self.staging = Path(settings["output"]) / "_Unsorted"
        self.staging.mkdir(parents=True, exist_ok=True)
        config_dir = DATA / "native-config"
        config_dir.mkdir(parents=True, exist_ok=True)
        layout = platforms.obs_layout() if platforms.LINUX else None
        self.lib = l = LibObs(layout or ENGINE)
        from .. import __version__
        print(f"ClipNest {__version__} host: {sys.executable}; encoder: {settings['encoder']}{' (HDR)' if settings.get('hdr') else ''}", file=sys.stderr, flush=True)
        if layout:
            # libobs needs the windowing system before startup; linux-capture registers xshm only on X11.
            nix = platforms.OBS_NIX_PLATFORM_WAYLAND if platforms.wayland() else platforms.OBS_NIX_PLATFORM_X11_EGL
            l.obs_set_nix_platform(nix)
            l.obs_set_nix_platform_display(P(platforms.open_display(nix)))
            if nix == platforms.OBS_NIX_PLATFORM_WAYLAND:
                platforms.run_glib_loop()  # the screen-share portal answers through GLib
            print(f"OBS {decode(l.obs_get_version_string())} from {layout['library']}; "
                  f"{'Wayland' if nix == platforms.OBS_NIX_PLATFORM_WAYLAND else 'X11'} session", file=sys.stderr, flush=True)
        if not l.obs_startup(b"en-US", obs_path(config_dir), None):
            raise RuntimeError("libobs initialization failed. See native-engine.log.")
        self.started = True
        from .native_tasks import NativeTasks
        self.ui_tasks = NativeTasks()
        l.obs_set_ui_task_handler(self.ui_tasks.callback)
        if layout:
            l.obs_add_data_path(obs_path(layout["data"] / "libobs"))
            graphics = obs_path(layout["graphics"])
        else:
            l.obs_add_data_path(obs_path(ENGINE / "data/libobs"))
            graphics = obs_path(ENGINE / "bin/64bit/libobs-d3d11.dll")
        video = video_info(settings, graphics)
        result = l.obs_reset_video(C.byref(video))
        if result != 0:
            api = "OpenGL" if layout else "Direct3D"
            raise RuntimeError(f"{api} initialization failed (libobs code {result}). Check graphics drivers and native-engine.log.")
        # The OBS app sets these from its settings; left unset, HDR output is black.
        l.obs_set_video_levels(300.0, 1000.0)
        if not l.obs_reset_audio(C.byref(AudioInfo(48000, 2))):
            raise RuntimeError("Could not initialize 48 kHz stereo audio.")
        modules = platforms.LINUX_MODULES if layout else ("win-capture", "win-wasapi", "obs-ffmpeg", "obs-x264", "obs-nvenc")
        for name in modules:
            module = P()
            if layout:
                binary, data_dir = layout["plugins"] / (name + ".so"), layout["plugin_data"] / name
            else:
                binary, data_dir = ENGINE / "obs-plugins/64bit" / (name + ".dll"), ENGINE / "data/obs-plugins" / name
            result = l.obs_open_module(C.byref(module), obs_path(binary), obs_path(data_dir))
            if result != 0 or not l.obs_init_module(module):
                if layout and platforms.module_optional(name):
                    # Distribution OBS builds differ; OBS 30 has NVENC inside obs-ffmpeg instead.
                    print(f"Optional OBS module {name} unavailable (code {result})", file=sys.stderr, flush=True)
                    continue
                if name == "obs-nvenc":
                    self.emit("NativeWarning", {"message": "NVIDIA encoder initialization failed. See native-engine.log for the helper or driver error."})
                    continue
                raise RuntimeError(f"Could not load {name} (code {result}). See native-engine.log.")
        l.obs_post_load_modules()
        return {"version": decode(l.obs_get_version_string()), "encoders": l.enumerate(l.obs_enum_encoder_types)}

    def active(self, kind):
        return bool(self.outputs.get(kind) and self.lib.obs_output_active(self.outputs[kind]))

    def release_idle_capture(self):
        if self.capture_attached and not self.active("record") and not self.active("replay"):
            self.lib.obs_set_output_source(0, None)
            self.capture_attached = False

    def capture_ready(self, timeout=4):
        screen = self.inputs.get("CN Screen")
        if not screen:
            raise RuntimeError("Screen source is missing. Reconnect the engine.")
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.lib.obs_source_get_width(screen[0]) > 0 and self.lib.obs_source_get_height(screen[0]) > 0:
                return True
            time.sleep(.05)
        return False

    def refresh_idle_screen(self):
        """New capture clients for a new session; never disturb shared live output."""
        if self.capture_attached or self.active('record') or self.active('replay'):
            return
        if self.settings.get("capture_target") == "games":
            # A game hook is not a display client, and a fresh source would lose its shown/black state.
            return
        names = [n for n in self.input_settings if n == 'CN Screen' or n.startswith('CN Screen ')]
        for name in names:
            source, kind = self.inputs[name]
            if kind == platforms.WAYLAND_SCREEN:
                # A new PipeWire source is a new portal request: it cancels a dialog still
                # open and asks again. Keep a screen the user already shared.
                if self.lib.obs_source_get_width(source) > 0:
                    continue
                # The portal's restore tokens are single-use; ask with the newest one.
                self.input_settings[name] = {**self.input_settings[name], **self.lib.source_settings(source)}
            self.refresh_screen(name)

    def refresh_screen(self, name):
        old, kind = self.inputs[name]
        with self.lib.data(self.input_settings[name]) as data:
            source = self.lib.obs_source_create(utf8(kind), utf8(name + ' reconnecting'), data, None)
        if not source:
            raise RuntimeError('Could not reconnect the screen source; recording was not started.')
        item = self.lib.obs_scene_add(self.scene, source)
        if not item:
            self.lib.obs_source_release(source)
            raise RuntimeError('Could not attach the reconnected screen source.')
        # obs_scene_add puts the new item on top. Displays must stay underneath
        # the game layer, or they cover the hooked game (VALORANT, beta.7-beta.9).
        self.lib.obs_sceneitem_set_order(item, OBS_ORDER_MOVE_BOTTOM)
        self.lib.obs_sceneitem_remove(self.items[name])
        self.lib.obs_source_release(old)
        self.lib.obs_source_set_name(source, utf8(name))
        self.inputs[name], self.items[name] = (source, kind), item
        transform = self.screen_transforms.get(name) or (self.screen_transform if name == 'CN Screen' else None)
        if transform:
            self.call('SetSceneItemTransform', dict(sceneItemId=name, sceneItemTransform=transform))

    def prepare_capture(self):
        if self.settings.get("capture_target") in ("window", "game") and not self.settings.get("window_value"):
            raise RuntimeError("Select a capture window in Settings before starting replay or recording.")
        # Games only records black until a game has focus, so no game is not an error.
        games = self.settings.get("capture_target") == "games"
        if self.capture_attached:
            if not games and not self.capture_ready():
                raise RuntimeError("The active capture source is unavailable. Reconnect capture before starting another output.")
            return
        if not self.scene:
            raise RuntimeError("Capture scene is missing. Reconnect the engine.")
        self.refresh_idle_screen()
        self.lib.obs_set_output_source(0, self.lib.obs_scene_get_source(self.scene))
        self.capture_attached = True
        if games:
            return
        # Let the graphics thread activate the source before checking its size.
        time.sleep(.1)
        portal = self.inputs.get("CN Screen", (None, None))[1] == platforms.WAYLAND_SCREEN
        if portal:
            ready = self.capture_ready(timeout=platforms.PORTAL_WAIT_SECONDS)
        else:
            ready = self.capture_ready(timeout=10) if self.settings.get("capture_target") == "game" else self.capture_ready()
        if ready:
            return
        if portal:
            self.lib.obs_set_output_source(0, None)
            self.capture_attached = False
            raise RuntimeError("No screen was shared. Pick a screen in the screen-sharing dialog, then start again. "
                               "If no dialog appears, check that xdg-desktop-portal and your desktop's portal "
                               "(for example xdg-desktop-portal-hyprland, -kde, -gnome or -wlr) are running. Recording was not started.")
        if self.settings.get("capture_target") in ("window", "game"):
            raise RuntimeError("The selected game/window did not produce video. Restore the game and check that ClipNest and the game use the same privileges. For osu!, try Game capture or Window capture with BitBlt and osu! compatibility mode. Check native-engine.log for hook/capture errors. Recording was not started.")
        if self.settings.get('capture_method') == 1:
            self.lib.obs_set_output_source(0, None)
            self.capture_attached = False
            raise RuntimeError('DXGI Desktop Duplication is unavailable after the display change. Wait for the desktop to settle and restart replay. Your DXGI selection was preserved; Windows Graphics Capture was not enabled.')
        if self.capture_method != 2:
            self.emit("NativeNotice", {"message": "Desktop Duplication did not initialize. Trying Windows Graphics Capture; Windows 10 may show a yellow border."})
            with self.lib.data({"method": 2}) as data:
                self.lib.obs_source_update(self.inputs["CN Screen"][0], data)
            self.capture_method = 2
            time.sleep(.1)
            if self.capture_ready():
                return
        raise RuntimeError("Screen capture did not initialize. Recording was not started. Check the selected monitor and native-engine.log.")

    def make_outputs(self):
        if len(self.outputs) == 2:
            return
        if self.encoders or self.outputs:
            raise RuntimeError("Output initialization was incomplete. Stop and reconnect the engine before retrying.")
        l, s = self.lib, self.settings
        available = l.enumerate(l.obs_enum_encoder_types)
        encoder_id = platforms.encoder_id(ENCODERS[s["encoder"]], available)
        if not encoder_id:
            raise RuntimeError(f"{s['encoder']} is unavailable. Stop replay and select another encoder in Settings.")
        from .encoding import video_encoder_settings
        video_settings = video_encoder_settings(s)
        if encoder_id.startswith("jim_"):
            video_settings["preset2"] = video_settings.get("preset", "p4")  # OBS 30 NVENC's preset key
        print(f'Video encoder settings: {video_settings}; one video encoder each for recording and replay', file=sys.stderr, flush=True)
        # libobs gives an output that joins an encoder already running no video until that encoder's next
        # keyframe (keyint_sec 2), so a recording sharing the replay's encoder lost up to 2 s at its start.
        videos = {}
        for kind in ("record", "replay"):
            with l.data(video_settings) as data:
                video = l.obs_video_encoder_create(utf8(encoder_id), utf8(f"ClipNest {kind} video"), data, None)
            if not video: raise RuntimeError("Video encoder creation failed.")
            self.encoders.append(video)
            l.obs_encoder_set_video(video, l.obs_get_video())
            videos[kind] = video
        audio = []
        from ..config import GAME_TRACK, app_track_name, track_layout
        games = s.get("capture_target") == "games"
        layout = track_layout(s)
        if layout is not None:
            # One track per app: the chosen sources in order, each on its own mixer.
            names = [title for title, _, _ in layout]
            mixers = list(range(len(layout)))
        else:
            names = ["Mix", "Game" if games and s.get("game_audio_only") else "Desktop", "Microphone"]
            mixers = [0, 1, 2]
            if s.get("app_audio"):
                names.append(app_track_name(s["app_audio"]) or "Application")
                mixers.append(3)
            if games and s.get("game_audio_track"):
                # Stays silent when the engine cannot add the game's audio source (older Windows).
                names.append("Game")
                mixers.append(GAME_TRACK - 1)
        for name, mixer in zip(names, mixers):
            with l.data({"bitrate": s.get('mic_bitrate' if name == 'Microphone' else 'audio_bitrate', 192)}) as data:
                enc = l.obs_audio_encoder_create(b"ffmpeg_aac", utf8(name), data, mixer, None)
            if not enc: raise RuntimeError(f"Could not create AAC encoder for {name}.")
            self.encoders.append(enc)
            audio.append(enc)
            l.obs_encoder_set_audio(enc, l.obs_get_audio())
        continuous = s.get("replay_mode") == "continuous"
        for kind, output_id in (("record", "ffmpeg_muxer"), ("replay", "ffmpeg_muxer" if continuous else "replay_buffer")):
            with l.data({"directory": str(self.staging), "format": "Replay_%CCYY-%MM-%DD_%hh-%mm-%ss",
                         "extension": "mkv", "allow_spaces": False, "max_time_sec": s["replay_seconds"],
                         "max_size_mb": max(512, int(s["bitrate"] * s["replay_seconds"] / 8000 * 1.5))}) as data:
                output = l.obs_output_create(utf8(output_id), utf8("ClipNest " + kind), data, None)
            if not output: raise RuntimeError(f"Could not create {kind} output.")
            self.outputs[kind] = output
            l.obs_output_set_video_encoder(output, videos[kind])
            for index, enc in enumerate(audio): l.obs_output_set_audio_encoder(output, enc, index)
            self.stop_events[kind] = threading.Event()
            def stopped(_param, calldata, kind=kind):
                code = C.c_longlong()
                l.calldata_get_data(calldata, b"code", C.byref(code), C.sizeof(code))
                self.stop_codes[kind] = code.value
                if kind == "record":
                    self.emit("RecordStateChanged", {"outputState": "STOPPED", "outputPath": self.record_path,
                              "outputActive": False, "code": code.value})
                if kind == "replay" and self.segment_save_requests:
                    requests, self.segment_save_requests = self.segment_save_requests, []
                    self.emit("ReplaySaveFailed", {"message": "Replay stopped before the requested split completed. Cached segments remain available.",
                                                   "requests": requests})
                if code.value:
                    self.emit("NativeWarning", {"message": f"{kind.capitalize()} stopped with error {code.value}: {decode(l.obs_output_get_last_error(self.outputs[kind]))}",
                              "output": kind, "code": code.value, "stopped": True})
                self.stop_events[kind].set()
            callback = SIGNAL(stopped)
            handler = l.obs_output_get_signal_handler(output)
            l.signal_handler_connect(handler, b"stop", callback, None)
            self.callbacks.append((handler, b"stop", callback))
        if continuous:
            def changed(_param, calldata):
                next_file = C.c_char_p()
                l.calldata_get_string(calldata, b"next_file", C.byref(next_file))
                previous, self.segment_path = self.segment_path, decode(next_file.value)
                requested, self.segment_save_requests = self.segment_save_requests, []
                if previous:
                    self.emit("ReplaySegmentClosed", {"path": previous, "next": self.segment_path, "save": requested})
            callback = SIGNAL(changed)
            handler = l.obs_output_get_signal_handler(self.outputs["replay"])
            l.signal_handler_connect(handler, b"file_changed", callback, None)
            self.callbacks.append((handler, b"file_changed", callback))
            return
        def saved(_param, _data):
            try:
                self.emit("ReplayBufferSaved", {"savedReplayPath": l.procedure(self.outputs["replay"], "get_last_replay", "path")})
            except Exception as exc:
                self.emit("NativeWarning", {"message": str(exc)})
        callback = SIGNAL(saved)
        handler = l.obs_output_get_signal_handler(self.outputs["replay"])
        l.signal_handler_connect(handler, b"saved", callback, None)
        self.callbacks.append((handler, b"saved", callback))

    def stop(self, kind):
        if not self.active(kind) and kind not in self.stopping:
            self.release_idle_capture()
            return
        # start() clears the event. A stop libobs already signalled, from an earlier
        # request or an output error, is never signalled again, so never clear it here.
        if kind not in self.stopping:
            self.stopping.add(kind)
            self.lib.obs_output_stop(self.outputs[kind])
        if not self.stopped(kind, 8):
            self.emit("NativeNotice", {"message": f"{kind.capitalize()} is slow to stop; asking the recorder to finish immediately."})
            # libobs still finalizes the muxer and emits its completion signal.
            # This is not process termination; queued tail frames may be omitted.
            self.lib.obs_output_force_stop(self.outputs[kind])
            if not self.stopped(kind, 3):
                raise RuntimeError(f"{kind.capitalize()} has not finished closing. Check native-engine.log.")
        self.stopping.discard(kind)
        if kind == "replay" and self.settings.get("replay_mode") == "continuous" and self.segment_path:
            self.emit("ReplaySegmentClosed", {"path": self.segment_path, "next": None, "save": False})
            self.segment_path = ""
        self.release_idle_capture()

    def stopped(self, kind, timeout):
        """libobs signals "stop" before its end_data_capture_thread detaches the
        encoders and clears active. A stop request in that gap is ignored and
        never signals again, so wait for both (every quit stalled, beta.9-2.1.0)."""
        deadline = time.monotonic() + timeout
        if not self.stop_events[kind].wait(timeout):
            return False
        while self.active(kind):
            if time.monotonic() >= deadline:
                return False
            time.sleep(.01)
        return True

    def start(self, kind):
        self.make_outputs()
        if self.active(kind): raise RuntimeError(f"{kind.capitalize()} is already active.")
        if kind == "record":
            self.record_path = str(self.staging / ("Recording_" + datetime.now().strftime("%Y-%m-%d_%H-%M-%S_%f") + ".mkv"))
            with self.lib.data({"path": self.record_path}) as data:
                self.lib.obs_output_update(self.outputs[kind], data)
        if kind == "replay" and self.settings.get("replay_mode") == "continuous":
            folder = self.staging / "_ReplayCache" / datetime.now().strftime("%Y%m%d_%H%M%S_%f")
            folder.mkdir(parents=True, exist_ok=False)
            self.segment_path = str(folder / "Segment_initial.mkv")
            self.segment_save_requests = []
            with self.lib.data({"path": self.segment_path, "directory": str(folder), "format": "Segment_%CCYY-%MM-%DD_%hh-%mm-%ss",
                                "extension": "mkv", "split_file": True, "allow_overwrite": False,
                                "max_time_sec": 2, "max_size_mb": 0}) as data:
                self.lib.obs_output_update(self.outputs[kind], data)
        self.stop_events[kind].clear()
        try:
            self.prepare_capture()
            if not self.lib.obs_output_start(self.outputs[kind]):
                reason = decode(self.lib.obs_output_get_last_error(self.outputs[kind]))
                raise RuntimeError(f"Could not start {kind}: {reason or 'check native-engine.log for the encoder error'}")
        except Exception:
            self.release_idle_capture()
            raise
        if kind == "record": self.record_start = time.monotonic()

    def properties(self, name, prop_name, *, kind=None):
        l = self.lib
        properties = l.obs_get_source_properties(utf8(kind)) if kind else l.obs_source_properties(self.inputs[name][0])
        if not properties: raise RuntimeError(f"No properties for {name}.")
        try:
            prop = l.obs_properties_get(properties, utf8(prop_name))
            if not prop: raise RuntimeError(f"No property {prop_name} on {name}.")
            fmt = l.obs_property_list_format(prop)
            if fmt not in (1, 3): raise RuntimeError("Unsupported device-list value format.")
            values = []
            for i in range(l.obs_property_list_item_count(prop)):
                value = decode(l.obs_property_list_item_string(prop, i)) if fmt == 3 else l.obs_property_list_item_int(prop, i)
                values.append({"itemName": decode(l.obs_property_list_item_name(prop, i)), "itemValue": value,
                               "itemEnabled": not l.obs_property_list_item_disabled(prop, i)})
            return {"propertyItems": values}
        finally: l.obs_properties_destroy(properties)

    def attach_meter(self, source, name):
        l = self.lib
        meter = l.obs_volmeter_create(0)
        if not meter: return
        last = [0.0]
        def update(_param, _magnitude, peak, _input_peak):
            now = time.monotonic()
            if now - last[0] < .1: return
            last[0] = now
            channels = []
            for i in range(2):
                db = float(peak[i])
                channels.append([0, 10 ** (db / 20) if math.isfinite(db) else 0.0, 0])
            self.emit("InputVolumeMeters", {"inputs": [{"inputName": name, "inputLevelsMul": channels}]})
        callback = METER(update)
        l.obs_volmeter_add_callback(meter, callback, None)
        if self.meters_shown:
            l.obs_volmeter_attach_source(meter, source)
        self.meters.append((meter, callback))
        self.source_meters[name] = meter

    def show_meters(self, shown):
        """OBS measures a source only while its meter is attached; nobody sees the meters behind a game."""
        self.meters_shown = shown
        for name, meter in self.source_meters.items():
            if shown:
                self.lib.obs_volmeter_attach_source(meter, self.inputs[name][0])
            else:
                self.lib.obs_volmeter_detach_source(meter)

    def reconnect_audio(self, sources):
        """Replace endpoint clients, keeping video and the three encoded tracks alive.

        Updating an unchanged WASAPI device ID does not restart OBS's audio client.
        Stage muted sources first, so allocation failure leaves old routing intact.
        """
        l = self.lib
        prepared = []
        try:
            for spec in sources:
                name = spec['inputName']
                old, kind = self.inputs[name]
                if not platforms.audio_kind(kind):
                    raise ValueError('Only system audio sources can be reconnected as audio.')
                with l.data({'device_id': spec['device_id'], 'use_device_timing': False}) as data:
                    source = l.obs_source_create(utf8(kind), utf8(name+' reconnecting'), data, None)
                if not source:
                    raise RuntimeError(f'Could not reconnect {name}. Existing audio routing is unchanged.')
                l.obs_source_set_muted(source, True)
                l.obs_source_set_audio_mixers(source, 0)
                item = l.obs_scene_add(self.scene, source)
                if not item:
                    l.obs_source_release(source)
                    raise RuntimeError(f'Could not attach {name}.')
                prepared.append((spec, source, item, old, kind))
        except Exception:
            for _, source, item, _, _ in prepared:
                l.obs_sceneitem_remove(item)
                l.obs_source_release(source)
            raise
        for spec, source, item, old, kind in prepared:
            name = spec['inputName']
            l.obs_source_set_muted(old, True)
            l.obs_source_set_audio_mixers(old, 0)
            l.obs_source_set_volume(source, spec['volume'])
            if name not in self.source_meters:
                self.attach_meter(source, name)
            elif self.meters_shown:
                l.obs_volmeter_attach_source(self.source_meters[name], source)
            l.obs_sceneitem_remove(self.items[name])
            l.obs_source_release(old)
            l.obs_source_set_name(source, utf8(name))
            self.inputs[name] = (source, kind)
            self.items[name] = item
            l.obs_source_set_audio_mixers(source, spec['mixers'])
            l.obs_source_set_muted(source, spec['muted'])
            print(f"Reconnected {name}: {spec['device_id']}", file=sys.stderr, flush=True)

    def capture_stats(self):
        l = self.lib
        return dict(fps=round(l.obs_get_active_fps(), 1),
                    render_ms=round(l.obs_get_average_frame_time_ns()/1e6, 2),
                    total=l.obs_get_total_frames(), lagged=l.obs_get_lagged_frames(),
                    outputs={name: dict(frames=l.obs_output_get_total_frames(output),
                                       dropped=l.obs_output_get_frames_dropped(output))
                             for name, output in self.outputs.items() if self.active(name)})

    def call(self, method, a):
        if method == "Initialize": return self.initialize(a["settings"])
        if not self.started: raise RuntimeError("Native recorder is not initialized.")
        l = self.lib
        if method == 'ReconnectAudioSources':
            self.reconnect_audio(a['sources'])
            return {}
        if method == "GetSceneList": return {"scenes": [{"sceneName": "Capture"}] if self.scene else []}
        if method == "CreateScene":
            self.scene = l.obs_scene_create(b"Capture")
            if not self.scene: raise RuntimeError("Could not create capture scene.")
        elif method == "SetCurrentProgramScene": pass  # Attach only when an output starts.
        elif method == "GetInputKindList": return {"inputKinds": l.enumerate(l.obs_enum_input_types)}
        elif method == "GetInputList": return {"inputs": [{"inputName": n} for n in self.inputs]}
        elif method == "CreateInput":
            with l.data(a["inputSettings"]) as data:
                source = l.obs_source_create(utf8(a["inputKind"]), utf8(a["inputName"]), data, None)
            if not source: raise RuntimeError(f"Could not create {a['inputName']}.")
            self.inputs[a["inputName"]] = (source, a["inputKind"])
            self.input_settings[a["inputName"]] = dict(a["inputSettings"])
            item = l.obs_scene_add(self.scene, source)
            if not item: raise RuntimeError("Could not add input to scene.")
            self.items[a["inputName"]] = item
            if a.get("sceneItemEnabled") is False:
                l.obs_sceneitem_set_visible(item, False)
            if platforms.audio_kind(a["inputKind"]):
                l.obs_source_set_muted(source, True)
                if a.get("meter"):  # only sources the window shows a meter for
                    self.attach_meter(source, a["inputName"])
        elif method == "GetInputPropertiesListPropertyItems": return self.properties(a.get("inputName", a.get("inputKind")), a["propertyName"], kind=a.get("inputKind"))
        elif method == "SetInputSettings":
            self.input_settings.setdefault(a["inputName"], {}).update(a["inputSettings"])
            with l.data(a["inputSettings"]) as data: l.obs_source_update(self.inputs[a["inputName"]][0], data)
        elif method == "SetInputMute": l.obs_source_set_muted(self.inputs[a["inputName"]][0], a["inputMuted"])
        elif method == "SetInputVolume": l.obs_source_set_volume(self.inputs[a["inputName"]][0], a["inputVolumeMul"])
        elif method == "SetInputAudioTracks":
            mask = sum(1 << (int(track) - 1) for track, enabled in a["inputAudioTracks"].items() if enabled)
            l.obs_source_set_audio_mixers(self.inputs[a["inputName"]][0], mask)
        elif method == "SetMetersShown": self.show_meters(bool(a["shown"]))
        elif method == "GetSceneItemId": return {"sceneItemId": a["sourceName"]}
        elif method == "SetInputEnabled":
            # Disabled sources are not drawn but keep ticking, so a game hook stays attached.
            l.obs_source_set_enabled(self.inputs[a["inputName"]][0], bool(a["inputEnabled"]))
        elif method == "GetInputSettings":
            return {"inputSettings": l.source_settings(self.inputs[a["inputName"]][0])}
        elif method == "GetGameLayerState":
            source = self.inputs[a["inputName"]][0]
            return dict(l.game_hook(source), size=[l.obs_source_get_width(source), l.obs_source_get_height(source)])
        elif method == "SetSceneItemEnabled":
            # A hidden game_capture source stops showing, so OBS releases its hook.
            l.obs_sceneitem_set_visible(self.items[a["sceneItemId"]], bool(a["sceneItemEnabled"]))
        elif method == "SetSceneItemTransform":
            item, t = self.items[a["sceneItemId"]], a["sceneItemTransform"]
            if a["sceneItemId"] == "CN Screen":
                self.screen_transform = dict(t)
            if a["sceneItemId"] == "CN Screen" or a["sceneItemId"].startswith("CN Screen "):
                self.screen_transforms[a["sceneItemId"]] = dict(t)
            l.obs_sceneitem_set_pos(item, C.byref(Vec2(t["positionX"], t["positionY"])))
            l.obs_sceneitem_set_alignment(item, t["alignment"])
            l.obs_sceneitem_set_bounds_type(item, 2)
            l.obs_sceneitem_set_bounds_alignment(item, t["boundsAlignment"])
            l.obs_sceneitem_set_bounds(item, C.byref(Vec2(t["boundsWidth"], t["boundsHeight"])))
        elif method == "GetRecordStatus":
            self.release_idle_capture()
            elapsed = max(0, time.monotonic() - self.record_start) if self.active("record") else 0
            hours, rem = divmod(int(elapsed), 3600)
            minutes, seconds = divmod(rem, 60)
            return {"outputActive": self.active("record"), "replayActive": self.active("replay"),
                    "outputTimecode": f"{hours:02}:{minutes:02}:{seconds:02}",
                    "captureAttached": self.capture_attached, "captureMethod": self.capture_method,
                    "sourceSize": [l.obs_source_get_width(self.inputs["CN Screen"][0]), l.obs_source_get_height(self.inputs["CN Screen"][0])],
                    "stats": self.capture_stats()}
        elif method == "GetReplayBufferStatus": return {"outputActive": self.active("replay")}
        elif method == "StartRecord": self.start("record")
        elif method == "StartReplayBuffer": self.start("replay")
        elif method == "StopRecord":
            self.stop("record")
            return {"outputPath": self.record_path}
        elif method == "StopReplayBuffer": self.stop("replay")
        elif method == "SaveReplayBuffer":
            if not self.active("replay"): raise RuntimeError("Start replay before saving a clip.")
            # The request id travels with the save so its completion finds the right request.
            token = re.sub(r'[^0-9a-z-]', '', str(a.get("token", "")).lower())
            if self.settings.get("replay_mode") == "continuous":
                self.segment_save_requests.append(token)
                l.procedure(self.outputs["replay"], "split_file")
                return {}
            # Archiving removes the previous staging filename. Supply a fresh name
            # even for two saves within the same second so duplicate guards stay valid.
            with l.data({"format": "Replay_" + (token + "_" if token else "") + datetime.now().strftime("%Y-%m-%d_%H-%M-%S_%f")}) as data:
                l.obs_output_update(self.outputs["replay"], data)
            l.procedure(self.outputs["replay"], "save")
        else: raise RuntimeError(f"Unknown native-engine method: {method}")
        return {}

    def shutdown(self):
        if not self.started:
            if self.com_initialized:
                C.windll.ole32.CoUninitialize()
                self.com_initialized = False
            return
        errors = []
        for kind in ("record", "replay"):
            try:
                self.stop(kind)
            except Exception as exc:
                errors.append(str(exc))
        if errors:
            raise RuntimeError("; ".join(errors))
        # Files are closed. The controller now allows only a short teardown, and a
        # hang (seen during Windows audio-device changes) dumps every thread's stack.
        self.emit("OutputsFinalized", {})
        faulthandler.dump_traceback_later(6, exit=False)
        try:
            self.release_native()
        finally:
            faulthandler.cancel_dump_traceback_later()

    def release_native(self):
        l = self.lib
        for handler, name, callback in self.callbacks: l.signal_handler_disconnect(handler, name, callback, None)
        for output in self.outputs.values(): l.obs_output_release(output)
        for enc in self.encoders: l.obs_encoder_release(enc)
        for meter, callback in self.meters:
            l.obs_volmeter_remove_callback(meter, callback, None)
            l.obs_volmeter_destroy(meter)
        l.obs_set_output_source(0, None)
        for item in self.items.values(): l.obs_sceneitem_remove(item)
        self.items.clear()
        if self.scene:
            l.obs_scene_release(self.scene)
            self.scene = None
        for source, _ in self.inputs.values(): l.obs_source_release(source)
        self.inputs.clear()
        # Source destructors must finish while plugin globals still exist.
        l.obs_wait_for_destroy_queue()
        if self.ui_tasks is not None:
            self.ui_tasks.flush()
        l.obs_shutdown()
        if self.ui_tasks is not None:
            self.ui_tasks.close()
            self.ui_tasks = None
        self.outputs.clear()
        self.encoders.clear()
        self.callbacks.clear()
        self.meters.clear()
        self.started = False
        if self.com_initialized:
            C.windll.ole32.CoUninitialize()
            self.com_initialized = False


def main():
    from ..install_support import hold_install_mutex
    hold_install_mutex()
    faulthandler.enable(file=sys.stderr, all_threads=True)
    protocol = os.fdopen(os.dup(sys.stdout.fileno()), "w", encoding="utf-8", buffering=1)
    os.dup2(sys.stderr.fileno(), sys.stdout.fileno())
    lock = threading.Lock()
    def send(value):
        try:
            with lock:
                protocol.write(json.dumps(value, allow_nan=False) + "\n")
                protocol.flush()
        except (BrokenPipeError, OSError): pass
    engine = NativeEngine(lambda name, data: send({"event": name, "data": data}))
    try:
        for line in sys.stdin:
            request = {}
            try:
                request = json.loads(line)
                if request["method"] == "Shutdown":
                    engine.shutdown()
                    send({"id": request["id"], "result": {}})
                    break
                result = engine.call(request["method"], request.get("args", {}))
                send({"id": request["id"], "result": result})
            except Exception as exc:
                traceback.print_exc(file=sys.stderr)
                send({"id": request.get("id"), "error": str(exc)})
    finally:
        engine.shutdown()

if __name__ == "__main__": main()
