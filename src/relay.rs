//! Sends the encoded stream to each destination through its own ffmpeg, which only copies. A
//! destination that fails is started again on its own; the others carry on.
use std::io::{Read, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const RESTART_DELAY: Duration = Duration::from_secs(5);
/// Chunks a sender may fall behind before data for it is dropped: a few seconds of stream.
const BACKLOG: usize = 256;

#[derive(Clone)]
pub struct Destination {
    /// For the log: the address without the stream key.
    pub name: String,
    /// The full address, key included.
    pub url: String,
}

/// Reads the encoder's MPEG-TS output and hands it to every destination until the encoder ends.
/// MPEG-TS can be joined anywhere, so a sender started late begins at the next keyframe.
pub fn fan_out(mut stream: ChildStdout, destinations: Vec<Destination>) {
    let mut senders: Vec<Sender> = destinations.into_iter().map(Sender::new).collect();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let n = match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let chunk: Arc<[u8]> = buffer[..n].into();
        for s in &mut senders {
            s.send(&chunk);
        }
    }
    for s in senders {
        if let Some(r) = s.running {
            r.stop();
        }
    }
}

struct Sender {
    destination: Destination,
    running: Option<Running>,
    start_at: Instant,
    /// Whether data is being dropped, so that the log says so once.
    dropping: bool,
}

struct Running {
    child: Child,
    input: SyncSender<Arc<[u8]>>,
    writer: JoinHandle<()>,
}

impl Running {
    fn start(url: &str) -> std::io::Result<Running> {
        let mut child = Command::new("ffmpeg")
            // A sender started mid-stream sees frames before the first keyframe; looking only at
            // keyframes keeps it from logging an error for each of them.
            .args(["-hide_banner", "-loglevel", "error", "-y", "-skip_frame:v", "nokey"])
            .args(["-f", "mpegts", "-i", "-"])
            .args(["-c", "copy", "-f", "flv", url])
            .stdin(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        let (input, chunks) = mpsc::sync_channel::<Arc<[u8]>>(BACKLOG);
        let writer = std::thread::spawn(move || {
            for chunk in chunks {
                if stdin.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
        Ok(Running {
            child,
            input,
            writer,
        })
    }

    /// Kills it rather than letting it finish: a stuck connection could otherwise hold us up.
    fn stop(self) {
        let Running {
            mut child,
            input,
            writer,
        } = self;
        child.kill().ok();
        drop(input);
        writer.join().ok();
        child.wait().ok();
    }
}

impl Sender {
    fn new(destination: Destination) -> Sender {
        Sender {
            destination,
            running: None,
            start_at: Instant::now(),
            dropping: false,
        }
    }

    fn send(&mut self, chunk: &Arc<[u8]>) {
        let name = &self.destination.name;
        if let Some(r) = &mut self.running
            && let Ok(Some(status)) = r.child.try_wait()
        {
            eprintln!("{name}: ffmpeg stopped: {status}");
            self.running.take().unwrap().stop();
            self.start_at = Instant::now() + RESTART_DELAY;
        }
        if self.running.is_none() && Instant::now() >= self.start_at {
            match Running::start(&self.destination.url) {
                Ok(r) => self.running = Some(r),
                Err(err) => {
                    eprintln!("{name}: cannot start ffmpeg: {err}");
                    self.start_at = Instant::now() + RESTART_DELAY;
                }
            }
        }
        let Some(r) = &self.running else {
            return;
        };
        match r.input.try_send(chunk.clone()) {
            Ok(()) => {
                if self.dropping {
                    eprintln!("{name}: keeps up again");
                }
                self.dropping = false;
            }
            Err(TrySendError::Full(_)) => {
                if !self.dropping {
                    eprintln!("{name}: falls behind, dropping data");
                }
                self.dropping = true;
            }
            // The sender has stopped; the next chunk notices and starts it again.
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}
