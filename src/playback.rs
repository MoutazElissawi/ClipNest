//! Editor playback with sound. One FFmpeg decodes the range to 30 fps preview frames, another mixes the included
//! tracks (at their gains) to 48 kHz stereo PCM for Windows' waveOut. Both follow one clock, started by the first
//! audio buffer, so picture and sound stay together. Pausing drops the Playback; playing again starts a new one.
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::player::Frame;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const FPS: f64 = 30.0;
const RATE: u32 = 48_000;
/// 100 ms of 16-bit stereo per waveOut buffer, six queued: enough to ride out a busy frame.
const CHUNK: usize = RATE as usize / 10 * 4;
const BUFFERS: usize = 6;

pub struct Options {
    pub from: f64,
    pub to: f64,
    pub hdr: bool,
    /// The clip's own size, so the preview keeps its shape.
    pub source_size: (u32, u32),
    pub max_width: u32,
    /// (stream index, gain) for every track to hear, mixed together.
    pub audio: Vec<(i64, f64)>,
}

#[derive(Default)]
struct Shared {
    clock: Mutex<Option<Instant>>,
    frame: Mutex<Option<Frame>>,
    video_done: AtomicBool,
    audio_done: AtomicBool,
    children: Mutex<Vec<Child>>,
}

pub struct Playback {
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
    from: f64,
    to: f64,
}

/// The preview size: within max_width x 1080, the clip's shape, even numbers.
pub fn preview_size((width, height): (u32, u32), max_width: u32) -> (u32, u32) {
    let (width, height) = (width.max(2) as f64, height.max(2) as f64);
    let scale = (max_width as f64 / width).min(1080.0 / height).min(1.0);
    let even = |v: f64| ((v * scale / 2.0).round() as u32 * 2).max(2);
    (even(width), even(height))
}

pub fn video_args(ffmpeg: &Path, source: &Path, options: &Options, (width, height): (u32, u32)) -> Vec<String> {
    let scale = format!("fps={FPS},scale={width}:{height}");
    let filter = if options.hdr { format!("{},{scale}", crate::media::tonemap()) } else { scale };
    [ffmpeg.display().to_string(), "-hide_banner".into(), "-v".into(), "error".into(), "-nostdin".into(),
     "-ss".into(), format!("{:.3}", options.from), "-t".into(), format!("{:.3}", (options.to - options.from).max(0.0)),
     "-i".into(), source.display().to_string(), "-map".into(), "0:V:0".into(), "-an".into(), "-vf".into(), filter,
     "-pix_fmt".into(), "rgba".into(), "-f".into(), "rawvideo".into(), "-".into()].into()
}

/// None when no track is included: playback is then silent and runs on the wall clock.
pub fn audio_args(ffmpeg: &Path, source: &Path, options: &Options) -> Option<Vec<String>> {
    if options.audio.is_empty() {
        return None;
    }
    let mut graph: Vec<String> = options.audio.iter().enumerate()
        .map(|(n, (index, gain))| format!("[0:{index}]volume={gain:.3},aresample={RATE},aformat=channel_layouts=stereo[a{n}]")).collect();
    let inputs: String = (0..options.audio.len()).map(|n| format!("[a{n}]")).collect();
    graph.push(if options.audio.len() > 1 {
        format!("{inputs}amix=inputs={}:normalize=0[out]", options.audio.len())
    } else {
        format!("{inputs}anull[out]")
    });
    Some([ffmpeg.display().to_string(), "-hide_banner".into(), "-v".into(), "error".into(), "-nostdin".into(),
          "-ss".into(), format!("{:.3}", options.from), "-t".into(), format!("{:.3}", (options.to - options.from).max(0.0)),
          "-i".into(), source.display().to_string(), "-filter_complex".into(), graph.join(";"), "-map".into(), "[out]".into(),
          "-ac".into(), "2".into(), "-ar".into(), RATE.to_string(), "-f".into(), "s16le".into(), "-".into()].into())
}

