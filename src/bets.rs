//! Bets of play points on the winner of a game, and the viewers' points.
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::PathBuf;

const START_POINTS: i64 = 1000;
const DEFAULT_STAKE: i64 = 100;
/// Nobody drops below this, so everyone can always bet again.
const MIN_POINTS: i64 = 100;
/// How many viewers a list names, to keep it within Twitch's 500 characters.
const LISTED: usize = 5;

struct Bet {
    /// Index into `Bets::players`.
    on: usize,
    stake: i64,
}

pub struct Bets {
    file: PathBuf,
    /// By login name; only viewers who have had a bet decided.
    points: BTreeMap<String, i64>,
    players: [String; 2],
    open: bool,
    /// By login name. Stakes stay in `points` until the game is decided, so a game without a
    /// winner, or a restart of the program, costs nobody anything.
    bets: BTreeMap<String, Bet>,
}

impl Bets {
    /// Fails if `file` exists but cannot be read, rather than overwrite everyone's points later.
    pub fn load(file: PathBuf) -> Result<Bets, String> {
        let points = match std::fs::read_to_string(&file) {
            Ok(text) => toml::from_str(&text).map_err(|e| format!("{}: {e}", file.display()))?,
            Err(err) if err.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(format!("{}: {err}", file.display())),
        };
        Ok(Bets {
            file,
            points,
            players: Default::default(),
            open: false,
            bets: BTreeMap::new(),
        })
    }

    /// Starts a new round. Returns false if one cannot bet on these players: only on two with
    /// different names.
    pub fn open(&mut self, players: &[String]) -> bool {
        self.bets.clear();
        self.open = match players {
            [a, b] if a.to_lowercase() != b.to_lowercase() => {
                self.players = [a.clone(), b.clone()];
                true
            }
            _ => false,
        };
        self.open
    }

    /// Ends betting. Returns how many bets each player got, unless there are none.
    pub fn close(&mut self) -> Option<String> {
        if !std::mem::take(&mut self.open) || self.bets.is_empty() {
            return None;
        }
        let on = |p| self.bets.values().filter(|b| b.on == p).count();
        let [a, b] = &self.players;
        Some(format!("Bets are closed: {} on {a}, {} on {b}", on(0), on(1)))
    }

    /// `args` is "<player> [points]"; a second bet replaces the first. Returns the answer.
    pub fn bet(&mut self, user: &str, args: &str) -> String {
        if !self.open {
            return format!("@{user} bets are closed");
        }
        let [a, b] = &self.players;
        let args = args.split_whitespace().collect::<Vec<_>>().join(" ");
        // The whole text first: a name may end in a number.
        let (on, stake) = match args.rsplit_once(' ') {
            _ if self.player(&args).is_some() => (self.player(&args), Ok(DEFAULT_STAKE)),
            Some((name, stake)) => (self.player(name), stake.parse::<i64>()),
            None => (None, Ok(DEFAULT_STAKE)),
        };
        let (Some(on), Ok(stake)) = (on, stake) else {
            return format!("@{user} write !bet {a} or !bet {b}, and how many points if not {DEFAULT_STAKE}");
        };
        let points = self.points_of(user);
        if stake < 1 || stake > points {
            return format!("@{user} you can bet 1 to {points} points");
        }
        self.bets.insert(user.to_string(), Bet { on, stake });
        format!("@{user} bets {stake} on {}", self.players[on])
    }

    /// The player with this name, or the only one whose name starts with it.
    fn player(&self, text: &str) -> Option<usize> {
        let text = text.to_lowercase();
        if text.is_empty() {
            return None;
        }
        let names = self.players.each_ref().map(|n| n.to_lowercase());
        if let Some(p) = names.iter().position(|n| *n == text) {
            return Some(p);
        }
        match names.map(|n| n.starts_with(&text)) {
            [true, false] => Some(0),
            [false, true] => Some(1),
            _ => None,
        }
    }

    /// Pays the bets out. Without a winner nobody wins or loses. Returns what to post, unless
    /// nobody bet.
    pub fn settle(&mut self, winner: Option<&str>) -> Option<String> {
        self.open = false;
        let bets = std::mem::take(&mut self.bets);
        if bets.is_empty() {
            return None;
        }
        let Some(winner) = winner.and_then(|w| self.players.iter().position(|p| p == w)) else {
            return Some("No winner: everyone keeps their points".to_string());
        };
        let mut won = Vec::new();
        let mut lost = 0;
        for (user, bet) in bets {
            let points = self.points_of(&user);
            if bet.on == winner {
                self.points.insert(user.clone(), points.saturating_add(bet.stake));
                won.push((user, bet.stake));
            } else {
                self.points.insert(user, (points - bet.stake).max(MIN_POINTS));
                lost += 1;
            }
        }
        if let Err(err) = self.save() {
            eprintln!("cannot save {}: {err}", self.file.display());
        }
        won.sort_by_key(|(_, stake)| -stake);
        let mut parts: Vec<String> =
            won.iter().take(LISTED).map(|(user, stake)| format!("{user} +{stake}")).collect();
        if won.len() > LISTED {
            parts.push(format!("{} more won", won.len() - LISTED));
        }
        if lost > 0 {
            parts.push(format!("{lost} lost"));
        }
        Some(format!("Bets: {}", parts.join(", ")))
    }

