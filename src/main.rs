//! Streams the replays of a folder, one after another, with a title card between games.
use basil_stream_master::announcer::{self, Announcer};
use basil_stream_master::bets::Bets;
use basil_stream_master::bot::{self, Bot};
use basil_stream_master::chat::Chat;
use basil_stream_master::game::{Frame, Game, PCM_FRAME_BYTES, SAMPLES_PER_FRAME, VIDEO_FPS};
use basil_stream_master::music::{self, Music};
use basil_stream_master::overlay::{self, Ending, Extras};
use basil_stream_master::picture::{HEIGHT, WIDTH, YuvTable};
use basil_stream_master::queue::{self, Entry, Queue};
use basil_stream_master::relay::Destination;
use basil_stream_master::stream::Stream;
use serde::Deserialize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// How long the result shows after a game.
const RESULT_SECONDS: u64 = 6;
/// Lets the result screen settle before the announcer speaks.
const ANNOUNCER_DELAY_FRAMES: usize = VIDEO_FPS as usize / 2;
/// Lets the title card be read before the announcer speaks.
const MATCHUP_DELAY_FRAMES: usize = VIDEO_FPS as usize;
/// OAuth token of the chat bot's account.
const CHAT_TOKEN_VARIABLE: &str = "BASIL_CHAT_TOKEN";
/// The viewers' points, by login name.
const POINTS_FILE: &str = "points.toml";

#[derive(Deserialize)]
#[serde(default)]
struct Config {
    /// Folder with StarDat.mpq, BrooDat.mpq and patch_rt.mpq.
    data_dir: PathBuf,
    replay_dir: PathBuf,
    /// Download links are this followed by the replay's file name; empty for no links.
    replay_base_url: String,
    /// Where the stream goes; each destination has its own sender.
    outputs: Vec<OutputConfig>,
    /// Replaced by `outputs`; only read to say so.
    output: Option<String>,
    x264_preset: String,
    video_kbits: u32,
    max_game_minutes: u64,
    title_seconds: u64,
    /// False renders as fast as possible, for tests with a file as the output.
    realtime: bool,
    chat: ChatConfig,
    announcer: announcer::Settings,
    music: music::Settings,
}

#[derive(Deserialize)]
struct OutputConfig {
    /// Sent as FLV, for example "rtmp://live-fra02.twitch.tv/app/"; a file name works for tests.
    url: String,
    /// Environment variable whose value is appended to `url`: the stream key, which so stays out
    /// of the config file. Empty for none.
    #[serde(default)]
    key_variable: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ChatConfig {
    /// Empty turns the chat bot off.
    channel: String,
    /// The bot's account; empty for the channel's own account.
    bot_name: String,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            data_dir: "starcraft".into(),
            replay_dir: "replay_queue".into(),
            replay_base_url: String::new(),
            outputs: Vec::new(),
            output: None,
            x264_preset: "veryfast".into(),
            video_kbits: 2500,
            max_game_minutes: 35,
            title_seconds: 8,
            realtime: true,
            chat: ChatConfig::default(),
            announcer: announcer::Settings::default(),
            music: music::Settings::default(),
        }
    }
}

fn load_config() -> Result<Config, String> {
    let text = std::fs::read_to_string("config.toml")
        .map_err(|e| format!("config.toml required: {e}"))?;
    toml::from_str(&text).map_err(|e| format!("config.toml could not be parsed: {e}"))
}

fn start_chat(config: &ChatConfig) -> Option<Chat> {
    if config.channel.is_empty() {
        println!("Chat bot off: no channel in config.toml");
        return None;
    }
    let Ok(token) = std::env::var(CHAT_TOKEN_VARIABLE) else {
        println!("Chat bot off: {CHAT_TOKEN_VARIABLE} is not set");
        return None;
    };
    let nick = if config.bot_name.is_empty() {
        &config.channel
    } else {
        &config.bot_name
    };
    Some(Chat::start(
        config.channel.to_lowercase(),
        nick.to_lowercase(),
        token,
    ))
}

fn start_bot(config: &ChatConfig) -> Bot {
    let bets = Bets::load(POINTS_FILE.into())
        .inspect_err(|err| eprintln!("Betting off: cannot read {err}"));
    Bot::new(start_chat(config), bets.ok())
}

fn start_announcer(config: &mut Config) -> Option<Announcer> {
    if config.announcer.model.as_os_str().is_empty() {
        println!("Announcer off: no model in config.toml");
        return None;
    }
    Some(Announcer::new(std::mem::take(&mut config.announcer)))
}

