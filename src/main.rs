//! Streams the replays of a folder, one after another, with a title card between games.
use basil_stream_master::chat::Chat;
use basil_stream_master::game::{Frame, Game, PCM_FRAME_BYTES, VIDEO_FPS};
use basil_stream_master::overlay::{self, Extras};
use basil_stream_master::picture::{HEIGHT, WIDTH, YuvTable};
use basil_stream_master::queue::{self, Entry, Queue};
use basil_stream_master::stream::Stream;
use serde::Deserialize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Appended to `output`, so that the key stays out of the config file.
const STREAM_KEY_VARIABLE: &str = "BASIL_STREAM_KEY";
/// OAuth token of the chat bot's account.
const CHAT_TOKEN_VARIABLE: &str = "BASIL_CHAT_TOKEN";

#[derive(Deserialize)]
#[serde(default)]
struct Config {
    /// Folder with StarDat.mpq, BrooDat.mpq and patch_rt.mpq.
    data_dir: PathBuf,
    replay_dir: PathBuf,
    /// Download links are this followed by the replay's file name; empty for no links.
    replay_base_url: String,
    /// Where ffmpeg sends the stream, as FLV, for example "rtmp://live-fra02.twitch.tv/app/".
    output: String,
    x264_preset: String,
    video_kbits: u32,
    max_game_minutes: u64,
    title_seconds: u64,
    /// False renders as fast as possible, for tests with a file as `output`.
    realtime: bool,
    chat: ChatConfig,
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
            output: String::new(),
            x264_preset: "ultrafast".into(),
            video_kbits: 2500,
            max_game_minutes: 35,
            title_seconds: 8,
            realtime: true,
            chat: ChatConfig::default(),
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

fn output_args(config: &Config) -> Result<Vec<String>, String> {
    if config.output.is_empty() {
        return Err("config.toml: `output` is empty".into());
    }
    let key = std::env::var(STREAM_KEY_VARIABLE).unwrap_or_default();
    let kbits = config.video_kbits;
    Ok([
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
        "-f",
        "flv",
        &format!("{}{key}", config.output),
    ]
    .map(String::from)
    .to_vec())
}

fn main() -> Result<(), String> {
    println!("BASIL replay stream {VERSION}");
    let config = load_config()?;
    let mut stream = Stream::new(output_args(&config)?, config.realtime, true);
    let chat = start_chat(&config.chat);
    let ctx = overlay::context();
    let black = Arc::new(YuvTable::new(&[0; 1024]));
    let mut queue = Queue::new(&config.replay_dir);
    let mut waiting = false;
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
            title(&mut stream, &ctx, &black, &["Waiting for replays".into()], &[], 5);
            continue;
        };
        waiting = false;
        let upcoming: Vec<String> = queue.upcoming.iter().map(Entry::title).collect();
        let lines = ["Next game".to_string(), entry.title()];
        title(&mut stream, &ctx, &black, &lines, &upcoming, config.title_seconds);
        println!("Playing {}: {}", entry.path.display(), entry.title());
        play(&mut stream, &ctx, &config, chat.as_ref(), &entry, upcoming);
        queue::remove(&entry.path);
    }
}

/// Shows `lines` on black, with silence, for `seconds`.
fn title(
    stream: &mut Stream,
    ctx: &egui::Context,
    black: &Arc<YuvTable>,
    lines: &[String],
    upcoming: &[String],
    seconds: u64,
) {
    for _ in 0..seconds * VIDEO_FPS as u64 {
        stream.send(Frame {
            indexed: vec![0; WIDTH * HEIGHT],
            yuv: black.clone(),
            overlay: overlay::title_card(ctx, lines, upcoming),
            pcm: vec![0; PCM_FRAME_BYTES],
        });
    }
}

/// Streams one game. A replay the simulation cannot play ends the game instead of the stream.
fn play(
    stream: &mut Stream,
    ctx: &egui::Context,
    config: &Config,
    chat: Option<&Chat>,
    entry: &Entry,
    upcoming: Vec<String>,
) {
    let bytes = match std::fs::read(&entry.path) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("cannot read {}: {err}", entry.path.display());
            return;
        }
    };
    let mut game = match catch_unwind(AssertUnwindSafe(|| Game::load(&config.data_dir, &bytes, ctx))) {
        Ok(Ok(game)) => game,
        Ok(Err(err)) => {
            eprintln!("cannot play {}: {err}", entry.path.display());
            return;
        }
        Err(_) => {
            eprintln!("loading {} crashed", entry.path.display());
            return;
        }
    };
    let extras = Extras {
        next_games: upcoming,
        link: queue::link(&config.replay_base_url, entry),
    };
    if let Some(chat) = chat {
        chat.say(format!("Now watching {}", entry.title()));
        if let Some(link) = &extras.link {
            chat.say(format!("Replay: {link}"));
        }
    }
    let limit = config.max_game_minutes * 60 * VIDEO_FPS as u64;
    for _ in 0..limit {
        if game.is_done() {
            return;
        }
        match catch_unwind(AssertUnwindSafe(|| game.next_frame(&extras))) {
            Ok(frame) => {
                stream.send(frame);
            }
            Err(_) => {
                eprintln!("{} crashed during play", entry.path.display());
                return;
            }
        }
    }
    println!("{} hit the time limit", entry.path.display());
}
