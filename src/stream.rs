//! Sends frames to ffmpeg: one process for the whole stream, started again if it fails.
use crate::game::{AUDIO_RATE, Frame, VIDEO_FPS};
use crate::picture::{HEIGHT, OverlayFrame, Painter, WIDTH, YUV_SIZE, YuvTable};
use crate::relay::{self, Destination};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How far the stream may run ahead of the wall clock; ffmpeg and the pipes buffer that much.
const MAX_AHEAD: Duration = Duration::from_secs(1);
const RESTART_DELAY: Duration = Duration::from_secs(5);
/// A frame that takes longer than this to hand over means ffmpeg is stuck.
const STALL: Duration = Duration::from_secs(10);
const INPUT_OPTIONS: [&str; 4] = ["-probesize", "32", "-analyzeduration", "0"];

/// An ffmpeg process: video on its stdin, audio on file descriptor 3. With destinations, it
/// writes MPEG-TS to its stdout, and a thread hands that on to the senders.
struct Encoder {
    child: Child,
    video: SyncSender<Vec<u8>>,
    audio: Sender<Vec<u8>>,
    threads: Vec<JoinHandle<()>>,
}

impl Encoder {
    fn start(output: &[String], destinations: &[Destination]) -> std::io::Result<Encoder> {
        // An inherited pipe, not a named one: opening a named pipe waits forever if ffmpeg dies
        // before it opens its end.
        let (audio_read, mut audio_write) = std::io::pipe()?;
        let fd = audio_read.as_raw_fd();
        let mut command = Command::new("ffmpeg");
        command
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            // Both inputs are raw with known properties. Examining one would read seconds of it
            // while the other pipe fills up and blocks us: both sides would wait forever.
            .args(INPUT_OPTIONS)
            .args(["-f", "rawvideo", "-pix_fmt", "yuv420p"])
            .args(["-s", &format!("{WIDTH}x{HEIGHT}"), "-r", &VIDEO_FPS.to_string()])
            // Tagging the input, not the output, keeps ffmpeg from inserting a colour conversion.
            .args(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"])
            .args(["-color_range", "tv", "-i", "-"])
            .args(INPUT_OPTIONS)
            .args(["-f", "s16le", "-ar", &AUDIO_RATE.to_string(), "-ac", "2", "-i", "pipe:3"])
            .args(output)
            .stdin(Stdio::piped());
        if !destinations.is_empty() {
            command.args(["-f", "mpegts", "pipe:1"]).stdout(Stdio::piped());
        }
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(move || {
                let moved = if fd == 3 {
                    libc::fcntl(3, libc::F_SETFD, 0)
                } else {
                    libc::dup2(fd, 3)
                };
                if moved < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        drop(audio_read);
        let mut stdin = child.stdin.take().unwrap();
        let encoded = child.stdout.take();

        let (video, video_frames) = mpsc::sync_channel::<Vec<u8>>(2);
        // Unbounded: the video channel already keeps the producer from running ahead.
        let (audio, audio_frames) = mpsc::channel::<Vec<u8>>();
        let mut threads = vec![
            std::thread::spawn(move || {
                for frame in video_frames {
                    if stdin.write_all(&frame).is_err() {
                        break;
                    }
                }
            }),
            std::thread::spawn(move || {
                for samples in audio_frames {
                    if audio_write.write_all(&samples).is_err() {
                        break;
                    }
                }
            }),
        ];
        if let Some(encoded) = encoded {
            let destinations = destinations.to_vec();
            threads.push(std::thread::spawn(move || relay::fan_out(encoded, destinations)));
        }
        Ok(Encoder {
            child,
            video,
            audio,
            threads,
        })
    }

    fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Closes ffmpeg's inputs and waits until it has written everything.
    fn finish(self) -> Option<ExitStatus> {
        let Encoder {
            mut child,
            video,
            audio,
            threads,
        } = self;
        drop(video);
        drop(audio);
        for t in threads {
            t.join().ok();
        }
        child.wait().ok()
    }
}

enum Job {
    Frame(Vec<u8>, Arc<YuvTable>, OverlayFrame),
    /// Where finished pictures go from now on; None drops them.
    Sink(Option<SyncSender<Vec<u8>>>),
}

/// Converts and draws pictures, and keeps egui's textures across ffmpeg restarts.
fn drawing(jobs: Receiver<Job>) {
    let mut painter = Painter::default();
    let mut sink: Option<SyncSender<Vec<u8>>> = None;
    for job in jobs {
        match job {
            Job::Sink(s) => sink = s,
            Job::Frame(indexed, yuv, overlay) => {
                let mut out = vec![0u8; YUV_SIZE];
                yuv.convert(&indexed, &mut out);
                // Drawn even without a sink: the texture changes must not be lost.
                painter.paint(overlay, &mut out);
                if let Some(s) = &sink
                    && s.send(out).is_err()
                {
                    sink = None;
                }
            }
        }
    }
}

/// Reports when ffmpeg takes no frames: a hang would otherwise show nothing at all.
fn watchdog(started: Instant, handed_over: &AtomicU64) {
    let mut stalled = false;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let last = Duration::from_millis(handed_over.load(Ordering::Relaxed));
        let waiting = started.elapsed().saturating_sub(last);
        if waiting > STALL && !stalled {
            eprintln!("ffmpeg has taken no frames for {} s", waiting.as_secs());
        } else if waiting <= STALL && stalled {
            eprintln!("ffmpeg takes frames again");
        }
        stalled = waiting > STALL;
    }
}

pub struct Stream {
    /// ffmpeg's output options; also the file to write, without destinations.
    output: Vec<String>,
    destinations: Vec<Destination>,
    /// Hold frames back to the wall clock.
    pace: bool,
    /// Start ffmpeg again when it fails, instead of giving up.
    restart: bool,
    encoder: Option<Encoder>,
    restart_at: Option<Instant>,
    jobs: SyncSender<Job>,
    drawing: JoinHandle<()>,
    started: Instant,
    frames: u64,
    /// When the last frame was handed over, in milliseconds since `started`, for the watchdog.
    handed_over: Arc<AtomicU64>,
}

impl Stream {
    /// Without `destinations`, `output` ends with the file to write.
    pub fn new(
        output: Vec<String>,
        destinations: Vec<Destination>,
        pace: bool,
        restart: bool,
    ) -> Stream {
        let (jobs, received) = mpsc::sync_channel(2);
        let started = Instant::now();
        let handed_over = Arc::new(AtomicU64::new(0));
        std::thread::spawn({
            let handed_over = handed_over.clone();
            move || watchdog(started, &handed_over)
        });
        let mut stream = Stream {
            output,
            destinations,
            pace,
            restart,
            encoder: None,
            restart_at: Some(Instant::now()),
            jobs,
            drawing: std::thread::spawn(move || drawing(received)),
            started,
            frames: 0,
            handed_over,
        };
        stream.keep_encoder_running();
        stream
    }

    /// Video frames sent so far.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Sends one frame. Returns false if ffmpeg stopped and is not to be restarted.
    pub fn send(&mut self, frame: Frame) -> bool {
        if self.frames % VIDEO_FPS as u64 == 0 && !self.keep_encoder_running() {
            return false;
        }
        if let Some(e) = &self.encoder {
            // Audio first: if ffmpeg waits for the audio of this frame, it is already on its way.
            e.audio.send(frame.pcm).ok();
        }
        self.jobs
            .send(Job::Frame(frame.indexed, frame.yuv, frame.overlay))
            .expect("drawing thread stopped");
        self.handed_over
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
        self.frames += 1;
        if self.pace {
            let due = self.started + Duration::from_nanos(self.frames * 1_000_000_000 / VIDEO_FPS as u64);
            let ahead = due.saturating_duration_since(Instant::now());
            if ahead > MAX_AHEAD {
                std::thread::sleep(ahead - MAX_AHEAD);
            }
        }
        true
    }

    /// Returns false if ffmpeg is gone for good.
    fn keep_encoder_running(&mut self) -> bool {
        if let Some(e) = &mut self.encoder
            && let Some(status) = e.exited()
        {
            eprintln!("ffmpeg stopped: {status}");
            self.jobs.send(Job::Sink(None)).ok();
            self.encoder.take().unwrap().finish();
            if !self.restart {
                return false;
            }
            self.restart_at = Some(Instant::now() + RESTART_DELAY);
        }
        if self.encoder.is_none() && self.restart_at.is_some_and(|t| Instant::now() >= t) {
            match Encoder::start(&self.output, &self.destinations) {
                Ok(e) => {
                    self.jobs.send(Job::Sink(Some(e.video.clone()))).ok();
                    self.encoder = Some(e);
                    self.restart_at = None;
                }
                Err(err) => {
                    eprintln!("cannot start ffmpeg: {err}");
                    if !self.restart {
                        return false;
                    }
                    self.restart_at = Some(Instant::now() + RESTART_DELAY);
                }
            }
        }
        true
    }

    /// Lets ffmpeg write everything and stops it.
    pub fn finish(self) -> Option<ExitStatus> {
        let Stream {
            encoder,
            jobs,
            drawing,
            ..
        } = self;
        jobs.send(Job::Sink(None)).ok();
        drop(jobs);
        drawing.join().ok();
        encoder.and_then(Encoder::finish)
    }
}
