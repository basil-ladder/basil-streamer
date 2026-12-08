# Plan: stream replays without Xvfb, the game and Chromium

## Goal

One Rust binary plays replays with bwroom, draws video and mixes audio on the CPU, and sends
both to one ffmpeg process that streams to Twitch. Nothing else runs: no X server, no
OpenBW/BWAPI, no `camera.so`, no Chromium, no web server.

```
replay_queue/ ──> queue ──> bwroom sim ──┬─> camera ─> draw game + overlay ─> YUV frames ─┐
                                         └─> sound events ─> mixer ─> PCM samples ───────┴─> ffmpeg ─> RTMP
```

## Fixed choices

| Topic | Choice | Reason |
|---|---|---|
| Encoder | ffmpeg child process (x264 + AAC + FLV/RTMP) | Same quality as today; a Rust encoder adds work and gains nothing |
| Video input | Raw yuv420p (BT.709, limited range) on ffmpeg's stdin, converted from the palette by table lookup | Halves the pipe bytes and saves ffmpeg about 2 cores of colour conversion (measured in step 1) |
| Audio input | Raw s16le, 48 kHz, stereo, through a named pipe (FIFO) | ffmpeg reads only one input from stdin |
| Frame rate | 30 fps | 48000 / 30 = 1600 audio samples per video frame, exactly |
| Clock | Stream time = video frame number / 30 | Deterministic; camera and speed rules can be tested |
| Overlay | egui, tessellated to triangles, drawn by our own CPU rasterizer | No GPU and no Mesa on the VPS; reuses viewer code |
| bwroom | Cargo dependency: `path` while developing, `git` + `rev` for the VPS | Changes in both repositories during development |
| Camera | New design that takes the ideas of CameraModule, not a 1:1 port | See step 4 |

## Open decision

- **Layout.** Default unless you decide otherwise: the game view fills 1280×720. Overlays sit on
  top (clock, speed, player table, production list, next games). The old 80-pixel strip goes away.

## Steps

Each step ends with something you can run and check.

### 0. Dependency and speed check

- Add bwroom crates (`bw-formats`, `bw-sim`, `bw-render`, `bw-types`) as path dependencies.
- Measure on the VPS: game frames per second of the simulation, and milliseconds per 1280×720
  `draw` + `to_rgba`.
- Needed: about 200 game frames/s (fastest speed is 5 ms per game frame) plus 30 drawings/s,
  with room to spare on one core.
- **Check:** a small command prints both numbers for a long replay. If they are too slow, stop
  and fix bwroom first.

### 1. Video to a file

- Load a replay, play it at a fixed speed, keep the camera at one start location.
- Draw each video frame and write it to `ffmpeg -f rawvideo -pix_fmt rgb24 -s 1280x720 -r 30 -i -`
  with output to an `.mp4` file.
- **Check:** the file plays and shows the game.

### 2. Audio in game time (bwroom change)

- Move the mixing part of `bw-viewer/src/sound.rs` into a shared crate (in `bw-render` or a new
  `bw-sound`): channels, priorities, volume by distance, limiter, WAV decoding.
- Replace `Instant` with a time the caller passes in. Add `fn mix(&mut self, out: &mut [f32])`
  that fills a buffer. The viewer keeps calling it from its `cpal` callback; the stream calls it
  once per video frame for 1600 samples.
- The "same sound at most once every 80 ms" rule uses stream time, so fast-forwarding cannot
  flood the channels.
- Write audio to ffmpeg through a FIFO next to the video.
- **Check:** the viewer sounds as before. The `.mp4` has sound in sync with the picture over a
  full game (check a late fight, not only the start).

### 3. Variable game speed: frame stepping

- Each video frame advances the game by `33.3 ms / ms_per_game_frame` game frames. Keep the
  time left over for the next video frame.
- The speed rule itself (fast at the start and in quiet periods, slow in fights) depends on what
  the camera watches, so it is part of step 4.
- **Check:** unit test of the frame stepping (no drift over a long game, speed changes keep the
  leftover).

### 4. Camera director (new design)

Ideas taken from CameraModule:

- Events have priorities: nuke > fight > drop or scout at an enemy base > army group > idle worker.
- A target is held for a minimum time (2 s). After that, only a higher priority can take over.
  After the maximum time (6 s), any event can take over.
