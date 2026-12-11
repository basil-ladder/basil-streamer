//! Says "<A>, versus, <B>." before a game and "<winner>, wins." after it, in a voice made with
//! Piper (text to speech) and ffmpeg.
use crate::game::{AUDIO_RATE, PCM_FRAME_BYTES, SAMPLES_PER_FRAME};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The voice: pitched down, mids cut, presence raised, with reverse reverb swelling into each word.
/// The impulse response is decaying noise, -60 dB after 1.2 s.
const EFFECT: &str = "\
aevalsrc='(random(0)*2-1)*exp(-5.756*t)*min(t/0.02,1)':s=48000:d=1.44,lowpass=f=4000,asplit[ir1][ir2];\
[0]aresample=48000,rubberband=pitch=0.85:formant=preserved:pitchq=quality:transients=crisp,\
highpass=f=45,lowshelf=f=180:g=9,equalizer=f=90:t=q:w=1:g=4,equalizer=f=800:t=q:w=1.4:g=-14,\
equalizer=f=3200:t=q:w=1.2:g=12,acompressor=threshold=-22dB:ratio=3:attack=10:release=200:makeup=2,\
adelay=1000:all=1,apad=pad_dur=1.2,asplit=3[dry][rev][tail];\
[rev]areverse[rev2];[rev2][ir1]afir=dry=10:wet=10:irnorm=1,areverse[swell];\
[tail][ir2]afir=dry=10:wet=10:irnorm=1[tail2];\
[dry][swell][tail2]amix=inputs=3:weights=1 0.5 0.1:normalize=0,loudnorm=I=-16:TP=-1,\
silenceremove=start_periods=1:start_threshold=-55dB,\
silenceremove=stop_periods=-1:stop_threshold=-60dB:stop_duration=0.3";

#[derive(Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Piper voice model (.onnx, with its .onnx.json next to it); empty turns the announcer off.
    pub model: PathBuf,
    /// The Piper program.
    pub piper: String,
    /// Clips, one `<name>.wav` per player. A file put there by hand is used as it is.
    pub folder: PathBuf,
    /// How to say a name the voice gets wrong: player name = text to speak.
    pub say: HashMap<String, String>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            model: PathBuf::new(),
            piper: "piper".into(),
            folder: "announcer".into(),
            say: HashMap::new(),
        }
    }
}

type Clips = Arc<Mutex<HashMap<String, Arc<[i16]>>>>;
type Matchup = Arc<Mutex<Option<(Vec<String>, Arc<[i16]>)>>>;

/// Clips are mono at [`AUDIO_RATE`].
pub struct Announcer {
    settings: Arc<Settings>,
    /// Winner clips by player name.
    clips: Clips,
    /// The latest "A, versus, B." with its players. Not kept on disk: there are too many pairings.
    matchup: Matchup,
    /// The players of the matchup asked for last, so it is made only once.
    requested: Mutex<Vec<String>>,
    /// Keeps the temporary files of matchups made at the same time apart.
    made: Arc<AtomicUsize>,
}

impl Announcer {
    pub fn new(settings: Settings) -> Announcer {
        Announcer {
            settings: Arc::new(settings),
            clips: Clips::default(),
            matchup: Matchup::default(),
            requested: Mutex::default(),
            made: Arc::default(),
        }
    }

    /// Makes or loads the clips in the background, so they are ready when the game ends without
    /// holding up the stream.
    pub fn prepare(&self, names: Vec<String>) {
        let settings = self.settings.clone();
        let clips = self.clips.clone();
        std::thread::spawn(move || {
            for name in names {
                if clips.lock().unwrap().contains_key(&name) {
                    continue;
                }
                match load_or_make(&settings, &name) {
                    Ok(clip) => {
                        clips.lock().unwrap().insert(name, clip.into());
                    }
                    Err(err) => eprintln!("Announcer: no clip for {name}: {err}"),
                }
            }
        });
    }

    pub fn clip(&self, name: &str) -> Option<Arc<[i16]>> {
        self.clips.lock().unwrap().get(name).cloned()
    }

    /// Makes "A, versus, B." in the background.
    pub fn prepare_matchup(&self, names: Vec<String>) {
        let mut requested = self.requested.lock().unwrap();
        if *requested == names {
            return;
        }
        requested.clone_from(&names);
        let settings = self.settings.clone();
        let matchup = self.matchup.clone();
        let n = self.made.fetch_add(1, Ordering::Relaxed);
        std::thread::spawn(move || {
            let spoken: Vec<String> = names.iter().map(|n| say(&settings, n)).collect();
            // Leading dot: no player's file name starts with one.
            let path = settings.folder.join(format!(".matchup-{n}.wav"));
            let clip = make(&settings, &format!("{}.", spoken.join(", versus, ")), &path)
                .and_then(|()| decode(&path));
            std::fs::remove_file(&path).ok();
            match clip {
                Ok(clip) => *matchup.lock().unwrap() = Some((names, clip.into())),
                Err(err) => eprintln!("Announcer: no matchup for {}: {err}", names.join(" vs ")),
            }
        });
    }

