//! Plays the game's music under a game: tracks of the players' races, in random order.
use crate::game::{AUDIO_RATE, PCM_FRAME_BYTES};
use rand::seq::SliceRandom;
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

/// Video frames decoded ahead, so starting the next track never holds up the stream.
const AHEAD: usize = 60;

#[derive(Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Tracks named after their race, such as "terran1.ogg"; empty turns the music off.
    pub folder: PathBuf,
    /// 1.0 is the volume of the files.
    pub volume: f32,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            folder: PathBuf::new(),
            volume: 0.25,
        }
    }
}

/// The music of one game. Dropping it stops the decoder.
pub struct Music {
    /// s16le stereo, one video frame each.
    frames: Receiver<Vec<u8>>,
}

impl Music {
    /// `races` are letters as in the titles: "Z", "T", "P".
    pub fn start(settings: &Settings, races: &[&str]) -> Option<Music> {
        if settings.folder.as_os_str().is_empty() {
            return None;
        }
        let mut files: Vec<PathBuf> = match std::fs::read_dir(&settings.folder) {
            Ok(dir) => dir.flatten().map(|e| e.path()).filter(|p| is_for(p, races)).collect(),
            Err(err) => {
                eprintln!("Music: cannot read {}: {err}", settings.folder.display());
                return None;
            }
        };
        if files.is_empty() {
            eprintln!("Music: no tracks for {races:?} in {}", settings.folder.display());
            return None;
        }
        files.shuffle(&mut rand::thread_rng());
        let volume = settings.volume;
        let (sender, frames) = sync_channel(AHEAD);
        std::thread::spawn(move || {
            for file in files.iter().cycle() {
                match decode(file, volume, &sender) {
                    Ok(true) => {}
                    Ok(false) => return,
                    Err(err) => {
                        eprintln!("Music: {}: {err}", file.display());
                        return;
                    }
                }
            }
        });
        Some(Music { frames })
    }

    /// Adds the next video frame of music to `pcm`.
    pub fn mix(&self, pcm: &mut [u8], gain: f32) {
        let Ok(music) = self.frames.recv() else {
            return;
        };
        for (out, m) in pcm.chunks_exact_mut(2).zip(music.chunks_exact(2)) {
            let m = i16::from_le_bytes([m[0], m[1]]) as f32 * gain;
            let s = i16::from_le_bytes([out[0], out[1]]).saturating_add(m as i16);
            out.copy_from_slice(&s.to_le_bytes());
        }
    }
}

fn is_for(path: &Path, races: &[&str]) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    races.iter().any(|&race| {
        name.starts_with(match race {
            "Z" => "zerg",
            "T" => "terran",
            _ => "protoss",
        })
    })
}

/// Sends one track; false if the game ended meanwhile.
fn decode(file: &Path, volume: f32, frames: &SyncSender<Vec<u8>>) -> Result<bool, String> {
    let mut child = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(file)
        .args(["-vn", "-af", &format!("volume={volume}")])
        .args(["-f", "s16le", "-ac", "2", "-ar", &AUDIO_RATE.to_string(), "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    let mut out = child.stdout.take().unwrap();
    let (mut sent, mut wanted) = (false, true);
    let mut buffer = vec![0; PCM_FRAME_BYTES];
    while wanted && out.read_exact(&mut buffer).is_ok() {
        wanted = frames.send(buffer.clone()).is_ok();
        sent = true;
    }
    child.kill().ok();
    child.wait().ok();
    if sent { Ok(wanted) } else { Err("no sound in it".into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_by_race() {
        assert!(is_for(Path::new("music/Terran1.ogg"), &["Z", "T"]));
        assert!(is_for(Path::new("music/zerg4.wav"), &["Z", "T"]));
        assert!(!is_for(Path::new("music/protoss1.ogg"), &["Z", "T"]));
        assert!(!is_for(Path::new("music/title.ogg"), &["P"]));
    }
}