fn destinations(config: &Config) -> Result<Vec<Destination>, String> {
    if config.output.is_some() {
        return Err("config.toml: `output` is replaced by a list of [[outputs]], each with \
             `url` and `key_variable`; see config.toml in the repository"
            .into());
    }
    if config.outputs.is_empty() {
        return Err("config.toml: no [[outputs]]".into());
    }
    config
        .outputs
        .iter()
        .map(|o| {
            let key = if o.key_variable.is_empty() {
                String::new()
            } else {
                std::env::var(&o.key_variable)
                    .map_err(|_| format!("{} is not set: the key for {}", o.key_variable, o.url))?
            };
            Ok(Destination {
                name: o.url.clone(),
                url: format!("{}{key}", o.url),
            })
        })
        .collect()
}

/// How the encoding ffmpeg encodes; the senders only copy.
fn encoder_args(config: &Config) -> Vec<String> {
    let kbits = config.video_kbits;
    [
        "-c:v",
        "libx264",
        "-preset",
        &config.x264_preset,
        "-b:v",
        &format!("{kbits}k"),
        "-maxrate",
        &format!("{kbits}k"),
        "-bufsize",
        &format!("{}k", 2 * kbits),
        // A keyframe every 2 seconds, as Twitch asks for.
        "-g",
        &(2 * VIDEO_FPS).to_string(),
        "-c:a",
        "aac",
        "-b:a",
        "128k",
    ]
    .map(String::from)
    .to_vec()
}

fn main() -> Result<(), String> {
    println!("BASIL replay stream {VERSION}");
    let mut config = load_config()?;
    let destinations = destinations(&config)?;
    for d in &destinations {
        println!("Streaming to {}", d.name);
    }
    let mut stream = Stream::new(encoder_args(&config), destinations, config.realtime, true);
    let mut bot = start_bot(&config.chat);
    let announcer = start_announcer(&mut config);
    let ctx = overlay::context();
    let mut queue = Queue::new(&config.replay_dir);
    let mut waiting = false;
    // "Last game: X won", for the title cards until the next game ends.
    let mut last_result: Option<String> = None;
    loop {
        queue.refill();
        let Some(entry) = queue.next() else {
            if !waiting {
                println!(
                    "No replays in '{}'. Replays placed there are streamed and then deleted.",
                    config.replay_dir.display()
                );
                waiting = true;
            }
            let lines: Vec<String> = ["Waiting for replays".to_string()]
                .into_iter()
                .chain(last_result.iter().map(|r| format!("Last game: {r}")))
                .collect();
            title(&mut stream, &ctx, &mut bot, &lines, &[], 5, None);
            continue;
        };
        waiting = false;
        let upcoming: Vec<String> = queue.upcoming.iter().map(Entry::title).collect();
        let mut lines = vec!["Next game".to_string(), entry.title()];
        if let Some(result) = &last_result {
            lines.extend([String::new(), format!("Last game: {result}")]);
        }
        let names = entry.names();
        // Usually made during the previous game already.
        if let Some(a) = &announcer {
            a.prepare_matchup(names.clone());
        }
        let matchup = announcer.as_ref().map(|a| (a, &names[..]));
        title(&mut stream, &ctx, &mut bot, &lines, &upcoming, config.title_seconds, matchup);
        if let (Some(a), Some(next)) = (&announcer, queue.upcoming.first()) {
            a.prepare_matchup(next.names());
        }
        println!("Playing {}: {}", entry.path.display(), entry.title());
        last_result = play(&mut stream, &ctx, &config, &mut bot, announcer.as_ref(), &entry, upcoming)
            .map(|winner| format!("{winner} won"));
        queue::remove(&entry.path);
    }
}

/// Shows `lines` on black for `seconds`, with the announcer saying the matchup if its clip is
/// ready in time.
fn title(
    stream: &mut Stream,
    ctx: &egui::Context,
    bot: &mut Bot,
    lines: &[String],
    upcoming: &[String],
    seconds: u64,
    matchup: Option<(&Announcer, &[String])>,
) {
    let black = Arc::new(YuvTable::new(&[0; 1024]));
    let frames = seconds as usize * VIDEO_FPS as usize;
    // The clip and the frame it started at.
    let mut voice: Option<(Arc<[i16]>, usize)> = None;
    for i in 0..frames {
        bot.answer_viewers();
        if voice.is_none() && i >= MATCHUP_DELAY_FRAMES {
            let clip = matchup.and_then(|(a, names)| a.matchup(names));
            voice = clip
                .filter(|clip| clip.len() <= (frames - i) * SAMPLES_PER_FRAME)
                .map(|clip| (clip, i));
        }
        let mut pcm = vec![0; PCM_FRAME_BYTES];
        if let Some((clip, start)) = &voice {
            announcer::mix(&mut pcm, clip, (i - start) * SAMPLES_PER_FRAME);
        }
        stream.send(Frame {
            indexed: vec![0; WIDTH * HEIGHT],
            yuv: black.clone(),
            overlay: overlay::title_card(ctx, lines, upcoming),
            pcm,
        });
    }
    if let (Some((_, names)), None) = (matchup, &voice) {
        eprintln!("Announcer: the matchup {} was not ready in time", names.join(" vs "));
    }
}

