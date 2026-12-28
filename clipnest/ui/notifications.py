"""Silent, non-activating desktop overlay; no Windows balloon or audio API."""
from collections import deque
import ctypes
from ..winapi import wintypes
import logging
import math
import os
import time
from PySide6.QtCore import Qt, QTimer, QPointF, QRectF, QVariantAnimation, QEasingCurve
from PySide6.QtGui import QColor, QFont, QFontMetrics, QPainter, QPainterPath, QPen
from PySide6.QtWidgets import QApplication, QWidget

GREEN, RED, WHITE = '#76b900', '#e5251f', '#ffffff'
BACKGROUND = QColor(20, 20, 20, 247)
STYLES = ('pill', 'icon')
TITLE_FONT, DETAIL_FONT = ('Segoe UI', 11, QFont.Weight.DemiBold), ('Segoe UI', 9, QFont.Weight.Normal)
# The notification is round on the left and squared with soft corners on the right. After the
# rounded-pill rule, the icon sits concentric with the round end: the padding around it equals
# the vertical padding.
PILL_HEIGHT = {True: 56, False: 44}  # with a detail line / title only
PILL_PAD = {True: 9, False: 8}
TEXT_GAP, TEXT_PAD, CORNER = 12, 18, 12
ICON_ONLY = 48  # the small round notification
SPIN_MS, SPIN_TURN_MS = 33, 1000  # the saving arc redraws 30 times a second and turns once a second


def export_beep():
    """Short, asynchronous system beep for a finished export."""
    try:
        import winsound
        winsound.MessageBeep(winsound.MB_OK)
    except (ImportError, RuntimeError):
        from PySide6.QtWidgets import QApplication
        QApplication.beep()


def tone_icon(p, rect, tone, angle=0.0):
    """Draw a tone's icon filling rect. Saved: a green arrow into a tray; success: a green check; both
    straight on the background. Saving: a green arc turned `angle` degrees. Error: a red disc with a sharp white cross."""
    d, c = rect.width(), rect.center()
    p.save()
    p.setBrush(Qt.BrushStyle.NoBrush)
    if tone == 'error':
        p.setPen(Qt.PenStyle.NoPen)
        p.setBrush(QColor(RED))
        p.drawEllipse(rect)
        p.setPen(QPen(QColor(WHITE), d * .12, Qt.PenStyle.SolidLine, Qt.PenCapStyle.FlatCap, Qt.PenJoinStyle.MiterJoin))
        k = d * .2
        p.drawLine(QPointF(c.x() - k, c.y() - k), QPointF(c.x() + k, c.y() + k))
        p.drawLine(QPointF(c.x() + k, c.y() - k), QPointF(c.x() - k, c.y() + k))
    elif tone == 'progress':
        ring = rect.adjusted(d * .1, d * .1, -d * .1, -d * .1)
        p.setPen(QPen(QColor(118, 185, 0, 60), d * .11))
        p.drawEllipse(ring)
        p.setPen(QPen(QColor(GREEN), d * .11, Qt.PenStyle.SolidLine, Qt.PenCapStyle.RoundCap))
        p.drawArc(ring, int((90 - angle) * 16), -270 * 16)
    elif tone == 'success':
        p.setPen(QPen(QColor(GREEN), d * .12, Qt.PenStyle.SolidLine, Qt.PenCapStyle.RoundCap, Qt.PenJoinStyle.RoundJoin))
        check = QPainterPath(QPointF(c.x() - d * .3, c.y() + d * .02))
        check.lineTo(c.x() - d * .09, c.y() + d * .24)
        check.lineTo(c.x() + d * .32, c.y() - d * .2)
        p.drawPath(check)
    else:
        p.setPen(QPen(QColor(GREEN), d * .1, Qt.PenStyle.SolidLine, Qt.PenCapStyle.RoundCap, Qt.PenJoinStyle.RoundJoin))
        p.drawLine(QPointF(c.x(), c.y() - d * .3), QPointF(c.x(), c.y() + d * .06))
        arrow = QPainterPath(QPointF(c.x() - d * .16, c.y() - d * .1))
        arrow.lineTo(c.x(), c.y() + d * .06)
        arrow.lineTo(c.x() + d * .16, c.y() - d * .1)
        p.drawPath(arrow)
        tray = QPainterPath(QPointF(c.x() - d * .3, c.y() + d * .04))
        tray.lineTo(c.x() - d * .3, c.y() + d * .26)
        tray.lineTo(c.x() + d * .3, c.y() + d * .26)
        tray.lineTo(c.x() + d * .3, c.y() + d * .04)
        p.drawPath(tray)
    p.restore()


