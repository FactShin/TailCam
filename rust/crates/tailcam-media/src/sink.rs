//! Writing a video file by piping frames to ffmpeg.
//!
//! Ported from `src/tailcam/media/video_sink.py`. Browsers only play H.264
//! inside an `.mp4`, so recordings are encoded by an ffmpeg child process
//! running libx264.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::time::{Duration, Instant};

use tailcam_core::{disk, hostinfo, proc};

/// Refuse to start a recording with less free space than this: a clip that
/// dies when the disk fills is worth nothing, and the space is better left
/// for retention to manage.
pub const MIN_FREE_BYTES: u64 = 200 * 1024 * 1024;
/// How long the encoder gets to finish the file after the last frame.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(120);

/// What is written to the encoder's input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// One complete JPEG image per frame. A camera that delivers JPEG is
    /// recorded without TailCam ever decoding a frame.
    Jpeg,
    /// Packed 8-bit RGB, `width * height * 3` bytes per frame.
    Rgb,
}

/// yuv420p needs even dimensions; round down so ffmpeg never rejects a frame.
pub fn even(size: (u32, u32)) -> (u32, u32) {
    ((size.0 - size.0 % 2).max(2), (size.1 - size.1 % 2).max(2))
}

/// The ffmpeg arguments for one recording.
pub fn command_args(path: &Path, fps: f64, size: (u32, u32), input: Input) -> Vec<String> {
    let (out_w, out_h) = even(size);
    let rate = format!("{:.3}", fps.max(1.0));
    let mut args: Vec<String> =
        ["-hide_banner", "-loglevel", "error", "-y"].map(String::from).to_vec();
    match input {
        Input::Jpeg => {
            args.extend(["-f", "mjpeg", "-framerate", &rate, "-i", "pipe:0"].map(String::from))
        }
        Input::Rgb => args.extend(
            [
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "-s",
                &format!("{}x{}", size.0, size.1),
                "-r",
                &rate,
                "-i",
                "pipe:0",
            ]
            .map(String::from),
        ),
    }
    args.extend(
        [
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            hostinfo::x264_preset(),
            "-crf",
            "23",
            "-pix_fmt",
            "yuv420p",
            "-threads",
            &hostinfo::encode_threads().to_string(),
            "-vf",
            &format!("scale={out_w}:{out_h}"),
        ]
        .map(String::from),
    );
    // No `+faststart` for live recordings: it rewrites the whole file after
    // the trailer, which on a Raspberry Pi's SD card takes longer than any
    // sane close timeout for a long clip. The encoder was killed mid-rewrite
    // and the clip lost. An mp4 with its index at the end still plays over
    // HTTP range requests.
    args.push(path.display().to_string());
    args
}

pub struct FfmpegSink {
    path: PathBuf,
    /// Frame size the encoder was opened for.
    pub size: (u32, u32),
    pub input: Input,
    child: Child,
    stdin: Option<ChildStdin>,
    stderr: Option<std::thread::JoinHandle<Vec<u8>>>,
    failed: bool,
    pub frames: u64,
}

impl FfmpegSink {
    pub fn open(
        ffmpeg: &Path,
        path: &Path,
        fps: f64,
        size: (u32, u32),
        input: Input,
    ) -> std::io::Result<Self> {
        let mut child = proc::hidden(ffmpeg)
            .args(command_args(path, fps, size, input))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take();
        // Drain stderr as it is written, so a chatty encoder can never fill
        // the pipe and stall with the file half written.
        let stderr = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut output = Vec::new();
                let _ = pipe.read_to_end(&mut output);
                output
            })
        });
        Ok(Self {
            path: path.to_path_buf(),
            size,
            input,
            child,
            stdin,
            stderr,
            failed: false,
            frames: 0,
        })
    }

    /// The encoder died (disk full, killed): the session should end.
    pub fn failed(&mut self) -> bool {
        self.failed || !matches!(self.child.try_wait(), Ok(None))
    }

    /// Write one frame in the sink's input format. False once the pipe broke.
    pub fn write(&mut self, frame: &[u8]) -> bool {
        let Some(stdin) = self.stdin.as_mut().filter(|_| !self.failed) else { return false };
        match stdin.write_all(frame) {
            Ok(()) => {
                self.frames += 1;
                true
            }
            Err(error) => {
                self.failed = true;
                tracing::error!("ffmpeg recording pipe broke for {}: {error}", self.name());
                false
            }
        }
    }

    fn name(&self) -> String {
        self.path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// A clip the encoder did not finish has no index and cannot play;
    /// leaving it on disk would only hide space from retention.
    fn discard_partial(&self) {
        let _ = std::fs::remove_file(&self.path);
    }

    /// Finish the file. True if a playable clip was written.
    pub fn close(mut self) -> bool {
        // Closing the input is how ffmpeg learns the stream has ended.
        drop(self.stdin.take());
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        let status = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() >= deadline => break None,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break None,
            }
        };
        let Some(status) = status else {
            let _ = self.child.kill();
            let _ = self.child.wait();
            tracing::error!("ffmpeg did not finish {} in time; killed", self.name());
            self.discard_partial();
            return false;
        };
        let stderr = self.stderr.take().and_then(|reader| reader.join().ok()).unwrap_or_default();
        if !status.success() {
            let text = String::from_utf8_lossy(&stderr);
            let tail: String =
                text.chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect();
            tracing::error!("ffmpeg exited {status} for {}: {tail}", self.name());
            self.discard_partial();
            return false;
        }
        let ok = !self.failed && self.frames > 0;
        if !ok {
            self.discard_partial();
        }
        ok
    }
}

