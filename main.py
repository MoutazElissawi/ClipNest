import logging
from logging.handlers import RotatingFileHandler
import os
from pathlib import Path
import sys

from PySide6.QtCore import QLockFile
from PySide6.QtWidgets import QApplication, QMessageBox, QSystemTrayIcon

from clipnest.config import DATA, SETTINGS, load_settings, atomic_json
from clipnest import autostart
from clipnest.ui.ui import Window
from clipnest.ui.branding import app_icon, set_windows_app_id
from clipnest import __version__
def main():
    preview = "--preview" in sys.argv
    if not preview:
        from clipnest.install_support import hold_install_mutex
        hold_install_mutex()
    set_windows_app_id()
    app = QApplication(sys.argv)
    app.setApplicationName("ClipNest")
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
    if not preview and not lock.tryLock(100):
        QMessageBox.information(None, "ClipNest", "ClipNest is already running. Check its tray icon.")
        return 0
    if os.name != "nt" and not preview:
        QMessageBox.warning(None, "Windows required", "Recording requires Windows 10/11 x64. Use --preview to inspect the interface here.")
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