def notification_shape(w, h):
    """Round on the left around the icon, squared with soft corners on the right."""
    path = QPainterPath(QPointF(h / 2, .5))
    path.lineTo(w - CORNER, .5)
    path.quadTo(w - .5, .5, w - .5, CORNER)
    path.lineTo(w - .5, h - CORNER)
    path.quadTo(w - .5, h - .5, w - CORNER, h - .5)
    path.lineTo(h / 2, h - .5)
    path.arcTo(QRectF(.5, .5, h - 1, h - 1), 270, -180)
    path.closeSubpath()
    return path


class Toast(QWidget):
    def __init__(self):
        flags = (Qt.WindowType.Tool | Qt.WindowType.FramelessWindowHint | Qt.WindowType.WindowStaysOnTopHint |
                 Qt.WindowType.WindowDoesNotAcceptFocus | Qt.WindowType.WindowTransparentForInput)
        super().__init__(None, flags)
        self.setAttribute(Qt.WidgetAttribute.WA_ShowWithoutActivating)
        self.setAttribute(Qt.WidgetAttribute.WA_TransparentForMouseEvents)
        self.setAttribute(Qt.WidgetAttribute.WA_TranslucentBackground)
        self.setFocusPolicy(Qt.FocusPolicy.NoFocus)
        self.setWindowTitle('ClipNest notification')
        self.resize(320, 76)
        self.reveal = 1.0
        self.slide_direction = 1
        self.title = self.detail = ''
        self.tone = 'success'
        self.look = 'pill'
        self.capture_excluded = False
        self.angle = 0.0  # of the saving arc
        self.spin = QTimer(self)
        self.spin.setInterval(SPIN_MS)
        self.spin.timeout.connect(self.turn)

    def turn(self):
        self.angle = (self.angle + 360 * SPIN_MS / SPIN_TURN_MS) % 360
        self.update()

    def set_message(self, title, detail, tone):
        self.title, self.detail, self.tone = title, detail, tone
        # Only the saving arc moves; nothing redraws while a saved or error notification shows.
        if tone == 'progress':
            self.spin.start()
        else:
            self.spin.stop()

    def hideEvent(self, event):
        self.spin.stop()
        super().hideEvent(event)

    def layout(self, title, detail, style):
        """Size for this message: a notification that fits its text, or the small round icon."""
        if style == 'icon':
            return ICON_ONLY, ICON_ONLY
        two = bool(detail)
        height, pad = PILL_HEIGHT[two], PILL_PAD[two]
        text_x = height - pad + TEXT_GAP  # the icon spans pad..height-pad
        widths = [QFontMetrics(QFont(*TITLE_FONT)).horizontalAdvance(title)]
        if two:
            widths.append(QFontMetrics(QFont(*DETAIL_FONT)).horizontalAdvance(detail.replace('\n', ' ')))
        return min(380, max(200, math.ceil(text_x + max(widths) + TEXT_PAD) + 2)), height  # +2: elision rounds down

    def paintEvent(self, event):
        p = QPainter(self)
        p.setRenderHint(QPainter.RenderHint.Antialiasing)
        p.setOpacity(self.reveal)
        p.translate(self.slide_direction * (1.0-self.reveal) * self.width(), 0)
        w, h = self.width(), self.height()
        p.setBrush(BACKGROUND)
        p.setPen(QPen(QColor('#4a4a4a'), 1))
        if self.look == 'icon':
            p.drawEllipse(QRectF(.5, .5, w-1, h-1))
            tone_icon(p, QRectF(8, 8, h-16, h-16), self.tone, self.angle)
            return
        p.drawPath(notification_shape(w, h))
        two = bool(self.detail)
        pad = PILL_PAD[two]
        tone_icon(p, QRectF(pad, pad, h-2*pad, h-2*pad), self.tone, self.angle)  # concentric with the round end
        x = h - pad + TEXT_GAP
        room = int(w - x - TEXT_PAD)
        p.setPen(QColor('#f7f7f7'))
        p.setFont(QFont(*TITLE_FONT))
        metrics = p.fontMetrics()
        baseline = h/2 - 4 if two else (h + metrics.ascent() - metrics.descent())/2
        p.drawText(QPointF(x, baseline), metrics.elidedText(self.title, Qt.TextElideMode.ElideRight, room))
        if two:
            p.setPen(QColor('#c0c0c0'))
            p.setFont(QFont(*DETAIL_FONT))
            text = p.fontMetrics().elidedText(self.detail.replace('\n', ' '), Qt.TextElideMode.ElideRight, room)
            p.drawText(QPointF(x, h/2 + 14), text)

    def exclude_from_capture(self):
        if os.name != 'nt':
            return
        try:
            function = ctypes.windll.user32.SetWindowDisplayAffinity
            function.argtypes = [wintypes.HWND, wintypes.DWORD]
            function.restype = wintypes.BOOL
            self.capture_excluded = bool(function(int(self.winId()), 0x11))
        except (AttributeError, OSError):
            self.capture_excluded = False
        if not self.capture_excluded:
            logging.getLogger('clipnest').warning('Notification capture exclusion unavailable on this Windows configuration.')