impl Drop for FfmpegSink {
    fn drop(&mut self) {
        // Reached only when a sink is abandoned without `close`: never leave
        // an encoder running.
        if matches!(self.child.try_wait(), Ok(None)) {
            drop(self.stdin.take());
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Free space where `path` will be written, if it can be determined.
pub fn free_bytes(path: &Path) -> Option<u64> {
    let folder = if path.is_dir() { path } else { path.parent()? };
    disk::usage(&disk::nearest_existing(folder)).map(|usage| usage.free)
}

/// Start an encoder writing `path`. `None` if there is too little disk
/// space, no ffmpeg, or ffmpeg does not start.
pub fn open_video_sink(
    path: &Path,
    fps: f64,
    size: (u32, u32),
    input: Input,
) -> Option<FfmpegSink> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    if let Some(free) = free_bytes(path).filter(|free| *free < MIN_FREE_BYTES) {
        tracing::error!("not recording {name}: only {:.0} MB free", free as f64 / 1e6);
        return None;
    }
    let Some(ffmpeg) = crate::ffmpeg::path() else {
        tracing::error!("not recording {name}: ffmpeg is not installed");
        return None;
    };
    match FfmpegSink::open(&ffmpeg, path, fps, size, input) {
        Ok(mut sink) => {
            // A binary that dies at once (a broken build, no libx264) shows
            // up here rather than on the first write.
            if sink.failed() {
                sink.close();
                tracing::error!("ffmpeg exited immediately; cannot record {name}");
                return None;
            }
            Some(sink)
        }
        Err(error) => {
            tracing::error!("ffmpeg could not be started ({error}); cannot record {name}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_dimensions_are_even() {
        assert_eq!(even((1280, 720)), (1280, 720));
        assert_eq!(even((1281, 721)), (1280, 720));
        assert_eq!(even((1, 1)), (2, 2));
    }

    #[test]
    fn commands_differ_only_in_their_input() {
        let rgb = command_args(Path::new("/m/clip.mp4"), 15.0, (641, 480), Input::Rgb);
        let text = rgb.join(" ");
        assert!(text.starts_with("-hide_banner -loglevel error -y -f rawvideo -pix_fmt rgb24 -s 641x480 -r 15.000 -i pipe:0 -an -c:v libx264"));
        assert!(text.contains("-crf 23 -pix_fmt yuv420p"));
        assert!(text.ends_with("-vf scale=640:480 /m/clip.mp4"));
        assert!(!text.contains("faststart"));
        let jpeg = command_args(Path::new("/m/clip.mp4"), 0.2, (640, 480), Input::Jpeg).join(" ");
        // The rate never goes below one frame per second.
        assert!(jpeg.contains("-f mjpeg -framerate 1.000 -i pipe:0"));
        assert_eq!(jpeg.split("-an").nth(1), text.split("-an").nth(1));
    }

    #[test]
    fn free_space_is_read_from_the_nearest_existing_folder() {
        let missing = std::env::temp_dir().join("tailcam-no-such-dir/sub/clip.mp4");
        assert!(free_bytes(&missing).is_some_and(|free| free > 0));
    }
}
