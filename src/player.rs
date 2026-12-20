//! Decode the newest editor preview request on a worker thread.
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use crate::{media, process};

pub struct Frame {
    pub time: Duration,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

type Preview = Result<Frame, String>;

struct Request {
    time: Duration,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    pending: Option<Request>,
    latest: Option<Arc<AtomicBool>>,
    ready: Option<Preview>,
    closed: bool,
}

pub struct Player {
    work: Arc<(Mutex<State>, Condvar)>,
}

impl Player {
    pub fn new(ffmpeg: PathBuf, source: PathBuf, hdr: bool, max_width: u32) -> io::Result<Self> {
        if max_width == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Preview width must be positive."));
        }
        Self::start(move |request| decode(&ffmpeg, &source, hdr, max_width, request))
    }

    fn start(decode: impl Fn(&Request) -> Preview + Send + 'static) -> io::Result<Self> {
        let work = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let worker = work.clone();
        thread::Builder::new().name("ClipNest editor preview".into()).spawn(move || {
            let (state, changed) = &*worker;
            loop {
                let request = {
                    let mut state = changed.wait_while(state.lock().unwrap(), |state| {
                        !state.closed && state.pending.is_none()
                    }).unwrap();
                    if state.closed {
                        break;
                    }
                    state.pending.take().unwrap()
                };

                let frame = decode(&request);
                let mut state = state.lock().unwrap();
                if !request.cancel.load(Ordering::Relaxed) {
                    state.ready = Some(frame);
                }
            }
        })?;
        Ok(Self { work })
    }

    /// Seek to a time in the clip. A newer seek supersedes the active and queued seeks.
    pub fn request(&mut self, time: Duration) {
        let (state, changed) = &*self.work;
        let mut state = state.lock().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(previous) = state.latest.replace(cancel.clone()) {
            previous.store(true, Ordering::Relaxed);
        }
        state.pending = Some(Request { time, cancel });
        state.ready = None;
        changed.notify_one();
    }

    /// Take the latest result once it is ready. Returns immediately while decoding.
    pub fn poll(&self) -> Option<Result<Frame, String>> {
        self.work.0.lock().unwrap().ready.take()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let (state, changed) = &*self.work;
        let mut state = state.lock().unwrap();
        state.closed = true;
        if let Some(latest) = state.latest.take() {
            latest.store(true, Ordering::Relaxed);
        }
        changed.notify_one();
    }
}

fn decode(ffmpeg: &Path, source: &Path, hdr: bool, max_width: u32, request: &Request) -> Preview {
    let scale = format!("scale=w='min({max_width},iw)':h='min(1080,ih)':force_original_aspect_ratio=decrease");
    let filter = if hdr { format!("{},{scale}", media::tonemap()) } else { scale };
    let args = [
        ffmpeg.display().to_string(), "-hide_banner".into(), "-v".into(), "error".into(),
        "-nostdin".into(), "-filter_threads".into(), "1".into(),
        "-threads".into(), "2".into(), "-ss".into(), format!("{:.6}", request.time.as_secs_f64()),
        "-i".into(), source.display().to_string(), "-map".into(), "0:V:0".into(),
        "-frames:v".into(), "1".into(), "-vf".into(), filter,
        "-threads".into(), "1".into(), "-c:v".into(), "png".into(),
        "-pix_fmt".into(), "rgba".into(), "-f".into(), "image2pipe".into(), "-".into(),
    ];

    let output = process::run_bytes(&args, Duration::from_secs(10), Some(&request.cancel)).map_err(|error| {
        match error {
            process::RunError::Cancelled => "Preview cancelled.".into(),
            process::RunError::TimedOut => "Preview timed out.".into(),
            process::RunError::Failed(message) => message,
        }
    })?;
    if output.code != 0 {
        let message = process::tail(output.stderr.trim(), 1500);
        return Err(if message.is_empty() { "Cannot decode this clip.".into() } else { message });
    }
    if output.stdout.is_empty() {
        return Err("There is no video frame at this time.".into());
    }
    let image = image::load_from_memory_with_format(&output.stdout, image::ImageFormat::Png)
        .map_err(|error| format!("Cannot read the video frame: {error}"))?
        .into_rgba8();
    Ok(Frame { time: request.time, width: image.width(), height: image.height(), rgba: image.into_raw() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    fn wait_for_frame(player: &Player) -> Frame {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(result) = player.poll() {
                return result.unwrap();
            }
            assert!(Instant::now() < deadline, "Preview did not finish");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn scrubbing_discards_the_active_and_intermediate_requests() {
        let (started, attempts) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let mut player = Player::start(move |request| {
            started.send(request.time).unwrap();
            if request.time.is_zero() {
                blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(request.cancel.load(Ordering::Relaxed));
            }
            Ok(Frame { time: request.time, width: 1, height: 1, rgba: vec![0, 0, 0, 255] })
        }).unwrap();

        player.request(Duration::ZERO);
        assert_eq!(attempts.recv_timeout(Duration::from_secs(5)).unwrap(), Duration::ZERO);
        player.request(Duration::from_secs(1));
        player.request(Duration::from_secs(2));
        assert!(player.poll().is_none());
        release.send(()).unwrap();
        assert_eq!(attempts.recv_timeout(Duration::from_secs(5)).unwrap(), Duration::from_secs(2));

        let frame = wait_for_frame(&player);
        assert_eq!(frame.time, Duration::from_secs(2));
        assert!(player.poll().is_none());
    }

    #[test]
    #[ignore = "requires FFmpeg and FFprobe on PATH"]
    fn seeks_and_scales_video_with_ffmpeg() {
        let (ffmpeg, _) = media::tools_path("").unwrap();
        let stamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let clip = std::env::temp_dir().join(format!("clipnest-preview-{}-{stamp}.mkv", std::process::id()));
        let args = [
            ffmpeg.display().to_string(), "-v".into(), "error".into(), "-nostdin".into(),
            "-f".into(), "lavfi".into(), "-i".into(),
            "color=black:s=80x40:r=4:d=1[a];color=white:s=80x40:r=4:d=1[b];[a][b]concat=n=2:v=1:a=0".into(),
            "-c:v".into(), "ffv1".into(), "-threads".into(), "1".into(), clip.display().to_string(),
        ];
        let output = process::run(&args, Duration::from_secs(10), None).unwrap();
        assert_eq!(output.code, 0, "{}", output.stderr);
        let mut player = Player::new(ffmpeg, clip.clone(), false, 24).unwrap();
        player.request(Duration::from_millis(250));
        let early = wait_for_frame(&player);
        player.request(Duration::from_millis(1250));
        let late = wait_for_frame(&player);
        std::fs::remove_file(clip).unwrap();

        for frame in [&early, &late] {
            assert_eq!((frame.width, frame.height), (24, 12));
            assert_eq!(frame.rgba.len(), 24 * 12 * 4);
            assert_eq!(frame.rgba[3], 255);
        }
        // YUV-to-RGB rounding varies by FFmpeg build.
        assert!(early.rgba[..3].iter().all(|&value| value <= 4));
        assert!(late.rgba[..3].iter().all(|&value| value >= 251));
    }
}
