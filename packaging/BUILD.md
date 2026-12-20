# Build the Rust preview installer

Use Windows x64 with the Rust MSVC toolchain and Inno Setup 6.3 or newer. Prepare a clean, redistributable OBS 32.2.2 x64 runtime with its `bin`, `data`, and `obs-plugins` folders. Keep the applicable licenses and notices in a separate folder containing `LICENSE.txt`. If you supply an FFmpeg distribution, include `ffmpeg.exe`, `ffprobe.exe`, and `REDISTRIBUTION.md`.

```powershell
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\packaging\Build-Installer.ps1 -ObsRuntime C:\staging\obs -NoticesDirectory C:\staging\notices
```

Use `-FfmpegDirectory` to bundle the prepared FFmpeg tools and `-Iscc` to specify a compiler path. The script builds with two Cargo jobs at Idle priority and writes the unsigned setup executable and logs under `target\installer`.

The preview has a separate application directory and Start menu entry. It keeps its own OBS binaries and shares ClipNest's existing settings and clip annotations. The shared mutex allows one copy of ClipNest to run at a time. Setup does not launch the app or change the shipping version's startup entry. Run setup only after the user approves and has closed ClipNest.
