//! Posts to the stream's Twitch chat. The connection lives on its own thread, so a slow or broken
//! chat never holds up the stream.
use rustls::pki_types::ServerName;
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;

const HOST: &str = "irc.chat.twitch.tv";
const PORT: u16 = 6697;
const RETRY: Duration = Duration::from_secs(30);
/// A rejected token stays rejected; retrying often only fills the log.
const RETRY_AFTER_LOGIN_FAILED: Duration = Duration::from_secs(600);

pub struct Chat {
    messages: Sender<String>,
}

impl Chat {
    /// `token` is an OAuth token of the `nick` account, with or without the "oauth:" prefix.
    pub fn start(channel: String, nick: String, token: String) -> Chat {
        let (messages, received) = mpsc::channel();
        std::thread::spawn(move || run(&channel, &nick, &token, &received));
        Chat { messages }
    }

    pub fn say(&self, text: impl Into<String>) {
        self.messages.send(text.into()).ok();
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

fn run(channel: &str, nick: &str, token: &str, messages: &Receiver<String>) {
    loop {
        let wait = match session(channel, nick, token, messages) {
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
                Line::Other => {}
            }
        }
        while joined {
            match messages.try_recv() {
                Ok(text) => {
                    let text = text.replace(['\r', '\n'], " ");
                    write!(tls, "PRIVMSG #{channel} :{text}\r\n")?;
                }
                Err(TryRecvError::Empty) => break,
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
    Other,
}

fn parse(line: &str) -> Line {
    if let Some(arg) = line.strip_prefix("PING ") {
        return Line::Ping(arg.to_string());
    }
    // Server lines are ":source COMMAND arguments".
    let command = line.split(' ').nth(1);
    match command {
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
        assert_eq!(parse(":a!a@a.tmi.twitch.tv PRIVMSG #c :PING me"), Line::Other);
    }
}
