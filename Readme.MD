# BASIL replay stream

Streams the replays of a folder to Twitch, one after another. The game, its sound, the camera and
the overlay are rendered by this program with [bwroom](https://github.com/Bytekeeper/bwroom);
ffmpeg only encodes and sends. No game, X server or browser is needed, and no GPU.

Each replay gets a title card, then the game with a camera that follows the action, and a result
screen at the end. An announcer says the matchup on the title card and the winner on the result
screen. Played replays are deleted. A chat bot posts the game, and after it the winner and
the replay link, and takes viewers' bets of play points on the winner.

## Requirements

- ffmpeg with libx264 and AAC, on the `PATH`.
- The StarCraft 1.16.1 data files, named exactly `StarDat.mpq`, `BrooDat.mpq` and `patch_rt.mpq`
  (the names are case-sensitive).
- For the announcer (optional): [Piper](https://github.com/OHF-Voice/piper1-gpl) and an ffmpeg
  with the `rubberband` filter (`ffmpeg -filters | grep rubberband`; Ubuntu's has it).
- About 0.9 of a CPU core and 750 MB of memory with x264 `veryfast` at 720p30, and about
  2.7 Mbit/s of upload per destination.

## Build

Each push to `main` builds a static binary on GitHub; download it from the run's artifacts. A
static binary runs on any x86-64 Linux, whatever its C library. To build it yourself (bwroom is
fetched from GitHub, at the commit given in `Cargo.toml`):

```
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
```

The result is the single file `target/x86_64-unknown-linux-musl/release/basil-stream-master`.
Building needs `musl-gcc` (package `musl-tools` on Ubuntu).

## Configuration

`config.toml` is read from the working directory; see the comments in it. The secrets are not
kept there but in environment variables:

| Variable | What |
|---|---|
| `BASIL_STREAM_KEY` | Twitch's primary stream key, as named by `key_variable` in `config.toml`. |
| `BASIL_YOUTUBE_KEY` | YouTube's stream key, if YouTube is one of the `[[outputs]]`. |
| `BASIL_CHAT_TOKEN` | OAuth token of the chat bot's account, with `chat:read` and `chat:edit`. Without it the bot is off. |

The stream is encoded once and goes to every `[[outputs]]` entry (Twitch, YouTube, ...) through a
sender of its own: if one destination fails, its sender is started again every 5 s and the
others carry on. A key variable that is not set stops the program at start.

Replays go into `replay_dir` (default `replay_queue`). A `.rep` file keeps its name for the
download link; any other file is taken to be named with the base64 of the original name.

## Chat commands

| Command | What |
|---|---|
| `!bet <bot> [points]` | Bets on the winner, 100 points if no number is given. The start of the name is enough. A second bet replaces the first. |
| `!points` | Posts the viewer's points. |
| `!top` | Posts the five viewers with the most points. |

The bot lists the commands every 5 minutes. Bets close at 4:00 on the game clock. Everyone starts with 1000 points; a right bet wins its
stake, a wrong one loses it, but nobody drops below 100. A game without a winner costs nothing.
The points are kept in `points.toml` in the working directory; if that file is damaged, betting
is off until it is repaired or deleted.

## Announcer

At the start of each game, the program makes a clip "<name>, wins." for both players in the
background and keeps it as `announcer/<name>.wav`; each name is made once. A `.wav` you put there
yourself is used as it is. "<A>, versus, <B>." for the title card is made during the previous
game and not kept. If Piper or the voice is missing, the log says so and the announcer stays
silent.

```
sudo apt install pipx && pipx install piper-tts      # Piper ends up in ~/.local/bin/piper
mkdir -p ~/twitch/voices && cd ~/twitch/voices
base=https://huggingface.co/rhasspy/piper-voices/resolve/main/en/en_US/ryan/high
curl -LO $base/en_US-ryan-high.onnx -LO $base/en_US-ryan-high.onnx.json
```

systemd does not search `~/.local/bin`, so set `piper = "/home/<you>/.local/bin/piper"` in
`config.toml`.

The ryan voice is licensed CC BY-NC-SA 4.0: non-commercial use only, with credit. Once the
channel earns money (ads, subscriptions, bits), switch to a voice that allows it, such as
`en_US-joe-medium` (CC0), and delete the old clips in `announcer/`.

## Music

During a game, the game's music plays quietly: the tracks of both players' races in random order.
It fades out before the announcer says the winner. Put the tracks into `music/`, named after
their race: `terran1.ogg`, `zerg1.ogg`, `protoss1.ogg` and so on. The 1.16.1 data files have no
music; a remastered install has it, as `music/terran1.ogg` and so on inside its archive. Without
tracks, the log says so and games play without music.

Twitch may mute parts of past broadcasts that it recognises as music. To turn the music off,
remove `folder` from `[music]` in `config.toml`.

## Install as a systemd user service

Put the binary and `config.toml` into `~/twitch`, then:

```
# The secrets, readable only by you; KEY=value lines, no "export", no quotes.
cat > ~/twitch/stream.env <<EOF
BASIL_STREAM_KEY=live_...
BASIL_YOUTUBE_KEY=...
BASIL_CHAT_TOKEN=...
EOF
chmod 600 ~/twitch/stream.env

mkdir -p ~/.config/systemd/user
cp deploy/basil-stream.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now basil-stream

# Keep it running after logout, and start it at boot.
sudo loginctl enable-linger $USER
```

| Task | Command |
|---|---|
| Logs, ffmpeg's included | `journalctl --user -u basil-stream -f` |
| Stop (ffmpeg stops too) | `systemctl --user stop basil-stream` |
| Update (run on your own machine) | `deploy/update.sh user@vps` builds the binary, copies it to `~/twitch` and restarts the service; `config.toml` is not copied |

If the program stops, systemd starts it again after 10 s. If ffmpeg stops or Twitch is not
reachable, the program itself starts ffmpeg again every 5 s, and the game goes on.

## Tools

| Binary | What |
|---|---|
| `render <data-dir> <replay> <out.mp4> [ffmpeg options]` | Renders one replay to a file as fast as possible, to check picture and sound. |
| `bench <data-dir> <replay>` | Measures simulation and drawing speed. |
| `decided <data-dir> <replay>...` | Logs each game's balance, for `tools/analyze_decided.py`, which scores rules for fast-forwarding decided games. |
