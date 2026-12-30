from __future__ import annotations

import copy
from ..winapi import wintypes
import math
import logging
import os
from pathlib import Path

from PySide6.QtCore import Qt, QTimer, QAbstractNativeEventFilter, QUrl, QSize, Signal, QEvent
from PySide6.QtGui import QDesktopServices, QIcon
from PySide6.QtWidgets import (QApplication, QWidget, QVBoxLayout, QHBoxLayout, QLabel,
    QPushButton, QTabWidget, QGroupBox, QFormLayout, QLineEdit, QSpinBox, QComboBox,
    QSlider, QProgressBar, QPlainTextEdit, QFileDialog, QMessageBox, QInputDialog,
    QSystemTrayIcon, QMenu, QScrollArea, QCheckBox, QLayout, QSizePolicy, QStackedWidget)

from ..config import APP_PRESETS, DATA, ENCODERS, HDR_ENCODERS, MAX_TRACKS, app_track_name, save_appearance as persist_appearance
from .. import __version__
from ..recorder.engine import AUTO_START_RETRIES, Engine, MIC, DESKTOP
from .. import autostart
from ..recorder.hotkeys import Hotkeys, parse_hotkey
from .shortcut_field import ShortcutField

from .theme import apply_theme, normalize_theme, steady_digits
from .notifications import Notifications
from .desktop import show_centered
from .window_frame import DesktopWindow
from .. import platforms
from ..recorder.system_events import SystemEvents


from .branding import app_icon as icon


class FitScrollArea(QScrollArea):
    """Asks for its content's current height. QScrollArea keeps the size its content had when it was
    set, so the Dial game list stayed as small as the empty list it started as."""
    def setWidget(self, widget):
        super().setWidget(widget)
        widget.installEventFilter(self)

    def eventFilter(self, watched, event):
        # The content's rows get their final size only once styled and laid out, after it changed.
        if watched is self.widget() and event.type() == QEvent.Type.LayoutRequest:
            QTimer.singleShot(0, self.updateGeometry)
        return False

    def sizeHint(self):
        hint = super().sizeHint()
        widget = self.widget()
        if widget is not None:
            frame = 2 * self.frameWidth()
            hint.setHeight(widget.sizeHint().height() + frame)
        return hint


def bundled_themes():
    """The themes shipped next to the app (Dial), where Load theme starts when no theme is loaded."""
    folder = Path(__file__).resolve().parents[2] / 'themes'
    return str(folder) if folder.is_dir() else ''


def muted(text=''):
    """Secondary text that wraps, styled by the theme's #muted rule."""
    label = QLabel(text)
    label.setObjectName('muted')
    label.setWordWrap(True)
    return label


class NativeHotkeys(QAbstractNativeEventFilter):
    def __init__(self, callback):
        super().__init__()
        self.callback = callback
        self.system_events = None

    def nativeEventFilter(self, event_type, message):
        if os.name == "nt" and bytes(event_type) in (b"windows_generic_MSG", b"windows_dispatcher_MSG"):
            msg = wintypes.MSG.from_address(int(message))
            if self.system_events is not None and msg.message in (0x0218, 0x02B1, 0x007E):
                try:
                    self.system_events.handle_message(msg.hWnd, msg.message, msg.wParam)
                except Exception:
                    logging.getLogger('clipnest').exception('Windows lifecycle event failed')
            if msg.message == 0x0312 and msg.wParam in (101, 102):
                self.callback("save_replay" if msg.wParam == 101 else "toggle_record")
                return True, 0
        return False, 0