    /// Through a second file, so that a crash while writing leaves the old one whole.
    fn save(&self) -> std::io::Result<()> {
        let new = self.file.with_extension("new");
        let text = toml::to_string(&self.points).map_err(std::io::Error::other)?;
        std::fs::write(&new, text)?;
        std::fs::rename(&new, &self.file)
    }

    pub fn points_of(&self, user: &str) -> i64 {
        self.points.get(user).copied().unwrap_or(START_POINTS)
    }

    pub fn top(&self) -> String {
        if self.points.is_empty() {
            return "Nobody has won or lost a bet yet".to_string();
        }
        let mut all: Vec<_> = self.points.iter().collect();
        all.sort_by_key(|&(_, points)| -points);
        let lines: Vec<String> = all
            .iter()
            .take(LISTED)
            .enumerate()
            .map(|(i, (user, points))| format!("{}. {user} {points}", i + 1))
            .collect();
        format!("Best bettors: {}", lines.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bets(test: &str) -> Bets {
        let file = std::env::temp_dir().join(format!("basil-{}-{test}.toml", std::process::id()));
        std::fs::remove_file(&file).ok();
        Bets::load(file).unwrap()
    }

    fn open(bets: &mut Bets, a: &str, b: &str) -> bool {
        bets.open(&[a.to_string(), b.to_string()])
    }

    #[test]
    fn a_right_bet_wins_its_stake_and_points_survive_a_restart() {
        let mut b = bets("payout");
        assert!(open(&mut b, "PurpleWave", "Hao Pan"));
        assert_eq!(b.bet("ann", "purplewave"), "@ann bets 100 on PurpleWave");
        assert_eq!(b.bet("bob", "hao pan 950"), "@bob bets 950 on Hao Pan");
        assert_eq!(b.bet("cy", "Purp 10"), "@cy bets 10 on PurpleWave");
        // The later bet counts.
        assert_eq!(b.bet("ann", "p 300"), "@ann bets 300 on PurpleWave");
        assert_eq!(b.close().unwrap(), "Bets are closed: 2 on PurpleWave, 1 on Hao Pan");
        assert_eq!(b.bet("dan", "p"), "@dan bets are closed");
        assert_eq!(b.settle(Some("PurpleWave")).unwrap(), "Bets: ann +300, cy +10, 1 lost");
        assert_eq!(b.settle(Some("PurpleWave")), None);

        let b = Bets::load(b.file.clone()).unwrap();
        assert_eq!(b.points_of("ann"), 1300);
        assert_eq!(b.points_of("bob"), MIN_POINTS);
        assert_eq!(b.points_of("dan"), START_POINTS);
        assert_eq!(b.top(), "Best bettors: 1. ann 1300, 2. cy 1010, 3. bob 100");
        std::fs::remove_file(&b.file).unwrap();
    }

    #[test]
    fn without_a_winner_nobody_loses() {
        let mut b = bets("refund");
        open(&mut b, "A", "B");
        b.bet("ann", "A 500");
        assert_eq!(b.settle(None).unwrap(), "No winner: everyone keeps their points");
        assert_eq!(b.points_of("ann"), START_POINTS);
        assert!(!b.file.exists());
    }

    #[test]
    fn wrong_bets_are_refused() {
        let mut b = bets("refused");
        assert!(!open(&mut b, "Same", "same"));
        assert!(!b.bet("ann", "same").contains("bets 100"));
        assert!(open(&mut b, "Bot 1", "Bot 2"));
        assert_eq!(b.bet("ann", "bot 2"), "@ann bets 100 on Bot 2");
        for text in ["", "bot", "bot 3", "bot 2 many", "5"] {
            assert!(b.bet("ann", text).contains("write !bet"), "{text}");
        }
        for text in ["bot 2 0", "bot 2 -5", "bot 2 1001"] {
            assert_eq!(b.bet("ann", text), "@ann you can bet 1 to 1000 points");
        }
    }

    #[test]
    fn a_damaged_file_is_not_overwritten() {
        let file = bets("damaged").file;
        std::fs::write(&file, "ann = 12\nbob").unwrap();
        assert!(Bets::load(file.clone()).is_err());
        std::fs::remove_file(&file).unwrap();
    }
}