- The camera eases towards the target (a part of the distance each frame).
- Vision follows the owner of the target unit. With nothing happening, show full vision.
- The overlay marks which player's vision is shown.
- Game speed follows what the camera watches: fast at the start and during quiet periods, slow
  in fights. Show the speed label ("x2.0") when not at normal speed.

Changes from CameraModule:

- **Score, not "first unit found".** CameraModule picks the first unit in the unit list that is
  attacking. Instead, group fighting units into fights and pick the biggest fight (by supply or
  unit count).
- **A dead target ends the hold.** CameraModule keeps a dangling pointer to a dead unit.
- **Stream time, not wall clock.**
- **Dropped:** "unit created" (never fires in replays) and "nuke detect" (never called).
- **Short replays (< 2 min) are rejected by the queue**, before streaming starts.

Inputs from the game state:

- Unit positions, owners, types, loaded units, nuke velocity, start locations.
- "Under attack" and "attacking". These are BWAPI calculations, not raw state. Take the formulas
  from bwroom's `bwapi/` copy (inputs: `attack_notify_timer`, weapon cooldowns, order).

Code layout:

- The rules work on a small snapshot type: units with position, owner, kind and flags. A function
  builds the snapshot from `Sim`.
- **Check:** unit tests with hand-built snapshots (fight beats army group, hold times, takeover by
  higher priority, dead target). Watch two or three full games in the file output.

### 5. Overlay with egui on the CPU

- **bwroom change:** move the player bar drawing out of `Viewer` into a function that takes only
  the game state (and icon textures). The viewer and the stream both call it.
- Here: run `egui::Context` without a window, with a fixed 1280×720 screen. Tessellate the output
  and draw the triangles into the yuv420p frame. Alpha blending is linear, so blending in YUV gives
  the same result as blending in RGB. Interpolate vertex colour and texture position;
  egui puts edge smoothing into vertex alpha, so no extra anti-aliasing is needed.
- Overlay content: game clock, speed label, player table (minerals, gas, supply, workers, army
  supply, whose vision), production list (next finishing units, upgrades, research), next games.
- **Check:** rasterizer unit tests (one triangle, one textured quad against known pixels). A
  rendered frame shows all overlay parts with readable text.

### 6. Streaming loop

- Keep the queue logic: random pick, show the next 5, delete after playing.
- Replace the external `./ReplayInfo` with an in-process call to `bw_formats::replay`. Player
  names and races must come from there; bw-tools `replay-info` does not print them yet.
- One ffmpeg process stays up across games. Between games, show a title card ("next: A vs B on
  map") for a few seconds, with silence on the audio track.
- Pace output to real time: never more than about one second ahead of the wall clock.
- ffmpeg output: `-c:v libx264 -preset veryfast -b:v 2500k -maxrate 2500k -bufsize 5000k -g 60
  -pix_fmt yuv420p -c:a aac -b:a 128k -f flv rtmp://…`. A keyframe every 2 s (`-g 60`) is what
  Twitch asks for; the current script does not set it.
- If ffmpeg exits, log it and start it again; the current game keeps playing.
- Configuration: data directory, queue directory, RTMP URL. The stream key comes from an
  environment variable, not from `config.toml`.
- Keep the 35-minute limit per game.
- **Check:** a 2-hour run to a local RTMP server (or a file) without drift, gaps or growing
  memory. Then a test stream to Twitch.

### 7. Clean up

- Remove: `warp`, `twitch-irc`, `site/`, `setup_replay_viewer.sh`, `stream_to_twitch.sh`, the
  websocket messages, the external `ReplayViewer`/`ReplayInfo` programs.
- Revoke the Twitch OAuth token in `config.toml` and remove it from the repository.
- Switch the bwroom dependency to `git` + `rev` and build on the VPS.

## Risks

| Risk | Effect | What to do |
|---|---|---|
| Simulation or drawing too slow on the VPS | Stream stutters at fast speed | Step 0 checks this first. Fallback: lower the fastest speed. |
| "Attacking" / "under attack" differ from BWAPI | Camera picks other fights than before | Compare against the BWAPI formulas. Exact equality is not needed. |
| Audio drifts against video | Sound lags after an hour | Audio follows video frames exactly (1600 samples each); test in step 6. |
| Replay the simulation cannot play (desync, unsupported trigger) | Nonsense on stream | Detect obvious failures (e.g. all units gone, panics); skip to the next replay. |