class Window(DesktopWindow):
    shortcutPressed = Signal(str)  # from the extra-modifier watch thread; queued onto the GUI thread
    pttChanged = Signal(bool)  # the push-to-talk key, from the same watch thread

    def __init__(self, settings, preview=False):
        super().__init__(theme=normalize_theme(settings.get('ui_theme', 'dark')))
        self.settings = copy.deepcopy(settings)
        self.preview = preview
        self.connected = self.recording = self.replay = False
        self.closing = False
        self.allow_close = False
        self.quitting = False  # Exit was chosen, so the close is not just the window's X
        self.last_app = {}
        self.last_mic = None
        self.device_data = {}
        self.setWindowTitle(f"ClipNest {__version__} • Native recorder + editor")
        self.setWindowIcon(icon())
        self.resize(1260, 900)
        self.setMinimumSize(960, 600)
        self.set_glass_tint(settings.get("glass_tint", 46))
        self.current_theme = normalize_theme(self.settings.get("ui_theme", "dark"))
        from .external_theme import set_palette
        self.palette_error = ''
        try:
            set_palette(self.settings.get('theme_file', ''))
        except (OSError, ValueError) as exc:
            set_palette('')
            self.palette_error = f'External theme unavailable; using built-in colors. {exc}'
            logging.warning(self.palette_error)
        apply_theme(self, self.current_theme)
        self.engine = Engine(settings)
        self.shortcutPressed.connect(self.submit)
        self.pttChanged.connect(self.ptt_state)
        self.hotkeys = Hotkeys(self.shortcutPressed.emit, self.pttChanged.emit)
        self.ptt_down = False
        self.meters_shown = False
        self.capturing_shortcut = False
        self.notifications = Notifications(self.settings)
        self.native_filter = NativeHotkeys(self.submit)
        QApplication.instance().installNativeEventFilter(self.native_filter)
        self.system_events = SystemEvents(self, self.submit) if not preview else None
        self.native_filter.system_events = self.system_events

        shell = QWidget()
        shell.setObjectName('shell')
        outer = QHBoxLayout(shell)
        outer.setContentsMargins(0, 0, 0, 0)
        outer.setSpacing(0)
        rail = self.rail = QWidget()
        rail.setObjectName('rail')
        rail.setFixedWidth(200)
        navigation = QVBoxLayout(rail)
        navigation.setContentsMargins(16, 24, 16, 16)
        brand = QLabel('ClipNest')
        brand.setObjectName('brand')
        brand_row = QHBoxLayout()
        emblem = QLabel()
        emblem.setPixmap(self.windowIcon().pixmap(32, 32))
        brand_row.addWidget(emblem)
        brand_row.addWidget(brand, 1)
        navigation.addLayout(brand_row)
        navigation.addSpacing(24)
        self.nav_buttons = {}
        for index, label in ((0, 'Capture'), (2, 'Clips && games')):  # Settings is in the menu bar
            button = self.button(label, lambda checked=False, i=index: self.show_page(i), 'nav')
            button.setIcon(QIcon(str(Path(__file__).parent.parent/'assets'/('ui-'+{0:'capture', 2:'clips'}[index]+'.svg'))))
            button.setIconSize(QSize(22, 22))
            button.setCheckable(True)
            self.nav_buttons[index] = button
            navigation.addWidget(button)
        from .game_gallery import GameRail
        self.game_rail = GameRail(self.settings['output'])  # the Dial theme's game list
        self.game_rail.chosen.connect(self.open_game)
        self.game_rail_scroll = FitScrollArea()
        self.game_rail_scroll.setWidgetResizable(True)
        self.game_rail_scroll.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        self.game_rail_scroll.setFrameShape(QScrollArea.Shape.NoFrame)
        self.game_rail_scroll.setStyleSheet('QScrollArea, QScrollArea > QWidget > QWidget { background: transparent; }')
        self.game_rail_scroll.setWidget(self.game_rail)
        self.game_rail_scroll.setSizePolicy(QSizePolicy.Policy.Preferred, QSizePolicy.Policy.Maximum)
        self.game_rail_scroll.hide()
        navigation.addSpacing(8)
        navigation.addWidget(self.game_rail_scroll)
        navigation.addSpacing(16)
        navigation.addWidget(self.button('Open clip editor', self.open_editor, 'quiet'))
        navigation.addStretch()
        self.connection_badge = QLabel('ENGINE OFFLINE')
        self.connection_badge.setObjectName('chip')
        navigation.addWidget(self.connection_badge)
        navigation.addSpacing(12)
        navigation.addWidget(self.button('Minimize to tray', self.hide_to_tray, 'quiet'))
        version = self.version_label = QLabel(f'v{__version__}')
        version.setObjectName('muted')
        navigation.addWidget(version)
        outer.addWidget(rail)
        content = QWidget()
        content.setObjectName('content')
        layout = QVBoxLayout(content)
        layout.setContentsMargins(24, 24, 24, 24)
        layout.setSpacing(16)
        self.header_bar = QWidget()  # hidden in the Dial theme, whose pages carry their own titles
        header = QHBoxLayout(self.header_bar)
        header.setContentsMargins(0, 0, 0, 0)
        headings = QVBoxLayout()
        self.page_title = QLabel('Capture dashboard')
        self.page_title.setObjectName('pageTitle')
        headings.addWidget(self.page_title)
        self.page_description = QLabel('Your next highlight starts here.')
        self.page_description.setObjectName('muted')
        self.page_description.hide()
        header.addLayout(headings, 1)
        header.addWidget(self.button('Open clips folder', self.open_folder, 'quiet'))
        header.addWidget(self.button('Browse all clips', self.browse_library, 'quiet'))
        header.addWidget(self.button('Open editor', self.open_editor, 'quiet'))
        header.addWidget(self.button('Register game folder', self.map_game, 'quiet'))
        layout.addWidget(self.header_bar)
        self.status = QLabel('Ready to connect  •  Start the engine to enable capture')
        self.status.setObjectName('status')
        self.status.setWordWrap(True)
        layout.addWidget(self.status)
        self.tabs = QTabWidget()
        self.tabs.tabBar().hide()
        self.tabs.setDocumentMode(True)
        layout.addWidget(self.tabs, 1)
        self.build_capture()
        self.build_settings()
        self.build_clips()
        self.tabs.currentChanged.connect(self.page_changed)
        self.page_changed(0)
        self.editor = None
        outer.addWidget(content, 1)
        self.setCentralWidget(shell)
        menu = self.menuBar().addMenu("File")
        menu.addAction("Open clip editor…", self.open_editor)
        menu.addAction("Open clips folder", self.open_folder)
        menu.addAction("Browse all clips…", self.browse_library)
        menu.addAction("Register game folder…", self.map_game)
        menu.addAction("FFmpeg folder…", self.choose_ffmpeg_folder)
        menu.addAction("Open app diagnostics", lambda: self.open_path(DATA))
        menu.addAction("Reconnect capture now", lambda: self.submit("recover_capture", "Manual capture reconnect"))
        menu.addAction("Open recorder logs", lambda: self.open_path(DATA / "native-engine.log"))
        menu.addSeparator()
        menu.addAction("Exit", self.exit_app)
        self.settings_action = self.menuBar().addAction("Settings")
        self.settings_action.triggered.connect(lambda: self.show_page(1))
        help_menu = self.menuBar().addMenu("Help")
        help_menu.addAction("Read setup and limitations", lambda: self.open_path(Path(__file__).resolve().parents[2] / "README.md"))
        self.tray = QSystemTrayIcon(self.windowIcon(), self)
        self.tray.setToolTip("ClipNest")
        tray_menu = QMenu()
        tray_menu.addAction("Show ClipNest", self.show_normal)
        tray_menu.addAction("Save replay", lambda: self.submit("save_replay"))
        tray_menu.addAction("Start / stop recording", lambda: self.submit("toggle_record"))
        tray_menu.addAction("Exit", self.exit_app)
        self.tray.setContextMenu(tray_menu)
        self.tray.activated.connect(lambda reason: self.show_normal() if reason == QSystemTrayIcon.ActivationReason.Trigger else None)
        if not preview:
            self.tray.show()
            self.engine.state.connect(self.update_state)
            self.engine.devices.connect(self.update_devices)
            self.engine.message.connect(self.log)
            self.engine.error.connect(self.show_error)
            self.engine.saved.connect(self.clip_saved)
            self.engine.notification.connect(self.capture_notice)
            self.engine.meters.connect(self.update_meters)
            self.engine.applied.connect(self.settings_applied)
            self.engine.shutdown_done.connect(self.shutdown_complete)
            self.engine.start()
            self.register_hotkeys()
            if self.settings.get('auto_replay'):
                self.submit('auto_start', AUTO_START_RETRIES)
            self.command_server = None
            if platforms.LINUX:
                from ..commands import CommandServer
                self.command_server = CommandServer(self, self.submit)
        self.volume_timer = QTimer(self)
        self.volume_timer.setSingleShot(True)
        self.volume_timer.setInterval(150)  # a slider drag saves the volume once, not at every step
        self.volume_timer.timeout.connect(self.update_mic)
        self.volume.valueChanged.connect(self.volume_timer.start)
        self.mode.currentTextChanged.connect(self.mic_mode_changed)

    def button(self, text, callback, name=None):
        result = QPushButton(text)
        result.clicked.connect(callback)
        if name:
            result.setObjectName(name)
        return result

    def show_page(self, index):
        """A rail button: its page, and on the Clips page the gallery rather than a clip left open."""
        if self.quick_player is not None and self.clips_stack.currentWidget() is self.quick_player:
            self.quick_player.back()
        self.tabs.setCurrentIndex(index)

    def page_changed(self, index):
        titles = {0: ('Capture', ''),
                  1: ('Settings', ''),
                  2: ('Clips & games', '')}
        title, description = titles[index]
        self.page_title.setText(title)
        self.page_description.setText(description)
        if index != 2:
            self.game_rail.choose_none()
        self.show_header()
        for i, button in self.nav_buttons.items():
            button.setChecked(i == index)
        self.update_meter_visibility()

    def update_meter_visibility(self):
        """The recorder measures audio levels only while the Capture page is on screen."""
        shown = self.isVisible() and not self.isMinimized() and self.tabs.currentIndex() == 0
        if shown != self.meters_shown and not self.preview and not self.closing:
            self.meters_shown = shown
            self.engine.submit('meters', shown)

    def showEvent(self, event):
        super().showEvent(event)
        self.update_meter_visibility()

    def hideEvent(self, event):
        super().hideEvent(event)
        self.update_meter_visibility()

    def changeEvent(self, event):
        super().changeEvent(event)
        if hasattr(self, 'tabs'):  # style and state changes arrive before __init__ ends
            self.update_meter_visibility()

    def card_heading(self, title, symbol):
        widget = QWidget()
        row = QHBoxLayout(widget)
        row.setContentsMargins(0, 0, 0, 6)
        row.setSpacing(10)
        picture = QLabel()
        picture.setPixmap(QIcon(str(Path(__file__).parent.parent/'assets'/f'ui-{symbol}.svg')).pixmap(25, 25))
        row.addWidget(picture)
        label = QLabel(title)
        label.setObjectName('cardTitle')
        row.addWidget(label, 1)
        return widget

    def build_capture(self):
        page = QWidget()
        page.setObjectName('capturePage')
        layout = QVBoxLayout(page)
        layout.setSizeConstraint(QLayout.SizeConstraint.SetMinimumSize)
        layout.setContentsMargins(0, 0, 10, 6)
        layout.setSpacing(16)
        row = QHBoxLayout()
        self.category = QLabel('Saving to  /  Desktop')
        self.category.setObjectName('chip')
        row.addWidget(self.category)
        row.addStretch()
        self.connect_btn = self.button('Start engine', lambda: self.submit('connect'), 'primary')
        row.addWidget(self.connect_btn)
        layout.addLayout(row)
        cards = QHBoxLayout()
        cards.setSpacing(16)
        replay = QGroupBox()
        replay.setObjectName('captureCard')
        body = QVBoxLayout(replay)
        body.addWidget(self.card_heading('Instant replay', 'replay'))
        self.replay_metric = QLabel(f"{self.settings['replay_seconds']} sec")
        self.replay_metric.setObjectName('metric')
        body.addWidget(self.replay_metric)
        self.buffer_label = muted('Replay duration')
        body.addWidget(self.buffer_label)
        body.addSpacing(12)
        buttons = QHBoxLayout()
        self.replay_btn = self.button('Start replay', lambda: self.submit('toggle_replay'))
        self.save_btn = self.button('Save replay', lambda: self.submit('save_replay'), 'primary')
        buttons.addWidget(self.replay_btn)
        buttons.addWidget(self.save_btn)
        body.addLayout(buttons)
        cards.addWidget(replay, 1)
        recording = QGroupBox()
        recording.setObjectName('captureCard')
        body = QVBoxLayout(recording)
        body.addWidget(self.card_heading('Recording', 'record'))
        self.record_metric = steady_digits(QLabel('00:00:00'))
        self.record_metric.setObjectName('metric')
        body.addWidget(self.record_metric)
        self.record_hint = QLabel('Elapsed time')
        self.record_hint.setObjectName('muted')
        body.addWidget(self.record_hint)
        body.addSpacing(12)
        self.record_btn = self.button('Start recording', lambda: self.submit('toggle_record'), 'record')
        body.addWidget(self.record_btn)
        cards.addWidget(recording, 1)
        layout.addLayout(cards)
        for button in (self.replay_btn, self.save_btn, self.record_btn):
            button.setEnabled(False)
        self.shortcut_label = muted()
        layout.addWidget(self.shortcut_label)
        self.update_shortcut_label()
        self.performance = muted('Capture statistics appear while the engine is running.')
        layout.addWidget(self.performance)
        lower = QHBoxLayout()
        lower.setSpacing(16)
        audio = QGroupBox()
        audio.setObjectName('captureCard')
        form = QFormLayout(audio)
        form.setSizeConstraint(QLayout.SizeConstraint.SetMinimumSize)
        form.setVerticalSpacing(16)
        form.setHorizontalSpacing(24)
        form.setLabelAlignment(Qt.AlignmentFlag.AlignLeft | Qt.AlignmentFlag.AlignVCenter)
        form.addRow(self.card_heading('Audio', 'audio'))
        self.mode = QComboBox()
        self.mode.setMinimumHeight(40)
        self.mode.setSizePolicy(QSizePolicy.Policy.Expanding, QSizePolicy.Policy.Fixed)
        self.mode.addItems(['Always on', 'Push to talk', 'Muted'])
        self.mode.setCurrentText(self.settings['mic_mode'])
        form.addRow('Microphone', self.mode)
        volume_row = QHBoxLayout()
        self.volume = QSlider(Qt.Orientation.Horizontal)
        self.volume.setRange(0, 200)
        self.volume.setValue(self.settings['mic_volume'])
        self.volume_label = QLabel(f'{self.volume.value()}%')
        self.volume.valueChanged.connect(lambda n: self.volume_label.setText(f'{n}%'))
        volume_row.addWidget(self.volume)
        volume_row.addWidget(self.volume_label)
        form.addRow('Gain', volume_row)
        self.mic_meter, self.desktop_meter = QProgressBar(), QProgressBar()
        for meter in (self.mic_meter, self.desktop_meter):
            meter.setRange(0, 100)
            meter.setValue(0)
            meter.setTextVisible(False)
        form.addRow('Microphone', self.mic_meter)
        form.addRow('Desktop', self.desktop_meter)
        self.mic_label = muted('Separate Mix, Desktop and Microphone tracks')
        form.addRow(self.mic_label)
        lower.addWidget(audio, 1)
        activity = QGroupBox()
        activity.setObjectName('captureCard')
        activity_layout = QVBoxLayout(activity)
        activity_layout.addWidget(self.card_heading('Recent activity', 'activity'))
        self.messages = QPlainTextEdit()
        self.messages.setReadOnly(True)
        self.messages.setMaximumBlockCount(250)
        self.messages.setPlaceholderText('Saves, status updates and errors appear here.')
        self.messages.setMaximumHeight(160)
        activity_layout.addWidget(self.messages)
        lower.addWidget(activity, 1)
        layout.addLayout(lower)
        layout.addStretch(1)
        self.capture_scroll = QScrollArea()
        self.capture_scroll.setWidgetResizable(True)
        self.capture_scroll.setHorizontalScrollBarPolicy(Qt.ScrollBarPolicy.ScrollBarAlwaysOff)
        self.capture_scroll.setWidget(page)
        from .dial_page import DialPage
        self.dial_page = DialPage(self)
        self.capture_stack = QStackedWidget()  # the classic capture page, or the Dial when the theme asks for it
        self.capture_stack.addWidget(self.capture_scroll)
        self.capture_stack.addWidget(self.dial_page)
        self.tabs.addTab(self.capture_stack, 'Capture')
        self.apply_layout()

    def apply_layout(self):
        """The theme's layout. The Dial theme has its own Capture page, its games in the left menu and its own
        Clips page; the classic layout keeps the Clips & games button and the gallery with filters."""
        from .external_theme import active_layout
        dial = active_layout() == 'dial'
        self.capture_stack.setCurrentIndex(1 if dial else 0)
        if hasattr(self, 'game_rail'):
            self.rail.setFixedWidth(224 if dial else 200)
            self.game_rail_scroll.setVisible(dial)
            self.nav_buttons[2].setVisible(not dial)
            self.connection_badge.setVisible(not dial)
            self.version_label.setVisible(not dial)
            if dial:
                self.game_rail.refresh()
        if hasattr(self, 'tabs'):
            self.show_header()
        if hasattr(self, 'clips_stack') and self.clips_stack.currentWidget() in (self.clips_page, self.game_gallery):
            self.clips_stack.setCurrentWidget(self.gallery_page())

    def show_header(self):
        """The page title and its buttons, and the status line except on the Dial theme's Clips page."""
        from .external_theme import active_layout
        dial = active_layout() == 'dial'
        self.header_bar.setVisible(not dial)
        self.status.setVisible(not (dial and self.tabs.currentIndex() == 2))

    def gallery_page(self):
        from .external_theme import active_layout
        return self.game_gallery if active_layout() == 'dial' else self.clips_page

    def open_game(self, name):
        """A game in the Dial theme's left menu: its clips on the Clips page."""
        if self.quick_player is not None and self.clips_stack.currentWidget() is self.quick_player:
            self.quick_player.release()
        self.game_gallery.show_game(name)
        self.clips_stack.setCurrentWidget(self.game_gallery)
        self.tabs.setCurrentIndex(2)
        self.game_gallery.list.setFocus()  # Left and Right then step through the clip

    def switch_capture(self, target):
        """The Dial's capture switch. Capture settings apply only while replay is stopped, so replay stops around
        the change and starts again. False when the change cannot be made now."""
        index = self.capture_target.findData(target)
        if self.recording or index < 0:
            self.show_error('Stop recording before switching between screen and game capture.')
            return False
        self.capture_target.setCurrentIndex(index)
        restart = self.connected and self.replay
        if restart:
            self.submit('toggle_replay')
        self.apply_settings()
        if restart:
            self.submit('toggle_replay')
        return True

    def spin(self, low, high, value, suffix=""):
        control = QSpinBox()
        control.setRange(low, high)
        control.setValue(value)
        control.setSuffix(suffix)
        return control

    def build_settings(self):
        page = QWidget()
        layout = QVBoxLayout(page)
        layout.setContentsMargins(0, 0, 0, 0)
        self.settings_pages = QTabWidget()
        layout.addWidget(self.settings_pages, 1)
        def section(name, title, description):
            root = QWidget()
            body = QVBoxLayout(root)
            body.setContentsMargins(0, 16, 0, 0)
            group = QGroupBox(title)
            form = QFormLayout(group)
            form.setVerticalSpacing(16)
            form.setHorizontalSpacing(24)
            form.setLabelAlignment(Qt.AlignmentFlag.AlignLeft | Qt.AlignmentFlag.AlignVCenter)
            form.setFieldGrowthPolicy(QFormLayout.FieldGrowthPolicy.AllNonFixedFieldsGrow)
            form.addRow(muted(description))
            body.addWidget(group)
            body.addStretch()
            scroll = QScrollArea()
            scroll.setWidgetResizable(True)
            scroll.setWidget(root)
            self.settings_pages.addTab(scroll, name)
            return form
        form = section('Capture', 'CAPTURE / STORAGE', 'Choose your display, recording folder and replay behavior.')
        self.output = QLineEdit(self.settings['output'])
        output_row = QHBoxLayout()
        output_row.addWidget(self.output)
        output_row.addWidget(self.button('Browse', self.choose_output))
        form.addRow('Save clips to', output_row)
        self.storage_limit = self.spin(0, 1000000, self.settings.get('storage_limit_gb', 0), ' GB')
        self.storage_limit.setSpecialValueText('Unlimited')
        self.storage_limit.setToolTip('Advisory limit only. Recording continues and clips are never automatically deleted.')
        form.addRow('Library limit (warning only)', self.storage_limit)
        from ..recorder.replay import RECOVERY_BUDGET, cache_usage
        self.recovery_usage = muted(f"{cache_usage(self.settings['output'])/1e9:.2f} GB in the replay cache · "
                                    f"files kept after a damaged segment are capped at {RECOVERY_BUDGET/1e9:g} GB, oldest deleted first. "
                                    "Finished clips are never deleted.")
        form.addRow('Replay recovery files', self.recovery_usage)
        self.seconds = self.spin(5, 1800, self.settings['replay_seconds'], ' sec')
        form.addRow('Replay duration', self.seconds)
        self.replay_mode = QComboBox()
        self.replay_mode.addItem('Classic · last X seconds', 'classic')
        self.replay_mode.addItem('Continuous · consecutive clips', 'continuous')
        self.replay_mode.setCurrentIndex(self.replay_mode.findData(self.settings.get('replay_mode', 'classic')))
        form.addRow('Replay behavior', self.replay_mode)
        self.capture_target = QComboBox()
        self.capture_target.addItem("Games only · never the desktop or other apps", "games")
        self.capture_target.addItem("Entire display", "display")
        self.capture_target.addItem("All displays · stitched into one video", "displays")
        self.capture_target.addItem("Individual window", "window")
        self.capture_target.addItem("Game capture · osu! / fullscreen games", "game")
        if platforms.LINUX:
            # Games only and window capture need Windows game hooks.
            for value in ("games", "displays", "window", "game"):
                self.capture_target.removeItem(self.capture_target.findData(value))
        self.capture_target.setCurrentIndex(max(0, self.capture_target.findData(self.settings.get("capture_target", "display"))))
        form.addRow("Capture", self.capture_target)
        self.monitor = QComboBox()
        self.monitor.addItem('Start engine to list monitors', None)
        form.addRow('Display', self.monitor)
        self.capture_method = QComboBox()
        for label, value in (('Windows Graphics Capture', 2), ('Automatic', 0), ('DXGI Desktop Duplication', 1)):
            self.capture_method.addItem(label, value)
        self.capture_method.setCurrentIndex(self.capture_method.findData(self.settings.get('capture_method', 2)))
        form.addRow('Display method', self.capture_method)
        self.game_layer = QCheckBox('Hook games that hide from display capture, like VALORANT')
        self.game_layer.setChecked(self.settings.get('game_layer', True))
        self.game_layer.setToolTip('Some games, including VALORANT, are missing from display capture and record as the desktop behind them. '
                                   'This adds OBS game capture above the display while one of those games is fullscreen on this monitor. '
                                   'Other games are never hooked, since display capture already records them. '
                                   'Display capture and your method choice stay unchanged.')
        form.addRow('', self.game_layer)
        self.game_audio_mode = QComboBox()
        for label, value in (('Everything you hear', 'all'), ('Only the game', 'only'),
                             ('Everything, plus the game on its own track', 'track')):
            self.game_audio_mode.addItem(label, value)
        mode = 'only' if self.settings.get('game_audio_only') else 'track' if self.settings.get('game_audio_track') else 'all'
        self.game_audio_mode.setCurrentIndex(self.game_audio_mode.findData(mode))
        self.game_audio_mode.setToolTip('Everything (default): the Mix and Desktop tracks record everything you hear.\n'
                                        'Only the game: they record only the game, so browsers, music and calls never reach clips.\n'
                                        'Own track: Mix and Desktop still record everything, and an extra Game track holds only the game. '
                                        'In the editor, keep Game and Microphone and uncheck Mix and Desktop to leave music out.\n'
                                        'The microphone track is unchanged. Needs Windows 10 version 2004 or newer.')
        form.addRow('Game audio', self.game_audio_mode)
        self.guess_fullscreen = QCheckBox('Also treat unknown fullscreen programs as games')
        self.guess_fullscreen.setChecked(bool(self.settings.get('guess_fullscreen_games')))
        self.guess_fullscreen.setToolTip('Off (default): Games only follows known games, games found in Steam or Epic, '
                                         'and programs you add with Register game folder.\n'
                                         'On: any other program that fills its monitor also counts, which can include apps like note-taking tools.')
        form.addRow('', self.guess_fullscreen)
        self.capture_form = form
        self.capture_window = QComboBox()
        self.capture_window.setMinimumContentsLength(20)
        self.capture_window.setSizeAdjustPolicy(QComboBox.SizeAdjustPolicy.AdjustToMinimumContentsLengthWithIcon)
        self.capture_window.addItem('Start engine, then refresh windows', self.settings.get('window_value', ''))
        self.window_options = QWidget()
        self.window_options_form = QFormLayout(self.window_options)
        self.window_options_form.setContentsMargins(24, 0, 0, 0)
        self.window_options_form.addRow('Window', self.capture_window)
        form.addRow(self.window_options)
        self.window_method = QComboBox()
        for label, value in (('Windows Graphics Capture', 2), ('Automatic', 0), ('BitBlt · older applications', 1)):
            self.window_method.addItem(label, value)
        self.window_method.setCurrentIndex(self.window_method.findData(self.settings.get('window_method', 2)))
        self.window_options_form.addRow('Window method', self.window_method)
        form.addRow(self.button('Refresh displays / windows', lambda: self.submit('refresh_devices')))
        form.addRow(muted('Select the game or window, then Apply. Title changes reconnect by application. For osu! or a blank window capture, try Game capture. Restore minimized games before recording. If the game runs as administrator, ClipNest may need the same privileges. Desktop audio records the selected system output.'))
        self.capture_target.currentIndexChanged.connect(self.update_capture_controls)
        self.update_capture_controls()
        form.addRow(muted('Continuous replay saves consecutive footage within the buffer duration. Older footage expires. Windows Graphics Capture can show a capture border; DXGI avoids it when supported.'))
        form = section('Video', 'VIDEO QUALITY', 'Recorder quality is separate from your editor export presets.')
        self.encoder = QComboBox()
        self.encoder.addItems(ENCODERS)
        self.encoder.setCurrentText(self.settings['encoder'])
        form.addRow('Encoder', self.encoder)
        self.nvenc_preset = QComboBox()
        for label, value in [('Fastest · P1', 'p1'), ('Efficient · P3', 'p3'), ('Balanced · P4', 'p4'), ('Quality · P5', 'p5')]:
            self.nvenc_preset.addItem(label, value)
        self.nvenc_preset.setCurrentIndex(self.nvenc_preset.findData(self.settings.get('nvenc_preset', 'p4')))
        form.addRow('NVENC effort', self.nvenc_preset)
        form.addRow(muted('Higher effort gives sharper detail at the same bitrate, mostly in fast motion, and uses more of the GPU.'))
        self.hdr = QCheckBox('Record in HDR (10-bit)')
        self.hdr.setChecked(bool(self.settings.get('hdr')))
        self.hdr.setToolTip('For HDR games with Windows HDR on. Needs AV1 (NVENC), AV1 (AMF) or HEVC (AMF).')
        self.hdr_allowed(self.encoder.currentText())
        self.encoder.currentTextChanged.connect(self.hdr_allowed)
        form.addRow('', self.hdr)
        form.addRow(muted('Needs AV1 (NVENC), AV1 (AMF) or HEVC (AMF). Discord, phones and SDR screens show HDR clips washed out, '
                          'so the editor exports an SDR copy for sharing by default.'))
        def show_effort(encoder, form=form):  # form is reassigned for later sections
            # Only NVENC has an effort preset; OBS's VAAPI encoder defines none.
            form.setRowVisible(self.nvenc_preset, 'NVENC' in encoder)
        self.encoder.currentTextChanged.connect(show_effort)
        show_effort(self.encoder.currentText())
        if platforms.LINUX:
            # HDR uses the Windows AMF/NVENC AV1 and HEVC encoders, which Linux OBS does not offer here.
            form.setRowVisible(self.hdr, False)
            form.setRowVisible(form.rowCount() - 1, False)
        resolution = QHBoxLayout()
        self.resolution_preset = QComboBox()
        for w, h in ((3840, 2160), (2560, 1440), (1920, 1080), (1600, 900), (1280, 720)):
            self.resolution_preset.addItem(f'{w} × {h}', f'{w}x{h}')
        self.resolution_preset.addItem('Custom', '')
        self.width = self.spin(64, 4096, self.settings['width'])
        self.height = self.spin(64, 4096, self.settings['height'])
        times = QLabel('×')
        resolution.addWidget(self.resolution_preset)
        resolution.addWidget(self.width)
        resolution.addWidget(times)
        resolution.addWidget(self.height)
        form.addRow('Resolution', resolution)

        def pick_resolution(_=None):
            size = self.resolution_preset.currentData()
            if size:
                w, h = map(int, size.split('x'))
                self.width.setValue(w)
                self.height.setValue(h)
            for widget in (self.width, times, self.height):
                widget.setVisible(not size)
        preset = self.resolution_preset.findData(f"{self.settings['width']}x{self.settings['height']}")
        self.resolution_preset.setCurrentIndex(preset if preset >= 0 else self.resolution_preset.count()-1)
        self.resolution_preset.currentIndexChanged.connect(pick_resolution)
        pick_resolution()
        self.fps = QComboBox()
        self.fps.addItems(['24', '30', '60', '90', '120'])
        self.fps.setCurrentText(str(self.settings['fps']))
        form.addRow('Frame rate', self.fps)
        self.bitrate = self.spin(1000, 200000, self.settings['bitrate'], ' Kbps')
        self.bitrate.setSingleStep(1000)
        form.addRow('Bitrate', self.bitrate)
        form = section('Audio', 'AUDIO DEVICES', 'Mix, Desktop and Microphone are saved as separate tracks, plus an optional application track. Live microphone controls are on the dashboard.')
        self.mic, self.output_device = QComboBox(), QComboBox()
        for control, key in ((self.mic, 'mic_device'), (self.output_device, 'desktop_device')):
            control.addItem('System default', 'default')
            if self.settings[key] != 'default':
                control.addItem('Saved device', self.settings[key])
                control.setCurrentIndex(1)
        form.addRow('Microphone', self.mic)
        form.addRow('Desktop output', self.output_device)
        self.app_audio = QComboBox()
        self.app_audio.addItem('Off', '')
        if self.settings.get('app_audio'):
            self.app_audio.addItem('Saved application', self.settings['app_audio'])
            self.app_audio.setCurrentIndex(1)
        self.app_audio.setToolTip('Records one application, such as Spotify or Discord, on an extra track you can mute or adjust in the editor. '
                                  'It still plays in the Desktop and Mix tracks. Stop capture and use Apply settings to change it.')
        form.addRow('Application track', self.app_audio)
        self.audio_layout = QComboBox()
        self.audio_layout.addItem('Standard · Mix, Desktop and Microphone', 'standard')
        self.audio_layout.addItem(f'One track per app · up to {MAX_TRACKS} sources you choose', 'apps')
        self.audio_layout.setCurrentIndex(max(0, self.audio_layout.findData(self.settings.get('audio_layout', 'standard'))))
        self.audio_layout.setToolTip('One track per app records each chosen app, the game and your microphone on separate tracks, '
                                     'so the editor can keep or cut each one. Mix and Desktop always contain every app; '
                                     'Windows cannot leave one app out of them. Stop capture and use Apply settings to change tracks.')
        form.addRow('Audio tracks', self.audio_layout)
        self.audio_form = form
        self.track_slots = []
        saved = self.settings.get('audio_tracks', [])
        for i in range(MAX_TRACKS):
            slot = QComboBox()
            self.fill_track_slot(slot, saved[i] if i < len(saved) else 'off', {})
            form.addRow(f'Track {i + 1}', slot)
            self.track_slots.append(slot)
        self.audio_layout.currentIndexChanged.connect(self.update_audio_controls)
        self.update_audio_controls()
        form.addRow(self.button('Refresh devices', lambda: self.submit('refresh_devices')))
        form.addRow(self.button('Apply / reconnect audio', self.apply_audio, 'quiet'))
        form.addRow(muted('Audio changes apply while capturing. System default follows Windows; a named device stays pinned. Playback follows the Windows output. Switching can leave a brief audio gap.'))
        self.audio_bitrate = QComboBox()
        self.mic_bitrate = QComboBox()
        for combo, key in ((self.audio_bitrate, 'audio_bitrate'), (self.mic_bitrate, 'mic_bitrate')):
            for value in (64, 96, 128, 160, 192, 256, 320):
                combo.addItem(f'{value} kb/s', value)
            combo.setCurrentIndex(combo.findData(self.settings.get(key, 192)))
        form.addRow('Clip audio (mix + desktop)', self.audio_bitrate)
        form.addRow('Microphone audio', self.mic_bitrate)
        form.addRow(muted('Bitrate changes take effect after stopping capture and choosing Apply settings.'))
        form = section('Shortcuts', 'KEYBOARD SHORTCUTS', 'Click a field and press your key or combination. Esc cancels. Apply settings to save.')
        self.replay_key = ShortcutField(self.settings['replay_key'])
        self.record_key = ShortcutField(self.settings['record_key'])
        self.ptt_key = ShortcutField(self.settings['ptt_key'])
        for field in (self.replay_key, self.record_key, self.ptt_key):
            field.capturing.connect(self.shortcut_capture)
        form.addRow('Save replay', self.replay_key)
        form.addRow('Start / stop recording', self.record_key)
        form.addRow('Push to talk', self.ptt_key)
        form = section('Notifications', 'SILENT ON-SCREEN NOTIFICATIONS', 'Small visual confirmations that disappear automatically. No sounds and no keyboard-focus changes.')
        self.notification_enabled = QCheckBox('Show capture notifications')
        self.notification_enabled.setChecked(self.settings.get('notifications_enabled', True))
        form.addRow(self.notification_enabled)
        self.export_sound = QCheckBox('Beep when an export finishes')
        self.export_sound.setChecked(self.settings.get('export_sound', True))
        form.addRow(self.export_sound)
        self.notification_corner = QComboBox()
        self.notification_corner.addItems(['Top right', 'Top left', 'Bottom right', 'Bottom left'])
        self.notification_corner.setCurrentText(self.settings.get('notification_corner', 'Top right'))
        form.addRow('Corner', self.notification_corner)
        self.notification_style = QComboBox()
        self.notification_style.addItem('Pill · icon and text', 'pill')
        self.notification_style.addItem('Icon only · smallest', 'icon')
        self.notification_style.setCurrentIndex(max(0, self.notification_style.findData(self.settings.get('notification_style', 'pill'))))
        self.notification_style.setToolTip('Icon only shows a green check for saved clips, a yellow dash while saving '
                                           'and a red warning sign for errors, with no text.')
        form.addRow('Style', self.notification_style)
        self.notification_screen = QComboBox()
        self.notification_screen.addItem('Display with the active app', '')
        for screen in QApplication.screens():
            self.notification_screen.addItem(screen.name(), screen.name())
        self.notification_screen.setCurrentIndex(max(0, self.notification_screen.findData(self.settings.get('notification_screen', ''))))
        form.addRow('Display', self.notification_screen)
        self.notification_seconds = self.spin(2, 10, self.settings.get('notification_seconds', 3), ' sec')
        form.addRow('Duration', self.notification_seconds)
        form.addRow(self.button('Preview notification', self.test_notification))
        form.addRow(muted('Errors stay visible for at least six seconds. Borderless games are recommended; exclusive fullscreen may hide desktop overlays.'))

        form = section('Startup', 'STARTUP', 'Have ClipNest ready without opening it or clicking anything.')
        self.launch_at_login = QCheckBox('Start ClipNest when you sign in' + ('' if platforms.LINUX else ' to Windows'))
        self.launch_at_login.setChecked(self.settings.get('launch_at_login', False))
        self.launch_at_login.setToolTip('ClipNest opens in the tray, not as a window.')
        form.addRow(self.launch_at_login)
        self.auto_replay = QCheckBox('Start the engine and replay whenever ClipNest opens')
        self.auto_replay.setChecked(self.settings.get('auto_replay', False))
        form.addRow(self.auto_replay)
        self.close_to_tray = QCheckBox('Keep ClipNest running in the tray when its window is closed')
        self.close_to_tray.setChecked(self.settings.get('close_to_tray', False))
        self.close_to_tray.setToolTip('To quit, choose Exit in the File menu or on the tray icon.')
        form.addRow(self.close_to_tray)

        form = section('Appearance', 'APPEARANCE', 'Your choices save automatically. Tint and refreshing glass update live. Switching the window frame between Classic and Glass requires a restart.')
        self.ui_theme = QComboBox()
        self.ui_theme.addItem('Classic dark', 'dark')
        self.ui_theme.addItem('Frosted glass', 'glass')
        self.ui_theme.setCurrentIndex(max(0, self.ui_theme.findData(self.current_theme)))
        self.ui_theme.currentIndexChanged.connect(self.preview_appearance)
        form.addRow('Window appearance', self.ui_theme)
        self.theme_file_label = QLabel(self.palette_error or self.settings.get('theme_file') or 'Built-in ClipNest colors')
        self.theme_file_label.setWordWrap(True)
        self.theme_file_label.setTextFormat(Qt.TextFormat.PlainText)
        form.addRow('Color theme file', self.theme_file_label)
        palette_row = QHBoxLayout()
        palette_row.addWidget(self.button('Load theme', self.choose_theme_file))
        palette_row.addWidget(self.button('Reload', self.reload_theme_file))
        palette_row.addWidget(self.button('Built-in colors', lambda: self.select_theme_file('')))
        form.addRow(palette_row)
        form.addRow(self.button('Save theme template', self.save_theme_template, 'quiet'))
        palette_note = QLabel('JSON color themes apply live to the recorder, editor and player. Edit the file, then Reload. Glass transparency is controlled separately below.')
        palette_note.setWordWrap(True)
        palette_note.setObjectName('muted')
        form.addRow(palette_note)
        effect = ('Glass shows your desktop through ClipNest with a dark tint. Desktops that blur transparent windows, such as Hyprland, frost it; others show it clearly. '
                  if platforms.LINUX else 'Glass reveals windows behind ClipNest with a dark tint and native blur. Windows Transparency effects must be enabled. ')
        glass_note = QLabel(effect + 'Drag the title bar to move, double-click to maximize, or drag any edge/corner to resize. Classic restores the standard title bar after restart. If needed, launch with --safe-ui.')
        glass_note.setWordWrap(True)
        glass_note.setObjectName('muted')
        form.addRow(glass_note)
        self.tint_slider = QSlider(Qt.Orientation.Horizontal)
        self.tint_slider.setRange(25, 85)
        self.tint_slider.setValue(self._glass_tint)
        self.tint_label = QLabel(f'{self._glass_tint}%')
        tint_row = QHBoxLayout()
        tint_row.addWidget(self.tint_slider, 1)
        tint_row.addWidget(self.tint_label)
        self.tint_slider.valueChanged.connect(self.preview_tint)
        form.addRow('Glass tint', tint_row)
        self.glass_status = muted(str(self.property('backdropMode') or 'Glass starts after saving and restarting.'))
        self.backdropChanged.connect(self.glass_status.setText)
        form.addRow('Current effect', self.glass_status)
        self.appearance_saved = muted('Appearance changes save automatically.')
        form.addRow(self.appearance_saved)
        if not platforms.LINUX:
            form.addRow(self.button('Open Windows transparency settings', lambda: QDesktopServices.openUrl(QUrl('ms-settings:colors')), 'quiet'))
        form.addRow(self.button('Refresh glass effect', self.refresh_backdrop, 'quiet'))
        form.addRow(self.button('Open running ClipNest folder', lambda: QDesktopServices.openUrl(QUrl.fromLocalFile(str(Path(__file__).resolve().parents[2]))), 'quiet'))

        row = QHBoxLayout()
        note = QLabel('Stop replay and recording before applying capture settings. Appearance can be changed separately without restarting the recorder.')
        note.setObjectName('muted')
        row.addWidget(note, 1)
        row.addWidget(self.button('Apply settings', self.apply_settings, 'primary'))
        layout.addLayout(row)
        self.tabs.addTab(page, 'Settings')

    def build_clips(self):
        page = QWidget()
        layout = QVBoxLayout(page)
        layout.setContentsMargins(0, 0, 0, 0)
        from .gallery import RecentGallery
        self.gallery = RecentGallery(self.settings['output'], self)
        self.gallery.opened.connect(self.watch_clips)
        self.quick_player = None
        self.clips = self.gallery.list
        layout.addWidget(self.gallery, 1)
        self.session_saves = 0
        self.clip_count = QLabel('SAVED THIS SESSION  /  0')
        self.clip_count.setObjectName('muted')
        layout.addWidget(self.clip_count)
        self.clips_stack = QStackedWidget()  # the gallery, or the clip being watched in its place
        self.clips_stack.addWidget(page)
        self.clips_page = page
        from .game_gallery import GameGallery
        self.game_gallery = GameGallery(self.settings['output'], self)  # the Dial theme's Clips page
        self.game_gallery.edit_requested.connect(self.open_editor)
        self.clips_stack.addWidget(self.game_gallery)
        self.tabs.addTab(self.clips_stack, 'Clips & games')

    def watch_clips(self, clips, index):
        """Play a clip on the Clips page, in place of the gallery."""
        if self.quick_player is None:
            from .gallery import QuickPlayer
            from .external_theme import apply_inline_palettes
            self.quick_player = QuickPlayer(self)
            self.quick_player.edit_requested.connect(self.open_editor)
            self.quick_player.closed.connect(self.show_gallery)
            self.clips_stack.addWidget(self.quick_player)
            apply_inline_palettes(self.quick_player)  # made after the window's theme was applied
        self.quick_player.open_clips(clips, index)
        self.clips_stack.setCurrentWidget(self.quick_player)
        self.tabs.setCurrentIndex(2)
        self.quick_player.setFocus()

    def show_gallery(self):
        self.clips_stack.setCurrentWidget(self.gallery_page())
        self.gallery.list.setFocus()

    def browse_library(self):
        from .clip_browser import ClipBrowser
        from .gallery import gallery_tools
        ffmpeg, _ = gallery_tools()
        browser = ClipBrowser(Path(self.settings['output']), ffmpeg, DATA/'thumbnails', self)
        if browser.exec() and browser.selected_path:
            clips = sorted(browser.clips, key=lambda c: c['modified'], reverse=True)
            index = next((i for i,c in enumerate(clips) if c['path'] == browser.selected_path), 0)
            self.watch_clips(clips, index)
        browser.deleteLater()

    def choose_theme_file(self):
        path, _ = QFileDialog.getOpenFileName(self, 'Load ClipNest theme', self.settings.get('theme_file', '') or bundled_themes(), 'ClipNest theme (*.json)')
        if path:
            self.select_theme_file(path)

    def reload_theme_file(self):
        self.select_theme_file(self.settings.get('theme_file', ''))

    def select_theme_file(self, path):
        from .external_theme import set_palette
        try:
            palette = set_palette(path)
        except (OSError, ValueError) as exc:
            QMessageBox.warning(self, 'Theme could not be loaded', str(exc))
            return
        self.settings['theme_file'] = str(path)
        self.preview_appearance()
        self.theme_file_label.setText(f"{palette['name']} — {path}" if palette else 'Built-in ClipNest colors')

    def save_theme_template(self):
        from .external_theme import active_palette, DEFAULT_COLORS
        from ..config import atomic_json
        path, _ = QFileDialog.getSaveFileName(self, 'Save editable theme template', 'ClipNest-theme.json', 'ClipNest theme (*.json)')
        if path:
            try:
                atomic_json(Path(path), active_palette() or dict(schema_version=1, name='My ClipNest theme', colors=DEFAULT_COLORS))
            except OSError as exc:
                QMessageBox.warning(self, 'Theme template', str(exc))

    def preview_appearance(self, *_):
        if not hasattr(self, "ui_theme"):
            return
        self.current_theme = apply_theme(self, self.ui_theme.currentData() or "dark")
        self.apply_layout()
        self.theme_secondary_windows()
        self.save_appearance()

    def theme_secondary_windows(self):
        """Keep already-open secondary windows visually in sync with the main window."""
        if self.editor is not None:
            apply_theme(self.editor, self.current_theme, '\nQPushButton { padding: 6px 9px; }')

    def preview_tint(self, value, save=True):
        self.set_glass_tint(value)
        self.tint_label.setText(f'{value}%')
        if getattr(self, 'editor', None) is not None:
            self.editor.set_glass_tint(value)
        if save and hasattr(self, 'appearance_saved'):
            self.save_appearance()

    def save_appearance(self):
        theme = normalize_theme(self.ui_theme.currentData())
        tint = self.tint_slider.value()
        try:
            if not self.preview:
                persist_appearance(theme, tint, self.settings.get("theme_file", ""))
        except (OSError, ValueError) as exc:
            self.appearance_saved.setText(f'Appearance could not be saved: {exc}')
            logging.exception('Appearance save failed')
            return
        self.settings.update(ui_theme=theme, glass_tint=tint)
        restart = theme != self._surface_theme
        self.appearance_saved.setText(('Preview only.' if self.preview else 'Saved.') +
            (' Restart ClipNest to change the window frame.' if restart else ' Tint and glass refresh update live.'))

    def notification_options(self):
        return dict(notifications_enabled=self.notification_enabled.isChecked(), export_sound=self.export_sound.isChecked(),
                    notification_corner=self.notification_corner.currentText(),
                    notification_style=self.notification_style.currentData(),
                    notification_screen=self.notification_screen.currentData() or '',
                    notification_seconds=self.notification_seconds.value())

    def test_notification(self):
        previous = self.notifications.settings
        self.notifications.settings = dict(self.settings, **self.notification_options())
        self.notifications.timer.stop()
        self.notifications.queue.clear()
        self.notifications.push('Clip saved', 'Your highlight is ready to edit', force=True)
        self.notifications.settings = previous

    def capture_notice(self, notice):
        if not self.closing:
            self.notifications.push(notice['title'], notice.get('detail', ''), notice.get('tone', 'success'))
            # The beep has its own setting, so it works with pop-up notifications off.
            if notice.get('sound') and self.export_sound.isChecked():
                from .notifications import export_beep
                export_beep()

    def ensure_editor(self):
        """The editor window, created on first use; finished exports and export-folder changes refresh the gallery."""
        if self.editor is None:
            from .editor import Editor
            self.editor = Editor(self)
            self.editor.exportCompleted.connect(lambda _path: self.gallery.refresh(automatic=True))
            self.editor.exportFolderChanged.connect(self.gallery.refresh)
        return self.editor

    def choose_ffmpeg_folder(self):
        # Reuse the editor's validation and preferences, without opening its window.
        if self.ensure_editor().busy():
            QMessageBox.information(self, 'FFmpeg folder', 'Wait for the current editor operation to finish before changing FFmpeg.')
            return
        self.editor.choose_tools(dialog_parent=self)
        self.gallery.refresh()

    def open_editor(self, path=None):
        self.ensure_editor().clips_folder = Path(self.settings["output"])
        show_centered(self.editor, self)
        if isinstance(path, str):
            self.editor.open_clip(path)

    def submit(self, command, data=None):
        if self.capturing_shortcut and command in ('save_replay', 'toggle_record'):
            return
        if self.preview:
            self.log("UI preview only. Run without --preview to capture.")
            return
        if not self.closing:
            if command == 'save_replay':
                self.notifications.push('Instant replay saving…', 'Save requested. Waiting for confirmation.', tone='progress')
            self.engine.submit(command, data)
        if command in ("connect", "auto_start"):
            self.connect_btn.setEnabled(False)
            self.status.setText("Connecting recorder...")

    def update_mic(self):
        if self.preview or self.closing:
            return
        mode, volume = self.mode.currentText(), self.volume.value()
        pressed = self.ptt_down and mode == "Push to talk" and not self.capturing_shortcut
        value = (mode, volume, pressed)
        if value != self.last_mic:
            self.engine.submit("mic", value)
            self.last_mic = value
            self.settings.update(mic_mode=mode, mic_volume=volume)

    def watched_ptt(self):
        return self.settings["ptt_key"] if self.mode.currentText() == "Push to talk" else None

    def mic_mode_changed(self, *_):
        self.hotkeys.set_ptt(self.watched_ptt())
        self.update_mic()

    def ptt_state(self, pressed):
        self.ptt_down = pressed
        self.update_mic()

    def update_state(self, data):
        if self.closing:
            return
        reconnected = data["connected"] and not self.connected
        self.connected = data["connected"]
        if reconnected:  # a fresh recorder needs the microphone state again
            self.last_mic = None
            self.update_mic()
        self.connection_badge.setText("ENGINE READY" if self.connected else "ENGINE OFFLINE")
        self.connect_btn.setEnabled(not self.connected)
        self.connect_btn.setText("Engine running" if self.connected else "Start engine")
        self.replay_btn.setEnabled(self.connected)
        self.record_btn.setEnabled(self.connected)
        if not self.connected:
            self.status.setText("Recorder offline  •  Start the engine to reconnect")
            self.recording = self.replay = False
            self.record_hint.setText("Capture stopped")
            self.record_metric.setText('00:00:00')
            self.replay_btn.setText('Start replay')
            self.record_btn.setText('Start recording')
            self.record_btn.setProperty('active', False)
            self.record_btn.style().unpolish(self.record_btn)
            self.record_btn.style().polish(self.record_btn)
            self.save_btn.setEnabled(False)
            self.dial_page.show_state(None)
            return
        stats = data.get('stats', {})
        if stats:
            self.performance.setText(f"{stats.get('fps', 0):.1f} fps · Render {stats.get('render_ms', 0):.2f} ms · Render lag {stats.get('lagged', 0)} / {stats.get('total', 0)} frames")
        self.recording, self.replay = data["recording"], data["replay"]
        self.last_app = data["app"]
        self.category.setText(f"Saving to  /  {self.last_app['category']}")
        self.replay_btn.setText("Stop replay" if self.replay else "Start replay")
        self.save_btn.setEnabled(self.replay and not data.get("saving"))
        self.record_btn.setText("Stop recording" if self.recording else "Start recording")
        self.record_metric.setText(data["timecode"] if self.recording else "00:00:00")
        self.record_hint.setText("Recording in progress" if self.recording else "Capture from start to finish")
        self.replay_metric.setText(f"{data['replay_seconds']} sec")
        if self.record_btn.property("active") != self.recording:
            self.record_btn.setProperty("active", self.recording)
            self.record_btn.style().unpolish(self.record_btn)
            self.record_btn.style().polish(self.record_btn)
        recording = f"Recording {data['timecode']}" if self.recording else "Manual recording off"
        capture = {0: "Automatic capture", 1: "DXGI capture", 2: "Windows Graphics Capture"}.get(data.get("capture_method"), "Screen capture") if data.get("capture_attached") else "Screen capture idle"
        if platforms.LINUX and data.get("capture_attached"):
            capture = "PipeWire screen share" if platforms.wayland() else "X11 screen capture"
        if data.get("game_layer") and data.get("capture_attached"):
            capture += " + game hook"
        if data.get("capture_target", "display") in ("window", "game"):
            capture = "Window capture" + (" active" if data.get("capture_attached") else " idle")
        if data.get("capture_target") == "games":
            game = data.get("game")
            capture = (f"Game capture · {game}" + ("" if data.get("game_visible") else " minimized, recording black")
                       if game else "Game capture · waiting for a game")
            if data.get("game_audio"):
                capture += " · game audio only"
            elif data.get("game_track"):
                capture += " · game audio on its own track"
        self.status.setText(f"{'Replay ON' if self.replay else 'Replay off'}  •  {recording}  •  {capture}")
        seconds, buffered = data["replay_seconds"], data.get("buffered")
        warmup = f" • Buffer warming up: {min(int(buffered), seconds)} / {seconds}s" if self.replay and buffered is not None and buffered < seconds else ""
        self.buffer_label.setText(f"Replay length: {seconds} seconds{warmup}")
        self.mic_label.setText(("Mic muted" if data.get("muted") else "Mic live") + f" • Push-to-talk key: {self.settings['ptt_key']}")
        self.dial_page.show_state(data)

    def update_audio_controls(self, *_):
        if platforms.LINUX:
            # The game track and per-app tracks use Windows process audio capture.
            for widget in [self.app_audio, self.audio_layout, *self.track_slots]:
                self.audio_form.setRowVisible(widget, False)
            self.update_capture_controls()
            return
        apps = self.audio_layout.currentData() == 'apps'
        self.audio_form.setRowVisible(self.app_audio, not apps)  # its app gets a track of its own instead
        for slot in self.track_slots:
            self.audio_form.setRowVisible(slot, apps)
        self.update_capture_controls()

    def fill_track_slot(self, slot, selected, running):
        """Track sources: Off, Mix, Desktop, Microphone, the game, Discord/Spotify/Chrome
        (even when closed) and the apps playing audio now, keyed by executable."""
        slot.clear()
        for label, value in (('Off', 'off'), ('Everything · Mix', 'mix'), ('Everything you hear · Desktop', 'desktop'),
                             ('Microphone', 'mic'), ("The game you're playing", 'game')):
            slot.addItem(label, value)
        apps = {window.split(':')[-1].casefold(): (name, window) for name, window in APP_PRESETS}
        for exe, (name, window) in running.items():
            apps.setdefault(exe, (name, window))
        for name, window in sorted(apps.values(), key=lambda pair: pair[0].casefold()):
            slot.addItem(name, 'app:' + window)
        if selected.startswith('app:'):
            exe = selected.split(':')[-1].casefold()
            index = next((i for i in range(slot.count()) if (slot.itemData(i) or '').split(':')[-1].casefold() == exe
                          and slot.itemData(i).startswith('app:')), -1)
            if index < 0:
                slot.addItem(f'{app_track_name(selected[4:]) or "Saved app"} (not running)', selected)
                index = slot.count() - 1
        else:
            index = slot.findData(selected)
        slot.setCurrentIndex(max(0, index))

    def update_capture_controls(self, *_):
        window = self.capture_target.currentData() in ("window", "game")
        display = self.capture_target.currentData() in ("display", "displays")
        self.monitor.setEnabled(self.capture_target.currentData() == "display")
        self.capture_method.setEnabled(display)
        self.game_layer.setVisible(display)
        apps = hasattr(self, 'audio_layout') and self.audio_layout.currentData() == 'apps'
        # One track per app has its own Game track choice.
        self.capture_form.setRowVisible(self.game_audio_mode, self.capture_target.currentData() == "games" and not apps)
        self.capture_form.setRowVisible(self.guess_fullscreen, self.capture_target.currentData() == "games")
        self.capture_window.setEnabled(window)
        self.window_method.setEnabled(self.capture_target.currentData() == "window")
        self.window_options.setVisible(window)
        self.window_options_form.setRowVisible(self.window_method, self.capture_target.currentData() == "window")
        if platforms.LINUX:
            for control in (self.capture_method, self.game_layer, self.game_audio_mode, self.guess_fullscreen):
                control.parentWidget().layout().setRowVisible(control, False)
            # The Wayland portal picks the display in its own dialog.
            self.monitor.parentWidget().layout().setRowVisible(self.monitor, not platforms.wayland())

    def update_devices(self, data):
        self.device_data = data
        selected_window = self.capture_window.currentData() or self.settings.get("window_value", "")
        self.capture_window.clear()
        self.capture_window.addItem("Select a window", "")
        for item in data.get("windows", []):
            if item.get("itemEnabled", True) and item.get("itemValue"):
                self.capture_window.addItem(item["itemName"], item["itemValue"])
        from ..recorder.window_selection import resolve_window
        selected_window = resolve_window(selected_window, data.get('windows', []))
        index = self.capture_window.findData(selected_window)
        if index < 0 and selected_window:
            self.capture_window.addItem("Unavailable saved window — restore it or select another", selected_window)
            index = self.capture_window.count()-1
        self.capture_window.setCurrentIndex(max(0, index))
        self.update_app_audio(data)
        for control, items, selected in [(self.mic, data["microphones"], self.settings["mic_device"]),
                                         (self.output_device, data["outputs"], self.settings["desktop_device"]),
                                         (self.monitor, data["monitors"], self.settings["monitor_value"])]:
            control.clear()
            for item in items:
                if item.get("itemEnabled", True):
                    control.addItem(item["itemName"], item["itemValue"])
            index = control.findData(selected)
            if index >= 0:
                control.setCurrentIndex(index)
            elif selected is not None:
                control.addItem('Unavailable saved device', selected)
                control.setCurrentIndex(control.count()-1)

    def update_app_audio(self, data):
        selected = self.app_audio.currentData() or ''
        self.app_audio.clear()
        self.app_audio.addItem('Off', '')
        apps = {}
        for item in data.get('audio_apps') or data.get('windows', []):
            value = item.get('itemValue') or ''
            if item.get('itemEnabled', True) and len(value.split(':')) == 3:
                # One entry per executable; the source matches by executable, not title.
                apps.setdefault(value.split(':')[-1].casefold(), (item['itemName'], value))
        for name, value in sorted(apps.values(), key=lambda pair: pair[0].casefold()):
            self.app_audio.addItem(name, value)
        running = {exe: (app_track_name(value) or name, value) for exe, (name, value) in apps.items()}
        for slot in self.track_slots:
            self.fill_track_slot(slot, slot.currentData() or 'off', running)
        if selected:
            exe = selected.split(':')[-1].casefold()
            index = next((i for i in range(self.app_audio.count())
                          if (self.app_audio.itemData(i) or '').split(':')[-1].casefold() == exe), -1)
            if index < 0:
                self.app_audio.addItem('Saved application (not running)', selected)
                index = self.app_audio.count() - 1
            self.app_audio.setCurrentIndex(index)

    def update_meters(self, levels):
        for name, meter in [(MIC, self.mic_meter), (DESKTOP, self.desktop_meter)]:
            db = 20 * math.log10(max(float(levels.get(name, 0)), .001))
            meter.setValue(round(max(0, min(100, (db + 60) / 60 * 100))))
        self.dial_page.show_meter('Microphone', self.mic_meter.value())
        self.dial_page.show_meter('Desktop', self.desktop_meter.value())

    def log(self, text):
        self.messages.appendPlainText(text)
        if self.closing:
            self.status.setText(text)

    def show_error(self, text):
        self.log("ERROR: " + text)
        if self.closing:
            self.status.setText("Still closing the recorder • See the message below")
            return
        self.connect_btn.setEnabled(not self.connected)
        self.status.setText("Action failed • See the message below")
        # Output-stop events already have a specific error notification.
        if 'stopped with error' not in text.lower() and 'native recorder connection lost' not in text.lower():
            self.notifications.push('ClipNest needs attention', text, 'error')

    def clip_saved(self, path):
        self.log("Saved: " + path)
        self.session_saves += 1
        self.clip_count.setText(f"SAVED THIS SESSION  /  {self.session_saves}")
        import time
        source = Path(path)
        try:
            stat = source.stat()
            size, modified = stat.st_size, stat.st_mtime
        except OSError:
            size, modified = 0, time.time()
        clip = dict(path=path, name=source.name, folder=source.parent.name, size=size, modified=modified)
        if not self.gallery.exported:
            self.gallery.listed([clip]+[c for c in self.gallery.clips if c['path'] != path][:23], [])
        QTimer.singleShot(150, lambda: self.gallery.refresh(automatic=True))
        self.remember_game_icon(source)
        if self.game_rail_scroll.isVisible():
            self.game_rail.refresh()
        QTimer.singleShot(150, lambda: self.game_gallery.refresh(automatic=True))

    def remember_game_icon(self, clip):
        """The game being captured made this clip; keep its program for the game's icon in the Dial theme."""
        from .game_gallery import known_icons, remember_icons
        folder, exe = clip.parent.name, self.last_app.get('exe') or ''
        known = known_icons().get(folder)
        if exe.lower().endswith('.exe') and self.last_app.get('category') == folder and not (known and Path(known).is_file()):
            try:
                remember_icons({folder: exe})
            except OSError:
                logging.exception('Game icon not remembered')

    def update_shortcut_label(self):
        self.shortcut_label.setText(f"Save replay: {self.settings['replay_key']}     Record: {self.settings['record_key']}")

    def register_hotkeys(self):
        if self.capturing_shortcut or self.closing:
            return
        try:
            self.hotkeys.configure(self.settings["replay_key"], self.settings["record_key"], self.watched_ptt())
        except ValueError as exc:
            self.show_error(str(exc))

    def shortcut_capture(self, active):
        # Releasing the keys lets the field receive them. The native filter and system
        # events stay: the filter is the only path WM_HOTKEY takes, and submit() already
        # ignores shortcuts while capturing. Removing it left new shortcuts dead until restart.
        self.capturing_shortcut = active
        if active:
            self.hotkeys.close()
            self.update_mic()  # the microphone closes while a push-to-talk key is being chosen
        elif not self.preview:
            self.register_hotkeys()

    def apply_audio(self):
        self.submit('apply_audio', dict(mic_device=self.mic.currentData() or self.settings['mic_device'],
                                       desktop_device=self.output_device.currentData() or self.settings['desktop_device']))

    def hdr_allowed(self, encoder):
        allowed = encoder in HDR_ENCODERS
        self.hdr.setEnabled(allowed)
        if not allowed:
            self.hdr.setChecked(False)

    def apply_settings(self):
        try:
            replay_key, record_key, ptt_key = [field.text().strip() for field in (self.replay_key, self.record_key, self.ptt_key)]
            parsed = []
            for label, value in (("Save replay shortcut", replay_key), ("Record shortcut", record_key), ("Push-to-talk key", ptt_key)):
                try:
                    parsed.append(parse_hotkey(value))
                except ValueError as exc:
                    raise ValueError(f"Settings not applied: {label}: {exc}") from exc
            if len(set(parsed)) != 3:
                raise ValueError("Use different keys for replay, recording, and push to talk.")
            if self.capture_target.currentData() in ("window", "game") and not self.capture_window.currentData():
                raise ValueError("Start the engine, refresh windows and select a window before applying.")
            data = copy.deepcopy(self.settings)
            data.update(output=self.output.text().strip(), storage_limit_gb=self.storage_limit.value(), replay_seconds=self.seconds.value(), replay_mode=self.replay_mode.currentData(),
                        encoder=self.encoder.currentText(), nvenc_preset=self.nvenc_preset.currentData(), hdr=self.hdr.isChecked(), capture_method=self.capture_method.currentData(), width=self.width.value(), height=self.height.value(),
                        capture_target=self.capture_target.currentData(), window_value=self.capture_window.currentData() or "", window_method=self.window_method.currentData(),
                        game_layer=self.game_layer.isChecked(), game_audio_only=self.game_audio_mode.currentData() == 'only',
                        game_audio_track=self.game_audio_mode.currentData() == 'track',
                        guess_fullscreen_games=self.guess_fullscreen.isChecked(),
                        app_audio=self.app_audio.currentData() or "",
                        audio_layout=self.audio_layout.currentData(),
                        audio_tracks=[slot.currentData() or 'off' for slot in self.track_slots],
                        fps=int(self.fps.currentText()), bitrate=self.bitrate.value(),
                        audio_bitrate=self.audio_bitrate.currentData(), mic_bitrate=self.mic_bitrate.currentData(),
                        mic_device=self.mic.currentData() or self.settings["mic_device"],
                        desktop_device=self.output_device.currentData() or self.settings["desktop_device"],
                        replay_key=replay_key, record_key=record_key, ptt_key=ptt_key,
                        launch_at_login=self.launch_at_login.isChecked(), auto_replay=self.auto_replay.isChecked(),
                        close_to_tray=self.close_to_tray.isChecked(),
                        ui_theme=self.ui_theme.currentData() or self.current_theme, glass_tint=self.tint_slider.value())
            data.update(self.notification_options())
            if self.monitor.currentData() is not None:
                data.update(monitor_value=self.monitor.currentData(), monitor_property=self.device_data.get("monitor_property", "monitor_id"))
            self.submit("apply", data)
        except ValueError as exc:
            self.show_error(str(exc))

    def settings_applied(self, data):
        data = dict(data, ui_theme=self.settings.get('ui_theme', self.current_theme),
                    theme_file=self.settings.get('theme_file', ''),
                    glass_tint=self.settings.get('glass_tint', self._glass_tint))
        self.settings = copy.deepcopy(data)
        self.tint_slider.blockSignals(True)
        self.tint_slider.setValue(self.settings.get('glass_tint', 46))
        self.tint_slider.blockSignals(False)
        self.preview_tint(self.tint_slider.value(), save=False)
        self.current_theme = normalize_theme(self.settings.get('ui_theme', 'dark'))
        apply_theme(self, self.current_theme)
        if hasattr(self, 'ui_theme'):
            index = self.ui_theme.findData(self.current_theme)
            if index >= 0 and self.ui_theme.currentIndex() != index:
                self.ui_theme.blockSignals(True)
                self.ui_theme.setCurrentIndex(index)
                self.ui_theme.blockSignals(False)
        self.theme_secondary_windows()
        self.dial_page.show_settings(self.settings)
        self.notifications.settings = self.settings
        self.gallery.storage.root = Path(data["output"])
        self.gallery.storage.quota = data.get("storage_limit_gb", 0)
        self.gallery.root = self.game_gallery.root = self.game_rail.root = Path(data["output"])
        self.gallery.refresh()
        self.game_rail.refresh()
        self.game_gallery.refresh(automatic=True)
        if self.editor is not None:
            self.editor.clips_folder = Path(data["output"])
        self.update_shortcut_label()
        self.register_hotkeys()
        self.last_mic = None
        self.update_mic()
        if not self.preview:
            try:
                autostart.sync(data.get('launch_at_login', False))
            except OSError as exc:
                logging.exception('Start at sign-in could not be changed')
                self.show_error(f'Start at sign-in could not be changed: {exc}')

    def choose_output(self):
        path = QFileDialog.getExistingDirectory(self, "Choose clips folder", self.output.text())
        if path:
            self.output.setText(path)

    def map_game(self):
        path = self.last_app.get("exe")
        if not path:
            self.show_error("Start the engine, focus the game, then return here.")
            return
        name, ok = QInputDialog.getText(self, "Register a game", f"Folder name for {Path(path).name}:")
        if ok and name.strip():
            self.settings["games"][path.casefold()] = name.strip()
            self.submit("map_game", (path, name.strip()))

    def open_path(self, path):
        QDesktopServices.openUrl(QUrl.fromLocalFile(str(path)))

    def open_folder(self):
        path = Path(self.settings["output"])
        path.mkdir(parents=True, exist_ok=True)
        self.open_path(path)

    def show_normal(self):
        self.showNormal()
        self.raise_()
        self.activateWindow()

    def hide_to_tray(self):
        if QSystemTrayIcon.isSystemTrayAvailable():
            self.hide()
        else:
            self.showMinimized()

    def close_join_jobs(self):
        """Cancel a running combine or Discord copy before quitting. False while one is still stopping."""
        from .editor import Job
        busy = False
        for job in self.findChildren(Job, 'combine') + self.findChildren(Job, 'discord'):
            if job.isRunning():
                job.cancel.set()
                busy = True
        return not busy

    def exit_app(self):
        self.quitting = True
        self.close()

    def closeEvent(self, event):
        if (self.settings.get('close_to_tray') and not (self.quitting or self.allow_close or self.preview)
                and QSystemTrayIcon.isSystemTrayAvailable()):
            event.ignore()
            self.hide()
            return
        if not self.close_join_jobs():
            event.ignore()
            QTimer.singleShot(200, self.close)
            return
        if self.editor is not None and not self.editor.can_close():
            self.quitting = False
            event.ignore()
            return
        if self.editor is not None:
            self.editor.hide()
        if self.allow_close or self.preview:
            self.gallery.stop()
            self.game_gallery.stop()
            self.game_rail.stop()
            if self.quick_player is not None:
                self.quick_player.release()
            self.hotkeys.close()
            if getattr(self, 'command_server', None) is not None:
                self.command_server.close()
            if self.system_events is not None:
                self.system_events.close()
            QApplication.instance().removeNativeEventFilter(self.native_filter)
            self.notifications.close()
            event.accept()
            return
        event.ignore()
        if not self.closing:
            self.closing = True
            for button in (self.connect_btn, self.replay_btn, self.record_btn, self.save_btn):
                button.setEnabled(False)
            self.status.setText("Finishing recordings and closing the recorder...")
            self.engine.submit("shutdown")

    def shutdown_complete(self, success):
        if success and not self.close_join_jobs():
            QTimer.singleShot(200, lambda: self.shutdown_complete(True))
            return
        if success:
            self.engine.wait(3000)
            self.allow_close = True
            self.tray.hide()
            self.close()
            QApplication.instance().quit()
        else:
            self.status.setText("Still closing the recorder...")
            self.engine.submit("shutdown")