fn spawn(args: &[String]) -> std::io::Result<Child> {
    Command::new(&args[0]).args(&args[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW).spawn()
}

/// Reads exactly buf.len() bytes unless the stream ends; returns how many arrived.
fn fill(reader: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut got = 0;
    while got < buf.len() {
        match reader.read(&mut buf[got..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    got
}

impl Playback {
    pub fn start(ffmpeg: &Path, source: &Path, options: Options) -> std::io::Result<Playback> {
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared::default());
        let size = preview_size(options.source_size, options.max_width);
        let mut video = spawn(&video_args(ffmpeg, source, &options, size))?;
        let video_out = video.stdout.take().unwrap();
        shared.children.lock().unwrap().push(video);
        let audio = match audio_args(ffmpeg, source, &options) {
            Some(args) => {
                let mut child = spawn(&args)?;
                let out = child.stdout.take().unwrap();
                shared.children.lock().unwrap().push(child);
                Some(out)
            }
            None => {
                shared.audio_done.store(true, Ordering::SeqCst);
                None
            }
        };
        let has_audio = audio.is_some();
        if let Some(out) = audio {
            let (stop, shared) = (stop.clone(), shared.clone());
            thread::Builder::new().name("ClipNest playback audio".into()).spawn(move || {
                if let Err(error) = play_audio(out, &stop, &shared) {
                    eprintln!("Playback audio unavailable: {error}");
                }
                shared.audio_done.store(true, Ordering::SeqCst);
            })?;
        }
        let (video_stop, video_shared) = (stop.clone(), shared.clone());
        thread::Builder::new().name("ClipNest playback video".into()).spawn(move || {
            show_video(video_out, size, has_audio, options.from, &video_stop, &video_shared);
            video_shared.video_done.store(true, Ordering::SeqCst);
        })?;
        Ok(Playback { stop, shared, from: options.from, to: options.to })
    }

    /// Where playback is in the clip, in seconds.
    pub fn position(&self) -> f64 {
        let clock = *self.shared.clock.lock().unwrap();
        (self.from + clock.map_or(0.0, |c| c.elapsed().as_secs_f64())).min(self.to)
    }

    /// The newest frame not yet taken.
    pub fn take_frame(&self) -> Option<Frame> {
        self.shared.frame.lock().unwrap().take()
    }

    pub fn finished(&self) -> bool {
        self.position() >= self.to
            || (self.shared.video_done.load(Ordering::SeqCst) && self.shared.audio_done.load(Ordering::SeqCst))
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for child in self.shared.children.lock().unwrap().iter_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn show_video(mut out: impl Read, (width, height): (u32, u32), has_audio: bool, from: f64, stop: &AtomicBool, shared: &Shared) {
    let mut buf = vec![0u8; (width * height * 4) as usize];
    let mut n = 0u64;
    loop {
        if stop.load(Ordering::SeqCst) || fill(&mut out, &mut buf) < buf.len() {
            return;
        }
        // Sound starts the clock; silent playback (or audio that never starts) uses the first frame.
        let clock = {
            let waited = Instant::now();
            loop {
                if let Some(clock) = *shared.clock.lock().unwrap() {
                    break clock;
                }
                if !has_audio || shared.audio_done.load(Ordering::SeqCst) || waited.elapsed() > Duration::from_secs(2) {
                    break *shared.clock.lock().unwrap().get_or_insert_with(Instant::now);
                }
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
        };
        let due = clock + Duration::from_secs_f64(n as f64 / FPS);
        let now = Instant::now();
        if due > now {
            thread::sleep(due - now);
        }
        // A frame more than a quarter second late is dropped rather than shown out of step.
        if Instant::now().saturating_duration_since(due) < Duration::from_millis(250) {
            *shared.frame.lock().unwrap() = Some(Frame { time: Duration::from_secs_f64(from + n as f64 / FPS), width, height, rgba: buf.clone() });
        }
        n += 1;
    }
}

fn play_audio(mut out: impl Read, stop: &AtomicBool, shared: &Shared) -> Result<(), String> {
    use windows_sys::Win32::Media::Audio::{waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader,
                                           waveOutWrite, HWAVEOUT, WAVEFORMATEX, WAVEHDR, WAVE_MAPPER};
    const WHDR_DONE: u32 = 1;
    let format = WAVEFORMATEX { wFormatTag: 1, nChannels: 2, nSamplesPerSec: RATE, nAvgBytesPerSec: RATE * 4, nBlockAlign: 4,
                                wBitsPerSample: 16, cbSize: 0 };
    let mut device: HWAVEOUT = std::ptr::null_mut();
    let code = unsafe { waveOutOpen(&mut device, WAVE_MAPPER, &format, 0, 0, 0) };
    if code != 0 {
        return Err(format!("waveOutOpen failed ({code})"));
    }
    let mut data: Vec<Vec<u8>> = (0..BUFFERS).map(|_| vec![0u8; CHUNK]).collect();
    let mut headers: Vec<WAVEHDR> = (0..BUFFERS).map(|_| unsafe { std::mem::zeroed() }).collect();
    let size = std::mem::size_of::<WAVEHDR>() as u32;
    let mut queued = [false; BUFFERS];
    let mut ended = false;
    while !stop.load(Ordering::SeqCst) {
        let free = (0..BUFFERS).find(|&i| !queued[i] || headers[i].dwFlags & WHDR_DONE != 0);
        let Some(i) = free else {
            thread::sleep(Duration::from_millis(5));
            continue;
        };
        if queued[i] {
            unsafe { waveOutUnprepareHeader(device, &mut headers[i], size) };
            queued[i] = false;
        }
        if ended {
            if queued.iter().all(|q| !q) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        let got = fill(&mut out, &mut data[i]);
        if got == 0 {
            ended = true;
            continue;
        }
        headers[i] = unsafe { std::mem::zeroed() };
        headers[i].lpData = data[i].as_mut_ptr();
        headers[i].dwBufferLength = got as u32;
        unsafe {
            waveOutPrepareHeader(device, &mut headers[i], size);
            waveOutWrite(device, &mut headers[i], size);
        }
        queued[i] = true;
        shared.clock.lock().unwrap().get_or_insert_with(Instant::now);
        if got < CHUNK {
            ended = true;
        }
    }
    unsafe {
        waveOutReset(device);
        for (i, header) in headers.iter_mut().enumerate() {
            if queued[i] {
                waveOutUnprepareHeader(device, header, size);
            }
        }
        waveOutClose(device);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn options(audio: Vec<(i64, f64)>) -> Options {
        Options { from: 2.5, to: 7.0, hdr: false, source_size: (1920, 1080), max_width: 960, audio }
    }

    #[test]
    fn preview_keeps_the_shape_within_the_limits() {
        assert_eq!(preview_size((1920, 1080), 960), (960, 540));
        assert_eq!(preview_size((1080, 1920), 960), (608, 1080), "tall clips are limited by height");
        assert_eq!(preview_size((640, 360), 960), (640, 360), "never enlarged");
        assert_eq!(preview_size((1001, 563), 960), (960, 540));
    }

    #[test]
    fn video_decodes_the_range_at_30_fps_to_raw_frames() {
        let args = video_args(Path::new("ffmpeg"), Path::new("clip.mkv"), &options(vec![]), (960, 540)).join(" ");
        assert!(args.contains("-ss 2.500 -t 4.500 -i clip.mkv"), "{args}");
        assert!(args.contains("-vf fps=30,scale=960:540 -pix_fmt rgba -f rawvideo -"), "{args}");
        let hdr = Options { hdr: true, ..options(vec![]) };
        assert!(video_args(Path::new("ffmpeg"), Path::new("clip.mkv"), &hdr, (960, 540)).join(" ").contains("tonemap"));
    }

    #[test]
    fn audio_mixes_the_included_tracks_at_their_gains() {
        assert!(audio_args(Path::new("ffmpeg"), Path::new("c.mkv"), &options(vec![])).is_none());
        let one = audio_args(Path::new("ffmpeg"), Path::new("c.mkv"), &options(vec![(1, 1.0)])).unwrap().join(" ");
        assert!(one.contains("[0:1]volume=1.000,aresample=48000,aformat=channel_layouts=stereo[a0];[a0]anull[out]"), "{one}");
        let two = audio_args(Path::new("ffmpeg"), Path::new("c.mkv"), &options(vec![(1, 0.5), (3, 1.5)])).unwrap().join(" ");
        assert!(two.contains("[0:3]volume=1.500"), "{two}");
        assert!(two.contains("[a0][a1]amix=inputs=2:normalize=0[out]"), "{two}");
        assert!(two.ends_with("-ac 2 -ar 48000 -f s16le -"), "{two}");
    }

    /// The mix FFmpeg really runs: a clip with two tracks, both at their own gain, gives 1 s of 48 kHz stereo PCM.
    #[test]
    fn the_mix_command_produces_one_second_of_pcm() {
        let Ok((ffmpeg, _)) = crate::media::tools_path(&crate::media::chosen_folder(&crate::config::data_dir())) else { return };
        let dir = std::env::temp_dir().join(format!("clipnest-playback-mix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip: PathBuf = dir.join("two-tracks.mkv");
        let args: Vec<String> = [ffmpeg.display().to_string().as_str(), "-v", "error", "-f", "lavfi", "-i", "testsrc=s=160x90:r=30:d=2",
            "-f", "lavfi", "-i", "sine=f=440:d=2", "-f", "lavfi", "-i", "sine=f=880:d=2", "-map", "0", "-map", "1", "-map", "2",
            "-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac"].iter().map(|s| s.to_string()).chain([clip.display().to_string()]).collect();
        assert_eq!(crate::process::run(&args, Duration::from_secs(60), None).unwrap().code, 0);
        let options = Options { from: 0.5, to: 1.5, hdr: false, source_size: (160, 90), max_width: 160, audio: vec![(1, 0.5), (2, 1.5)] };
        let output = crate::process::run_bytes(&audio_args(&ffmpeg, &clip, &options).unwrap(), Duration::from_secs(60), None).unwrap();
        assert_eq!(output.code, 0, "{}", output.stderr);
        let expected = RATE as usize * 4;
        assert!(output.stdout.len().abs_diff(expected) < expected / 20, "{} bytes", output.stdout.len());
        assert!(output.stdout.iter().any(|&b| b != 0), "the mix is silent");
    }

    /// A silent 1 s clip played in real time: frames arrive, the clock advances, and it ends. No audio device is used.
    #[test]
    fn silent_playback_shows_frames_and_finishes() {
        let Ok((ffmpeg, _)) = crate::media::tools_path(&crate::media::chosen_folder(&crate::config::data_dir())) else { return };
        let dir = std::env::temp_dir().join(format!("clipnest-playback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip: PathBuf = dir.join("clip.mkv");
        let args: Vec<String> = [ffmpeg.display().to_string().as_str(), "-v", "error", "-f", "lavfi", "-i", "testsrc=s=320x180:r=30:d=1",
            "-c:v", "libx264", "-preset", "ultrafast"].iter().map(|s| s.to_string()).chain([clip.display().to_string()]).collect();
        assert_eq!(crate::process::run(&args, Duration::from_secs(60), None).unwrap().code, 0);
        let playback = Playback::start(&ffmpeg, &clip, Options { from: 0.0, to: 1.0, hdr: false, source_size: (320, 180), max_width: 160, audio: vec![] }).unwrap();
        let started = Instant::now();
        let mut frames = 0;
        while !playback.finished() && started.elapsed() < Duration::from_secs(5) {
            if let Some(frame) = playback.take_frame() {
                assert_eq!((frame.width, frame.height, frame.rgba.len()), (160, 90, 160 * 90 * 4));
                frames += 1;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(playback.finished(), "playback never ended");
        assert!(frames >= 10, "only {frames} frames shown");
        assert!(started.elapsed() >= Duration::from_millis(800), "played faster than real time");
    }
}
