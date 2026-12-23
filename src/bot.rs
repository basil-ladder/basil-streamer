//! The chat bot: posts about the games, takes bets and answers the viewers' commands.
use crate::bets::Bets;
use crate::chat::{Chat, Message};
use std::time::{Duration, Instant};

/// Bets close at this game time. On 190 bot games, viewers have about a minute until then, and
/// 12 % of the games are over or decided; at 5 minutes it would be 22 %.
pub const BETS_CLOSE_MINUTES: i32 = 4;
/// The same answer is not posted again within this time; it is still on the viewers' screens.
const REPEAT: Duration = Duration::from_secs(30);
const LIST_COMMANDS_EVERY: Duration = Duration::from_secs(5 * 60);
const COMMANDS: &str = "Commands: !bet <bot> [points] to bet on the winner, \
    !points for your points, !top for the best bettors";

pub struct Bot {
    /// None while the bot is off.
    chat: Option<Chat>,
    /// None while betting is off.
    bets: Option<Bets>,
    last_answer: Option<(String, Instant)>,
    commands_listed: Option<Instant>,
}

impl Bot {
    pub fn new(chat: Option<Chat>, bets: Option<Bets>) -> Bot {
        Bot {
            chat,
            bets,
            last_answer: None,
            commands_listed: None,
        }
    }

    pub fn game_started(&mut self, title: &str, players: &[String]) {
        let mut text = format!("Now watching {title}");
        if let (Some(bets), [a, b]) = (&mut self.bets, players)
            && bets.open(players)
        {
            text += &format!(
                ". Who wins? !bet {a} or !bet {b}, until {BETS_CLOSE_MINUTES}:00 on the game clock"
            );
        }
        self.say(text);
    }

    pub fn close_bets(&mut self) {
        if let Some(text) = self.bets.as_mut().and_then(Bets::close) {
            self.say(text);
        }
    }

    pub fn game_over(&mut self, winner: Option<&str>, link: Option<&str>) {
        if let Some(name) = winner {
            self.say(format!("{name} won"));
        }
        if let Some(text) = self.bets.as_mut().and_then(|b| b.settle(winner)) {
            self.say(text);
        }
        if let Some(link) = link {
            self.say(format!("Replay: {link}"));
        }
    }

    /// Answers what viewers wrote since the last call, and lists the commands every few minutes.
    /// Call it for every video frame.
    pub fn update(&mut self) {
        let due = self.commands_listed.is_none_or(|t| t.elapsed() >= LIST_COMMANDS_EVERY);
        if due && self.bets.is_some() {
            self.say(COMMANDS.to_string());
            self.commands_listed = Some(Instant::now());
        }
        while let Some(message) = self.chat.as_ref().and_then(Chat::receive) {
            let Some(answer) = self.answer(&message) else {
                continue;
            };
            let repeated = self
                .last_answer
                .as_ref()
                .is_some_and(|(last, at)| *last == answer && at.elapsed() < REPEAT);
            if !repeated {
                self.say(answer.clone());
                self.last_answer = Some((answer, Instant::now()));
            }
        }
    }

    fn answer(&mut self, message: &Message) -> Option<String> {
        let bets = self.bets.as_mut()?;
        let user = &message.user;
        let (command, args) = message.text.split_once(' ').unwrap_or((&message.text, ""));
        match command.to_lowercase().as_str() {
            "!bet" => Some(bets.bet(user, args)),
            "!points" => Some(format!("@{user} you have {} points", bets.points_of(user))),
            "!top" => Some(bets.top()),
            _ => None,
        }
    }

    fn say(&self, text: String) {
        if let Some(chat) = &self.chat {
            chat.say(text);
        }
    }
}
