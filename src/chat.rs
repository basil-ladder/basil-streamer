//! Posts to the stream's Twitch chat and reads it. The connection lives on its own thread, so a slow or broken
//! chat never holds up the stream.
use rustls::pki_types::ServerName;
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

const HOST: &str = "irc.chat.twitch.tv";
const PORT: u16 = 6697;
const RETRY: Duration = Duration::from_secs(30);
/// A rejected token stays rejected; retrying often only fills the log.
const RETRY_AFTER_LOGIN_FAILED: Duration = Duration::from_secs(600);

/// Twitch mutes an account that posts more than 20 messages in 30 s.
const POST_INTERVAL: Duration = Duration::from_millis(1600);
/// More waiting messages than this are dropped: they would be posted too late to make sense.
const MAX_WAITING: usize = 10;

/// What a viewer wrote.
#[derive(Debug, PartialEq)]
pub struct Message {
    /// The login name, in lower case.
    pub user: String,
    pub text: String,
}

pub struct Chat {
    messages: SyncSender<String>,
    received: Receiver<Message>,
}

impl Chat {
    /// `token` is an OAuth token of the `nick` account, with or without the "oauth:" prefix.
    pub fn start(channel: String, nick: String, token: String) -> Chat {
        let (messages, to_post) = mpsc::sync_channel(MAX_WAITING);
        let (viewers, received) = mpsc::channel();
        std::thread::spawn(move || run(&channel, &nick, &token, &to_post, &viewers));
        Chat { messages, received }
    }

    pub fn say(&self, text: impl Into<String>) {
        self.messages.try_send(text.into()).ok();
    }

    /// The next message from a viewer, if there is one.
    pub fn receive(&self) -> Option<Message> {
        self.received.try_recv().ok()
    }
}

enum Ended {
    LoginFailed,
    Io(io::Error),
}

impl From<io::Error> for Ended {
    fn from(e: io::Error) -> Ended {
        Ended::Io(e)
    }
}

fn run(
    channel: &str,
    nick: &str,
    token: &str,
    messages: &Receiver<String>,
    viewers: &Sender<Message>,
) {
    loop {
        let wait = match session(channel, nick, token, messages, viewers) {
            Ok(()) => return,
            Err(Ended::LoginFailed) => {
                eprintln!("chat: Twitch rejected the login of '{nick}'");
                RETRY_AFTER_LOGIN_FAILED
            }
            Err(Ended::Io(err)) => {
                eprintln!("chat: {err}");
                RETRY
            }
        };
        std::thread::sleep(wait);
        // Messages from while the bot was away are about games that may be over by now.
        loop {
            match messages.try_recv() {
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
    }
}

/// One connection, until it fails. Returns Ok when the stream has dropped its [`Chat`].
fn session(
    channel: &str,
    nick: &str,
    token: &str,
    messages: &Receiver<String>,
    viewers: &Sender<Message>,
) -> Result<(), Ended> {
    let tcp = TcpStream::connect((HOST, PORT))?;
    // The read timeout is how often queued messages are sent.
    tcp.set_read_timeout(Some(Duration::from_millis(200)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let conn = rustls::ClientConnection::new(Arc::new(config), ServerName::try_from(HOST).unwrap())
        .map_err(io::Error::other)?;
    let mut tls = rustls::StreamOwned::new(conn, tcp);

    let token = token.strip_prefix("oauth:").unwrap_or(token);
    write!(tls, "PASS oauth:{token}\r\nNICK {nick}\r\n")?;
    tls.flush()?;
    let mut joined = false;
    let mut last_post: Option<Instant> = None;
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match tls.read(&mut chunk) {
            Ok(0) => return Err(io::Error::new(ErrorKind::UnexpectedEof, "server closed").into()),
            Ok(n) => received.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => return Err(e.into()),
        }
        while let Some(end) = received.iter().position(|&b| b == b'\n') {
            let bytes: Vec<u8> = received.drain(..=end).collect();
            let line = String::from_utf8_lossy(&bytes);
            match parse(line.trim_end()) {
                Line::Ping(arg) => write!(tls, "PONG {arg}\r\n")?,
                Line::Welcome => {
                    write!(tls, "JOIN #{channel}\r\n")?;
                    joined = true;
                    println!("chat: connected to #{channel} as {nick}");
                }
                Line::LoginFailed => return Err(Ended::LoginFailed),
                Line::Reconnect => return Err(io::Error::other("Twitch asked to reconnect").into()),
                Line::Message(message) => {
                    viewers.send(message).ok();
                }
                Line::Other => {}
            }
        }
        if joined && last_post.is_none_or(|t| t.elapsed() >= POST_INTERVAL) {
            match messages.try_recv() {
                Ok(text) => {
                    let text = text.replace(['\r', '\n'], " ");
                    write!(tls, "PRIVMSG #{channel} :{text}\r\n")?;
                    last_post = Some(Instant::now());
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        tls.flush()?;
    }
}

#[derive(Debug, PartialEq)]
enum Line {
    Ping(String),
    Welcome,
    LoginFailed,
    Reconnect,
    Message(Message),
    Other,
}

fn parse(line: &str) -> Line {
    if let Some(arg) = line.strip_prefix("PING ") {
        return Line::Ping(arg.to_string());
    }
    // Server lines are ":source COMMAND arguments".
    let command = line.split(' ').nth(1);
    match command {
        Some("PRIVMSG") => message(line).map_or(Line::Other, Line::Message),
        Some("001") => Line::Welcome,
        Some("RECONNECT") => Line::Reconnect,
        Some("NOTICE")
            if line.contains("authentication failed") || line.contains("Improperly formatted auth") =>
        {
            Line::LoginFailed
        }
        _ => Line::Other,
    }
}

/// ":user!user@user.tmi.twitch.tv PRIVMSG #channel :text".
fn message(line: &str) -> Option<Message> {
    let (user, rest) = line.strip_prefix(':')?.split_once('!')?;
    let (_, text) = rest.split_once(" :")?;
    // Twitch clients add this invisible character to a message that repeats the one before.
    let text = text.replace('\u{e0000}', "");
    Some(Message {
        user: user.to_string(),
        text: text.trim().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_lines() {
        assert_eq!(parse("PING :tmi.twitch.tv"), Line::Ping(":tmi.twitch.tv".into()));
        assert_eq!(parse(":tmi.twitch.tv 001 bot :Welcome, GLHF!"), Line::Welcome);
        assert_eq!(
            parse(":tmi.twitch.tv NOTICE * :Login authentication failed"),
            Line::LoginFailed
        );
        assert_eq!(parse(":tmi.twitch.tv RECONNECT"), Line::Reconnect);
    }

    #[test]
    fn viewer_messages() {
        let message = |text: &str| {
            Line::Message(Message {
                user: "a".into(),
                text: text.into(),
            })
        };
        assert_eq!(parse(":a!a@a.tmi.twitch.tv PRIVMSG #c :PING me"), message("PING me"));
        assert_eq!(parse(":a!a@a.tmi.twitch.tv PRIVMSG #c :look :) !x"), message("look :) !x"));
        assert_eq!(parse(":a!a@a.tmi.twitch.tv PRIVMSG #c :!replay \u{e0000}"), message("!replay"));
    }
}