    pub fn matchup(&self, names: &[String]) -> Option<Arc<[i16]>> {
        match &*self.matchup.lock().unwrap() {
            Some((players, clip)) if players == names => Some(clip.clone()),
            _ => None,
        }
    }
}

/// Adds one video frame of `clip`, from sample `start`, to stereo s16le `pcm`.
pub fn mix(pcm: &mut [u8], clip: &[i16], start: usize) {
    let part = clip.iter().skip(start).take(SAMPLES_PER_FRAME);
    for (out, &v) in pcm[..PCM_FRAME_BYTES].chunks_exact_mut(2).zip(part.flat_map(|v| [v, v])) {
        let s = i16::from_le_bytes([out[0], out[1]]).saturating_add(v);
        out.copy_from_slice(&s.to_le_bytes());
    }
}

fn load_or_make(settings: &Settings, name: &str) -> Result<Vec<i16>, String> {
    let path = settings.folder.join(format!("{}.wav", file_name(name)));
    if !path.exists() {
        // The comma makes a short pause, and ending the sentence on "wins" lets the voice fall there.
        make(settings, &format!("{}, wins.", say(settings, name)), &path)?;
        println!("Announcer: made {}", path.display());
    }
    decode(&path)
}

fn say(settings: &Settings, name: &str) -> String {
    settings.say.get(name).cloned().unwrap_or_else(|| spoken(name))
}

fn make(settings: &Settings, text: &str, path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(&settings.folder).map_err(|e| e.to_string())?;
    // Temporary names, so a crash never leaves a half clip that would count as finished.
    let speech = path.with_extension("speech.tmp");
    let done = path.with_extension("tmp");
    run(
        Command::new(&settings.piper)
            .arg("-m")
            .arg(&settings.model)
            .args(["--length-scale", "1.5", "-f"])
            .arg(&speech),
        Some(text.to_string()),
    )?;
    let result = run(
        Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&speech)
            .args(["-filter_complex", EFFECT, "-ac", "1", "-ar", "48000", "-f", "wav"])
            .arg(&done),
        None,
    );
    std::fs::remove_file(&speech).ok();
    result?;
    std::fs::rename(&done, path).map_err(|e| e.to_string())
}

fn decode(path: &Path) -> Result<Vec<i16>, String> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "s16le", "-ac", "1", "-ar", &AUDIO_RATE.to_string(), "-"])
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    if !out.status.success() {
        return Err(format!("ffmpeg could not read {}", path.display()));
    }
    Ok(out
        .stdout
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect())
}

/// Runs at low priority, so making a clip does not hold up the stream.
fn run(command: &mut Command, input: Option<String>) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let program = command.get_program().to_string_lossy().into_owned();
    // SAFETY: nice() is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::nice(10);
            Ok(())
        });
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    if let Some(text) = input {
        use std::io::Write;
        child.stdin.take().unwrap().write_all(text.as_bytes()).ok();
    }
    drop(child.stdin.take());
    let out = child.wait_with_output().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("{program}: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Keeps file names safe whatever a player calls themselves.
fn file_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect()
}

/// Splits joined words ("PurpleWave" → "Purple Wave"), but not short prefixes such as the "Mc" of
/// "McRave", which the voice reads better whole.
fn spoken(name: &str) -> String {
    let mut out = String::new();
    let mut lower_run = 0;
    for c in name.chars() {
        if c == '_' {
            out.push(' ');
            lower_run = 0;
            continue;
        }
        if c.is_uppercase() && lower_run >= 3 {
            out.push(' ');
        }
        lower_run = if c.is_lowercase() { lower_run + 1 } else { 0 };
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_joined_words() {
        assert_eq!(spoken("PurpleWave"), "Purple Wave");
        assert_eq!(spoken("BananaBrain"), "Banana Brain");
        assert_eq!(spoken("McRave"), "McRave");
        assert_eq!(spoken("XIMP"), "XIMP");
        assert_eq!(spoken("iron_bot"), "iron bot");
    }

    #[test]
    fn mix_saturates() {
        let mut pcm = vec![0u8; PCM_FRAME_BYTES];
        pcm[..2].copy_from_slice(&30000i16.to_le_bytes());
        mix(&mut pcm, &[10000, -5], 0);
        assert_eq!(i16::from_le_bytes([pcm[0], pcm[1]]), i16::MAX);
        assert_eq!(i16::from_le_bytes([pcm[2], pcm[3]]), 10000);
        assert_eq!(i16::from_le_bytes([pcm[4], pcm[5]]), -5);
    }
}
