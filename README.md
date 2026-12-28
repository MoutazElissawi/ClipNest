# ClipNest for Linux

Instant replay and screen recording, using your distribution's OBS Studio as the recording engine.

## Requirements

- 64-bit x86 Linux with Python 3.10 or newer (and `python3-venv` on Debian/Ubuntu)
- **OBS Studio 30 or newer, including 33, from your distribution's packages**. A Flatpak or Snap OBS keeps its libraries in a sandbox where ClipNest cannot load them. It can stay installed next to the distribution package.
  - Debian/Ubuntu/Mint: `sudo apt install obs-studio python3-venv libxcb-cursor0` (Qt needs `libxcb-cursor0` to open its window on X11)
  - Fedora: `sudo dnf install obs-studio`
  - Arch: `sudo pacman -S obs-studio`
  - openSUSE: `sudo zypper install obs-studio`
  - Void: `sudo xbps-install obs`
- Wayland: `xdg-desktop-portal` with your desktop's backend (KDE, GNOME, wlr or Hyprland). Most desktops install it already.
- `ffmpeg`, for the clip editor, thumbnails, Copy for Discord and continuous replay. Most desktops install it already; recording and classic replay do not need it. The editor does not use OBS, so an editor that works says nothing about OBS.

## Install

Download `ClipNest-2.5.0-linux-x64.tar.gz` from the [Releases](https://github.com/MoutazElissawi/ClipNest/releases) page, then:

```sh
tar xzf ClipNest-2.5.0-linux-x64.tar.gz
cd ClipNest-2.5.0-linux-x64
./install.sh
```

The installer needs no root and writes only to your home folder:

- the app goes in `~/.local/share/clipnest-app`
- the command is `~/.local/bin/clipnest`
- it adds an entry to your applications menu

Run it again to update. `./uninstall.sh` removes the app and keeps your settings and clips.

## What works on Linux

- **Entire display** capture:
  - X11 captures the screen you choose in Settings.
  - Wayland asks once through the system's screen-share dialog, and ClipNest remembers your choice for later sessions.
- System audio and microphone (PipeWire or PulseAudio), each on its own track as on Windows.
- Encoders:
  - NVIDIA (NVENC)
  - AMD/Intel (VAAPI)
  - CPU x264, the default. Pick a hardware encoder in Settings → Encoder if your OBS supports it: recording while Instant Replay is on encodes twice, which is heavy on the CPU.
- Instant replay, recording, the clip library and the editor.
- New in 2.5.0, same as Windows:
  - **Copy for Discord**: a button on each clip makes a copy under 20 MB and puts the file on the clipboard. There are also 20 MB and 100 MB Discord export presets.
  - **Vertical export** for TikTok, Shorts and Reels: cropped to the middle, or the whole picture over a blurred background.
  - **Auto captions**, made on your PC. The first use downloads a 190 MB speech model. They caption your microphone track; your friends on Discord are in the Desktop track on Linux, so they are not captioned.
  - Fixed: recordings no longer lose up to 2 seconds at the start while Instant Replay is on.
  - Fixed: the microphone volume and mode now take effect as soon as you change them.
- New in 2.4.0, same as Windows: the **Dial theme** (Settings → Appearance → Load theme opens the bundled themes folder; pick `dial/dial.json`), the Dial gallery with volume control, frame stepping with Left/Right, one-click Combine, close to tray, the redesigned and icon-only notifications, and resolution presets.
- **Start when you sign in** (Settings → Startup) adds ClipNest to your desktop's autostart (`~/.config/autostart/clipnest.desktop`) and opens it in the tray.

**Shortcuts.** On X11, global shortcuts and push-to-talk work as on Windows, including while other keys are held (PageDown still saves while you sprint with Shift). Wayland does not let apps grab keys everywhere:

- ClipNest's shortcuts work while an XWayland window is focused, which covers most Steam/Proton games.
- To save from any app, add a system keyboard shortcut in your desktop's settings that runs:

  ```sh
  ~/.local/bin/clipnest --save-replay
  ```

  `clipnest --toggle-record` starts or stops recording the same way. Both also appear when you right-click ClipNest in the applications menu.

## Not available on Linux yet

- **Games only**, window capture and game capture: these use Windows game hooks. On Linux, record the display.
- Game-only audio, the per-application audio track and "One track per app": these use Windows process audio capture.
- **HDR recording**: it uses NVIDIA/AMD encoders that Linux OBS does not offer under those names. Linux records SDR.
- Game icons in the Dial gallery come from Windows game files, so Linux shows the plain folder icon.

**Frosted glass.** On Linux, Glass makes the window see-through with a dark tint. Desktops that blur transparent windows, such as Hyprland, frost it; GNOME and KDE show your desktop clearly behind the tint. Raise **Glass tint** in Settings → Appearance for a darker window. On X11, Glass needs a compositor (built into GNOME, KDE and Xfce); without one it stays opaque.

## Troubleshooting

- **Check what ClipNest finds.** Run this in a terminal and share the output when asking for help:

  ```sh
  ~/.local/bin/clipnest --check-obs
  ```

  It shows where ClipNest looked for OBS, the OBS version, the plugins it needs and, on Wayland, whether the screen-sharing portal is there.
- **"OBS Studio … was not found"**: install the distribution package above. ClipNest looks next to the `obs` command, in the system library cache, and in `/usr`, `/usr/local` and `/opt/obs-studio`. In each place it looks for OBS's plugin folder: `obs-modules/core` for OBS 33 and newer, `obs-plugins` for OBS 30 to 32. If OBS is somewhere else, start ClipNest with `CLIPNEST_OBS_PREFIX=/that/prefix`.
- Logs are in `~/.local/share/ClipNest/clipnest.log` and `native-engine.log`.
