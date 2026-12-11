//! The folder of replays waiting to be streamed. Replays are picked at random and deleted once
//! played, or as soon as they turn out to be unusable.
use base64::Engine;
use bw_types::map::{CONTROLLER_COMPUTER_GAME, CONTROLLER_OCCUPIED};
use rand::seq::IteratorRandom;
use std::path::{Path, PathBuf};

pub const LOOKAHEAD: usize = 5;
/// Shorter games end before anything happens: 2 minutes of game time.
const MIN_FRAMES: i32 = 2 * 60 * 1000 / 42;
const RACES: [&str; 3] = ["Z", "T", "P"];
/// Korean map names as found in replays. The overlay's font has no Korean characters, and the
/// English names are the ones viewers know.
const MAP_NAMES: [(&str, &str); 4] = [
    ("단장의 능선", "Heartbreak Ridge"),
    ("신 피의 능선", "New Bloody Ridge"),
    ("태양의 제국", "Empire of the Sun"),
    ("투혼", "Fighting Spirit"),
];

pub struct Entry {
    pub path: PathBuf,
    /// Name and race letter.
    pub players: Vec<(String, Option<&'static str>)>,
    pub map: String,
    /// The original file name, for the download link.
    pub name: String,
}

impl Entry {
    /// "A (Z) vs B (T) on Map".
    pub fn title(&self) -> String {
        let players: Vec<String> = self
            .players
            .iter()
            .map(|(name, race)| match race {
                Some(race) => format!("{name} ({race})"),
                None => name.clone(),
            })
            .collect();
        format!("{} on {}", players.join(" vs "), self.map)
    }

    pub fn names(&self) -> Vec<String> {
        self.players.iter().map(|(name, _)| name.clone()).collect()
    }
}

pub struct Queue {
    dir: PathBuf,
    /// The next replays, in playing order.
    pub upcoming: Vec<Entry>,
}

impl Queue {
    pub fn new(dir: impl Into<PathBuf>) -> Queue {
        Queue {
            dir: dir.into(),
            upcoming: Vec::new(),
        }
    }

    /// Fills the queue up to [`LOOKAHEAD`] replays from the folder.
    pub fn refill(&mut self) {
        let files = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_file()),
            Err(err) => {
                eprintln!("cannot read {}: {err}", self.dir.display());
                if let Err(err) = std::fs::create_dir_all(&self.dir) {
                    eprintln!("cannot create {}: {err}", self.dir.display());
                }
                return;
            }
        };
        let fresh: Vec<PathBuf> = files
            .filter(|p| !self.upcoming.iter().any(|e| &e.path == p))
            .choose_multiple(
                &mut rand::thread_rng(),
                LOOKAHEAD.saturating_sub(self.upcoming.len()),
            );
        for path in fresh {
            match read_entry(&path) {
                Ok(entry) => self.upcoming.push(entry),
                Err(err) => {
                    eprintln!("skipping {}: {err}", path.display());
                    remove(&path);
                }
            }
        }
    }

    pub fn next(&mut self) -> Option<Entry> {
        (!self.upcoming.is_empty()).then(|| self.upcoming.remove(0))
    }
}

pub fn remove(path: &Path) {
    if let Err(err) = std::fs::remove_file(path) {
        eprintln!("cannot delete {}: {err}", path.display());
    }
}

fn read_entry(path: &Path) -> Result<Entry, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let replay = bw_formats::replay::parse_replay(&bytes).map_err(|e| e.to_string())?;
    if replay.frame_count < MIN_FRAMES {
        return Err(format!("too short: {} frames", replay.frame_count));
    }
    let players = (0..replay.player_names.len().min(12))
        .filter(|&i| {
            let c = replay.controllers[i];
            (c == CONTROLLER_OCCUPIED || c == CONTROLLER_COMPUTER_GAME)
                && !replay.player_names[i].is_empty()
        })
        .map(|i| {
            let race = RACES.get(replay.races[i] as usize).copied();
            (bw_hud::decode_name(&replay.player_names[i]), race)
        })
        .collect();
    Ok(Entry {
        path: path.to_path_buf(),
        players,
        map: map_name(&plain_text(&bw_hud::decode_name(&replay.map_name))),
        name: original_name(path),
    })
}

/// Text without the game's colour codes, which are control characters.
fn plain_text(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

/// The map's name in English where [`MAP_NAMES`] knows it. Otherwise characters the overlay's font
/// lacks are dropped rather than drawn as boxes.
fn map_name(name: &str) -> String {
    let mut name = name.to_string();
    for (korean, english) in MAP_NAMES {
        name = name.replace(korean, english);
    }
    // Latin, Greek and Cyrillic; Korean, Chinese and Japanese start above.
    let drawable = |c: char| c < '\u{1100}';
    if name.chars().all(drawable) {
        return name;
    }
    eprintln!("Map name without translation, add it to MAP_NAMES in queue.rs: {name}");
    let kept: String = name.chars().filter(|&c| drawable(c)).collect();
    let kept = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    if kept.chars().any(char::is_alphabetic) {
        kept
    } else {
        format!("Unknown map {kept}").trim_end().to_string()
    }
}

/// A `.rep` file keeps its name. Other files are named with the base64 of the original name,
/// which keeps characters a file system may refuse.
fn original_name(path: &Path) -> String {
    let file = path.file_name().unwrap_or_default().to_string_lossy();
    if path.extension().is_some_and(|e| e == "rep") {
        return file.to_string();
    }
    base64::engine::general_purpose::STANDARD
        .decode(file.as_bytes())
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| file.to_string())
}

/// The download link: `base` followed by the URL-encoded original file name.
pub fn link(base: &str, entry: &Entry) -> Option<String> {
    if base.is_empty() {
        return None;
    }
    let encoded: String = url::form_urlencoded::byte_serialize(entry.name.as_bytes()).collect();
    Some(format!("{base}{encoded}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rep_files_keep_their_name_and_others_are_base64() {
        assert_eq!(original_name(Path::new("q/a b.rep")), "a b.rep");
        let encoded = base64::engine::general_purpose::STANDARD.encode("x/y.rep");
        assert_eq!(original_name(&Path::new("q").join(encoded)), "x/y.rep");
        assert_eq!(original_name(Path::new("q/not base64!")), "not base64!");
    }

    #[test]
    fn map_names_in_english() {
        assert_eq!(map_name("단장의 능선 1.1"), "Heartbreak Ridge 1.1");
        assert_eq!(map_name("| iCCup | 투혼 1.3"), "| iCCup | Fighting Spirit 1.3");
        assert_eq!(map_name("Python 1.3"), "Python 1.3");
        assert_eq!(map_name("모르는 맵 2.0"), "Unknown map 2.0");
        assert_eq!(map_name("모르는 Ridge"), "Ridge");
    }

    #[test]
    fn the_link_encodes_the_name() {
        let entry = Entry {
            path: PathBuf::new(),
            players: vec![],
            map: String::new(),
            name: "a b&c.rep".into(),
        };
        assert_eq!(
            link("https://x/", &entry).as_deref(),
            Some("https://x/a+b%26c.rep")
        );
        assert_eq!(link("", &entry), None);
    }
}
