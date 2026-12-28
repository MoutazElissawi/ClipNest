import logging
from logging.handlers import RotatingFileHandler
import os
from pathlib import Path
import sys

from PySide6.QtCore import QLockFile, Qt
from PySide6.QtWidgets import QApplication, QMessageBox, QSystemTrayIcon

from clipnest.config import DATA, SETTINGS, load_settings, atomic_json
from clipnest import autostart
from clipnest.ui.ui import Window
from clipnest.ui.branding import app_icon, set_windows_app_id
from clipnest import __version__, platforms
def main():
    if platforms.LINUX and "--check-obs" in sys.argv:
        ok, report = platforms.obs_report()
        print(f"ClipNest {__version__} recording check\n{report}")
        return 0 if ok else 1
    preview = "--preview" in sys.argv
    if not preview:
        from clipnest.install_support import hold_install_mutex
        hold_install_mutex()
    set_windows_app_id()
    platforms.choose_qt_audio_backend()
    app = QApplication(sys.argv + platforms.qt_platform_args())
    app.setApplicationName("ClipNest")
    if platforms.LINUX:
        # ClipNest draws its own theme: keep desktop style plugins (QT_STYLE_OVERRIDE) out, and
        # skip popup animations that copy the screen, which Wayland does not allow.
        app.setStyle("Fusion")
        for effect in (Qt.UIEffect.UI_AnimateMenu, Qt.UIEffect.UI_FadeMenu, Qt.UIEffect.UI_AnimateCombo,
                       Qt.UIEffect.UI_AnimateTooltip, Qt.UIEffect.UI_FadeTooltip):
            app.setEffectEnabled(effect, False)
    app.setWindowIcon(app_icon())
    app.setQuitOnLastWindowClosed(False)
    from clipnest.ui.desktop import install_smooth_scrolling
    install_smooth_scrolling(app)
    DATA.mkdir(parents=True, exist_ok=True)
    handler = RotatingFileHandler(DATA / "clipnest.log", maxBytes=2_000_000, backupCount=3, encoding="utf-8")
    logging.basicConfig(level=logging.INFO, handlers=[handler], format="%(asctime)s %(levelname)s %(message)s")
    # The installed app has no console: without this, errors in window code are lost.
    sys.excepthook = lambda *error: logging.error("Uncaught error", exc_info=error)
    lock = QLockFile(str(DATA / "app.lock"))
    if platforms.LINUX:
        from clipnest.commands import requested, send
        command = requested(sys.argv)
        if command:
            # A desktop shortcut ran `clipnest --save-replay`: hand it to the running app.
            if send(command):
                return 0
            print("ClipNest is not running.", file=sys.stderr)
            return 1
    if not preview and not lock.tryLock(100):
        QMessageBox.information(None, "ClipNest", "ClipNest is already running. Check its tray icon.")
        return 0
    if not (platforms.WINDOWS or platforms.LINUX) and not preview:
        QMessageBox.warning(None, "Windows or Linux required", "Recording requires Windows 10/11 or Linux x64. Use --preview to inspect the interface here.")
        return 1
    try:
        if not preview and (Path(__file__).parent / "runtime/pythonw.exe").is_file():
            from clipnest.ui.first_setup import ensure_runtime
            if not ensure_runtime():
                return 1
        settings = load_settings()
        if not preview:
            atomic_json(SETTINGS, settings)
            try:
                autostart.sync(settings['launch_at_login'])  # refreshes the path after a reinstall
            except OSError:
                logging.exception('Start with Windows could not be updated')
        if '--safe-ui' in sys.argv:
            settings['ui_theme'] = 'dark'
            settings['theme_file'] = ''
        logging.info('ClipNest %s; source=%s; executable=%s; theme=%s; tint=%s; safe_ui=%s',
                     __version__, Path(__file__).resolve(), sys.executable, settings['ui_theme'],
                     settings['glass_tint'], '--safe-ui' in sys.argv)
        window = Window(settings, preview=preview)
    except Exception as exc:
        logging.exception("Startup failed")
        QMessageBox.critical(None, "Startup error", str(exc))
        return 1
    from clipnest.ui.desktop import show_centered
    # Started by Windows at sign-in: stay in the tray unless there is no tray to find it in.
    if not (autostart.STARTUP_FLAG in sys.argv and QSystemTrayIcon.isSystemTrayAvailable()):
        show_centered(window)
    result = app.exec()
    lock.unlock()
    return result


if __name__ == "__main__":
    sys.exit(main())