class Notifications:
    def __init__(self, settings):
        self.settings = settings
        self.toast = Toast()
        self.queue = deque(maxlen=8)
        self.recent = {}
        self.timer = QTimer(self.toast)
        self.timer.setSingleShot(True)
        self.timer.timeout.connect(self.next)
        self.active = False
        self.exiting = False
        self.animation = QVariantAnimation(self.toast)
        self.animation.valueChanged.connect(self.animate_frame)
        self.animation.finished.connect(self.animation_finished)

    def animate_frame(self, value):
        self.toast.reveal = float(value)
        self.toast.update()

    def animate(self, end, duration, curve):
        self.animation.stop()
        self.animation.setStartValue(self.toast.reveal)
        self.animation.setEndValue(end)
        self.animation.setDuration(duration)
        self.animation.setEasingCurve(curve)
        self.animation.start()

    def animation_finished(self):
        if self.exiting:
            # Draw an empty frame before hiding: over a fullscreen game Windows can keep showing the
            # last frame a hidden window drew, and the slide-out's last one was still partly visible.
            self.toast.reveal = 0.0
            self.toast.repaint()
            self.toast.hide()
            self.active = False
            self.exiting = False
            if self.queue:
                self.display(self.queue.popleft())

    def push(self, title, detail='', tone='success', force=False):
        if not force and not self.settings.get('notifications_enabled', True):
            return
        now = time.monotonic()
        self.recent = {key: stamp for key, stamp in self.recent.items() if now-stamp < 3}
        key = (title, detail)
        if key in self.recent:
            return
        self.recent[key] = now
        item = (title, detail, tone)
        if tone in ('error', 'progress') or (self.active and self.toast.tone == 'progress'):
            # Failures take priority; a start confirmation must not follow a stop error.
            self.queue.clear()
            self.display(item)
        elif self.active:
            self.queue.append(item)
        else:
            self.display(item)

    def screen(self):
        screens = QApplication.screens()
        name = self.settings.get('notification_screen', '')
        chosen = next((screen for screen in screens if screen.name() == name), None)
        if chosen:
            return chosen
        if os.name == 'nt':
            from ..recorder.fullscreen import MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, user32
            try:
                api = user32()
                info = MONITORINFOEXW(cbSize=ctypes.sizeof(MONITORINFOEXW))
                handle = api.MonitorFromWindow(api.GetForegroundWindow(), MONITOR_DEFAULTTONEAREST)
                if api.GetMonitorInfoW(handle, ctypes.byref(info)):
                    chosen = next((screen for screen in screens if screen.name().casefold() == info.szDevice.casefold()), None)
            except (AttributeError, OSError):
                pass
        return chosen or QApplication.primaryScreen()

    def display(self, item):
        self.timer.stop()
        self.animation.stop()
        self.exiting = False
        self.active = True
        self.toast.reveal = 0.0
        style = self.settings.get('notification_style', 'pill')
        self.toast.look = style if style in STYLES else 'pill'
        self.toast.setAccessibleName(item[0])  # the icon-only style shows no text
        self.toast.resize(*self.toast.layout(item[0], item[1], self.toast.look))
        corner = self.settings.get('notification_corner', 'Top right')
        self.toast.slide_direction = -1 if 'left' in corner else 1
        self.toast.set_message(*item)
        screen = self.screen()
        if screen:
            area = screen.availableGeometry()
            corner = self.settings.get('notification_corner', 'Top right')
            x = area.left()+20 if 'left' in corner else area.right()-self.toast.width()-19
            y = area.top()+20 if 'Top' in corner else area.bottom()-self.toast.height()-19
            self.toast.move(x, y)
        # Request exclusion before making the first frame visible.
        self.toast.exclude_from_capture()
        self.toast.update()
        self.toast.show()
        self.animate(1.0, 240, QEasingCurve.Type.OutCubic)
        duration = max(2, min(10, int(self.settings.get('notification_seconds', 3))))
        self.timer.start((max(6, duration) if item[2] == 'error' else duration)*1000)

    def next(self):
        self.timer.stop()
        if not self.active or self.exiting:
            return
        self.exiting = True
        self.animate(0.0, 180, QEasingCurve.Type.InCubic)

    def close(self):
        self.animation.stop()
        self.active = False
        self.exiting = False
        self.timer.stop()
        self.queue.clear()
        self.toast.close()
