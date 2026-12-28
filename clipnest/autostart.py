"""Start ClipNest when the user signs in: the per-user Run key on Windows, an XDG autostart entry on Linux.
Neither needs admin rights."""
import logging
import os
from pathlib import Path
import shutil
import sys

RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
VALUE = "ClipNest"
STARTUP_FLAG = "--startup"  # opens in the tray instead of showing the window

log = logging.getLogger(__name__)


def command():
    """The command Windows runs at sign-in, for the installed app or a source checkout."""
    exe = Path(sys.executable)
    if exe.name.casefold() == "clipnest.exe":
        return f'"{exe}" {STARTUP_FLAG}'
    windowed = exe.with_name("pythonw.exe")
    launcher = Path(__file__).resolve().parents[1] / "Launch_ClipNest.pyw"
    return f'"{windowed if windowed.is_file() else exe}" "{launcher}" {STARTUP_FLAG}'


def _linux_entry():
    config = os.environ.get("XDG_CONFIG_HOME") or str(Path.home() / ".config")
    return Path(config) / "autostart" / "clipnest.desktop"


def _linux_command():
    """The installed clipnest command (package or install.sh), else this checkout's main.py."""
    installed = shutil.which("clipnest") or next((str(p) for p in (Path("/usr/bin/clipnest"), Path.home() / ".local/bin/clipnest") if p.is_file()), None)
    if installed:
        return f'"{installed}" {STARTUP_FLAG}'
    main = Path(__file__).resolve().parents[1] / "main.py"
    return f'"{sys.executable}" "{main}" {STARTUP_FLAG}'


def registered():
    if sys.platform.startswith("linux"):
        entry = _linux_entry()
        return entry.read_text(encoding="utf-8") if entry.is_file() else None
    if os.name != "nt":
        return None
    import winreg
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY) as key:
            return winreg.QueryValueEx(key, VALUE)[0]
    except OSError:
        return None


def sync(enabled):
    """Add or remove the sign-in entry. Re-adding refreshes a path that moved after a reinstall."""
    if sys.platform.startswith("linux"):
        entry = _linux_entry()
        if enabled:
            entry.parent.mkdir(parents=True, exist_ok=True)
            entry.write_text("[Desktop Entry]\nType=Application\nName=ClipNest\nComment=Start ClipNest in the tray\n"
                             f"Exec={_linux_command()}\nIcon=clipnest\nTerminal=false\nX-GNOME-Autostart-enabled=true\n", encoding="utf-8")
        elif entry.is_file():
            entry.unlink()
        return
    if os.name != "nt":
        return
    import winreg
    if enabled:
        with winreg.CreateKey(winreg.HKEY_CURRENT_USER, RUN_KEY) as key:
            winreg.SetValueEx(key, VALUE, 0, winreg.REG_SZ, command())
    elif registered() is not None:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY, 0, winreg.KEY_SET_VALUE) as key:
            winreg.DeleteValue(key, VALUE)