/// Streams one game, then its result, and returns the winner's name if the replay shows one.
/// A replay the simulation cannot play ends the game instead of the stream.
fn play(
    stream: &mut Stream,
    ctx: &egui::Context,
    config: &Config,
    bot: &mut Bot,
    announcer: Option<&Announcer>,
    entry: &Entry,
    upcoming: Vec<String>,
) -> Option<String> {
    let bytes = match std::fs::read(&entry.path) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("cannot read {}: {err}", entry.path.display());
            return None;
        }
    };
    let mut game = match catch_unwind(AssertUnwindSafe(|| Game::load(&config.data_dir, &bytes, ctx))) {
        Ok(Ok(game)) => game,
        Ok(Err(err)) => {
            eprintln!("cannot play {}: {err}", entry.path.display());
            return None;
        }
        Err(_) => {
            eprintln!("loading {} crashed", entry.path.display());
            return None;
        }
    };
    if let Some(announcer) = announcer {
        announcer.prepare(game.player_names());
    }
    let mut extras = Extras {
        next_games: upcoming,
        link: None,
        ending: None,
    };
    bot.game_started(&entry.title(), &game.player_names());
    let races: Vec<&str> = entry.players.iter().filter_map(|(_, race)| *race).collect();
    let music = Music::start(&config.music, &races);
    let limit = config.max_game_minutes * 60 * VIDEO_FPS as u64;
    let mut frames = 0;
    while !game.is_done() {
        if frames == limit {
            break;
        }
        frames += 1;
        bot.answer_viewers();
        if game.minutes() >= bot::BETS_CLOSE_MINUTES {
            bot.close_bets();
        }
        match catch_unwind(AssertUnwindSafe(|| game.next_frame(&extras))) {
            Ok(mut frame) => {
                if let Some(music) = &music {
                    music.mix(&mut frame.pcm, 1.0);
                }
                stream.send(frame);
            }
            Err(_) => {
                eprintln!("{} crashed during play", entry.path.display());
                bot.game_over(None, queue::link(&config.replay_base_url, entry).as_deref());
                return None;
            }
        }
    }

    let ending = if !game.is_done() {
        println!("{} hit the time limit", entry.path.display());
        Ending::TimeLimit
    } else {
        match catch_unwind(AssertUnwindSafe(|| game.winner())) {
            Ok(Some(p)) => Ending::Winner(p),
            _ => Ending::GameOver,
        }
    };
    let winner = match ending {
        Ending::Winner(p) => Some(game.player_name(p).to_string()),
        _ => None,
    };
    match &winner {
        Some(name) => println!("Result: {name} won"),
        None => println!("Result: no winner shown"),
    }
    // Not before the end: the replay gives the result away.
    extras.link = queue::link(&config.replay_base_url, entry);
    bot.game_over(winner.as_deref(), extras.link.as_deref());
    let voice = announcer.zip(winner.as_ref()).and_then(|(a, name)| {
        let clip = a.clip(name);
        if clip.is_none() {
            eprintln!("Announcer: the clip for {name} is not ready");
        }
        clip
    });
    extras.ending = Some(ending);
    for i in 0..(RESULT_SECONDS * VIDEO_FPS as u64) as usize {
        bot.answer_viewers();
        match catch_unwind(AssertUnwindSafe(|| game.still_frame(&extras))) {
            Ok(mut frame) => {
                // Faded out by the time the announcer speaks.
                if let (Some(music), true) = (&music, i < ANNOUNCER_DELAY_FRAMES) {
                    music.mix(&mut frame.pcm, 1.0 - i as f32 / ANNOUNCER_DELAY_FRAMES as f32);
                }
                if let (Some(clip), Some(n)) = (&voice, i.checked_sub(ANNOUNCER_DELAY_FRAMES)) {
                    announcer::mix(&mut frame.pcm, clip, n * SAMPLES_PER_FRAME);
                }
                stream.send(frame);
            }
            Err(_) => break,
        }
    }
    winner
}
