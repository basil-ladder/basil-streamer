//! Plays one replay and produces its video frames, sound and overlay.
use crate::camera::{Director, Shot, Snapshot};
use crate::overlay::{Extras, Hud};
use crate::picture::{HEIGHT, OverlayFrame, WIDTH, YuvTable};
use bw_formats::game_data::DataFiles;
use bw_types::Xy;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

pub const VIDEO_FPS: i64 = 30;
pub const AUDIO_RATE: usize = 48_000;
pub const SAMPLES_PER_FRAME: usize = AUDIO_RATE / VIDEO_FPS as usize;
/// One video frame of audio: 16-bit stereo samples.
pub const PCM_FRAME_BYTES: usize = SAMPLES_PER_FRAME * 4;

/// Longest side of the minimap on screen, in pixels.
const MINIMAP_SIZE: usize = 192;
const MINIMAP_LEFT: usize = 8;
/// Leaves room for the replay link below the minimap.
const MINIMAP_BOTTOM: usize = 36;

/// One video frame, ready for the drawing thread and the encoder.
pub struct Frame {
    /// The game picture in palette colours.
    pub indexed: Vec<u8>,
    pub yuv: Arc<YuvTable>,
    pub overlay: OverlayFrame,
    /// s16le stereo at [`AUDIO_RATE`].
    pub pcm: Vec<u8>,
}

pub struct Game {
    files: DataFiles,
    sim: bw_sim::state::Sim,
    gfx: bw_render::Graphics,
    yuv: Arc<YuvTable>,
    sound: bw_sound::Sound,
    mixer: bw_sound::Mixer,
    director: Director,
    hud: Hud,
    clock: GameClock,
    shot: Shot,
    video_frame: u64,
    /// One palette index per map tile.
    minimap: Vec<u8>,
    /// The palette colour closest to white, for the camera frame on the minimap.
    white: u8,
    names: Vec<String>,
}

impl Game {
    pub fn load(data_dir: &Path, replay: &[u8], ctx: &egui::Context) -> Result<Game, String> {
        let files = DataFiles::open(data_dir).map_err(|e| format!("game archives: {e}"))?;
        let data = bw_formats::game_data::load_game_data(&files).map_err(|e| e.to_string())?;
        let melee =
            bw_formats::chk::parse_triggers(&data.melee_triggers).map_err(|e| e.to_string())?;
        let replay = bw_formats::replay::parse_replay(replay).map_err(|e| e.to_string())?;
        let map = bw_formats::chk::parse_map(&replay.map).map_err(|e| e.to_string())?;
        let mut sim = bw_sim::map_load::start_replay(Rc::new(data), &replay, &map, &melee)?;
        sim.record_sounds = true;
        let gfx = bw_render::Graphics::load(&files, &sim).map_err(|e| e.to_string())?;
        let mut sound = bw_sound::Sound::new(&files).ok_or("no sound table")?;
        sound.volume = 100;
        let names: Vec<String> = replay
            .player_names
            .iter()
            .map(|n| bw_hud::decode_name(n))
            .collect();
        let hud = Hud::new(ctx, &files, &sim, &gfx, names.clone());
        let start = sim
            .start_locations
            .iter()
            .find(|p| p.x != 0 || p.y != 0)
            .copied()
            .unwrap_or_default();
        let map_size = Xy {
            x: (sim.map_tile_width * 32) as i32,
            y: (sim.map_tile_height * 32) as i32,
        };
        let mut director = Director::new(
            map_size,
            Xy {
                x: WIDTH as i32,
                y: HEIGHT as i32,
            },
            start,
        );
        let shot = director.update(&Snapshot::new(&sim));
        let white = (0..256)
            .max_by_key(|&i| gfx.palette[4 * i..4 * i + 3].iter().map(|&c| c as u32).sum::<u32>())
            .unwrap() as u8;
        Ok(Game {
            minimap: vec![0; sim.map_tile_width * sim.map_tile_height],
            white,
            names,
            yuv: Arc::new(YuvTable::new(&gfx.palette)),
            files,
            sim,
            gfx,
            sound,
            mixer: bw_sound::Mixer::default(),
            director,
            hud,
            clock: GameClock::default(),
            shot,
            video_frame: 0,
        })
    }

    pub fn is_done(&self) -> bool {
        self.sim.replay_is_done()
    }

    /// The time on the game clock, in whole minutes.
    pub fn minutes(&self) -> i32 {
        self.sim.current_frame * 42 / 60_000
    }

    /// Game speed of the last frame, in milliseconds per game frame.
    pub fn ms_per_game_frame(&self) -> i64 {
        self.shot.ms_per_game_frame
    }

    /// Plays the game up to the next video frame and draws it.
    pub fn next_frame(&mut self, extras: &Extras) -> Frame {
        for _ in 0..self.clock.next_video_frame(self.shot.ms_per_game_frame) {
            if self.sim.replay_is_done() {
                break;
            }
            self.sim.replay_next_frame();
        }
        self.shot = self.director.update(&Snapshot::new(&self.sim));
        self.draw(extras)
    }

    /// Draws the game as it stands, without playing on: for the result after the game.
    pub fn still_frame(&mut self, extras: &Extras) -> Frame {
        self.draw(extras)
    }

    /// The names of the players in the game, without observers.
    pub fn player_names(&self) -> Vec<String> {
        self.director.players().iter().map(|&p| self.player_name(p).to_string()).collect()
    }

    pub fn player_name(&self, p: usize) -> &str {
        self.names.get(p).map_or("", |n| n.as_str())
    }

    /// Who won, as far as the replay shows. A replay often ends without saying, when it stops
    /// before the loser leaves; then a player that has clearly lost decides it.
    pub fn winner(&self) -> Option<usize> {
        let players = self.director.players();
        if let Some(&p) = players.iter().find(|&&p| self.sim.player_won(p as i32)) {
            return Some(p);
        }
        let [a, b] = players[..] else {
            return None;
        };
        let other = |p| if p == a { b } else { a };
        if let Some(p) = [a, b].into_iter().find(|&p| self.sim.player_defeated(p as i32)) {
            return Some(other(p));
        }
        if let Some(p) = self.director.beaten(self.sim.current_frame) {
            return Some(other(p));
        }
        let balance = Snapshot::new(&self.sim).balance;
        let empty = |p: usize| balance[p].workers == 0 && balance[p].army == 0 && balance[p].supply == 0;
        match (empty(a), empty(b)) {
            (true, false) => Some(b),
            (false, true) => Some(a),
            _ => None,
        }
    }

    fn draw(&mut self, extras: &Extras) -> Frame {
        let view = bw_render::View {
            x: self.shot.view.x,
            y: self.shot.view.y,
            width: WIDTH,
            height: HEIGHT,
            vision: self.shot.vision,
        };

        let now = Duration::from_nanos(self.video_frame * 1_000_000_000 / VIDEO_FPS as u64);
        let screen = (view.x, view.y, WIDTH as i32, HEIGHT as i32);
        for event in self.sim.sounds.drain(..) {
            if let Some(start) = self.sound.play(&self.files, event, screen, now) {
                self.mixer.start(start);
            }
        }
        let mut mono = [0f32; SAMPLES_PER_FRAME];
        self.mixer.mix(&mut mono, AUDIO_RATE as f64);
        let mut pcm = Vec::with_capacity(PCM_FRAME_BYTES);
        for v in mono {
            let s = (v * 32767.0).round() as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }

        let mut indexed = vec![0u8; WIDTH * HEIGHT];
        bw_render::draw(
            &self.sim,
            &self.gfx,
            &view,
            &bw_render::Overlay::default(),
            &mut indexed,
        );
        self.draw_minimap(&view, &mut indexed);
        let overlay = self.hud.frame(&self.sim, &self.gfx, &self.shot, extras);
        self.video_frame += 1;
        Frame {
            indexed,
            yuv: self.yuv.clone(),
            overlay,
            pcm,
        }
    }
}

impl Game {
    /// Draws the minimap into the bottom left corner of `out`, with the camera's view outlined.
    fn draw_minimap(&mut self, view: &bw_render::View, out: &mut [u8]) {
        let (w, h) = (self.sim.map_tile_width, self.sim.map_tile_height);
        bw_render::draw_minimap(&self.sim, &self.gfx, view.vision, &mut self.minimap);
        let longest = w.max(h);
        let (sw, sh) = (w * MINIMAP_SIZE / longest, h * MINIMAP_SIZE / longest);
        let (left, top) = (MINIMAP_LEFT, HEIGHT - MINIMAP_BOTTOM - sh);
        for y in 0..sh {
            let tiles = &self.minimap[y * h / sh * w..][..w];
            let row = &mut out[(top + y) * WIDTH + left..][..sw];
            for (x, p) in row.iter_mut().enumerate() {
                *p = tiles[x * w / sw];
            }
        }
        // A black frame around the map, then the camera's view in white.
        let mut rect = |x0: usize, y0: usize, x1: usize, y1: usize, color: u8| {
            for x in x0..=x1 {
                out[y0 * WIDTH + x] = color;
                out[y1 * WIDTH + x] = color;
            }
            for y in y0..=y1 {
                out[y * WIDTH + x0] = color;
                out[y * WIDTH + x1] = color;
            }
        };
        rect(left - 1, top - 1, left + sw, top + sh, 0);
        let to_x = |px: i32| (px.max(0) as usize * sw / (w * 32)).min(sw - 1);
        let to_y = |py: i32| (py.max(0) as usize * sh / (h * 32)).min(sh - 1);
        rect(
            left + to_x(view.x),
            top + to_y(view.y),
            left + to_x(view.x + WIDTH as i32),
            top + to_y(view.y + HEIGHT as i32),
            self.white,
        );
    }
}

/// Turns video frames into game frames at a game speed that may change on every video frame.
#[derive(Default)]
struct GameClock {
    /// Time not yet played, in 1/(1000 × VIDEO_FPS) s, so that a video frame and any whole number
    /// of milliseconds per game frame are whole numbers.
    owed: i64,
}

impl GameClock {
    /// How many game frames to play before the next video frame. Time left over carries on to
    /// the next call, so changing speed neither loses nor gains time.
    fn next_video_frame(&mut self, ms_per_game_frame: i64) -> i64 {
        self.owed += 1000;
        let game_frame = ms_per_game_frame * VIDEO_FPS;
        let frames = self.owed / game_frame;
        self.owed -= frames * game_frame;
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_speed_plays_one_game_frame_per_42_ms() {
        let mut clock = GameClock::default();
        // 42 s of video hold exactly 1000 game frames at 42 ms each.
        let frames: i64 = (0..42 * VIDEO_FPS).map(|_| clock.next_video_frame(42)).sum();
        assert_eq!(frames, 1000);
        assert_eq!(clock.owed, 0);
    }

    #[test]
    fn fastest_speed_plays_several_game_frames_per_video_frame() {
        let mut clock = GameClock::default();
        let frames: Vec<i64> = (0..3).map(|_| clock.next_video_frame(5)).collect();
        // 100 ms of video at 5 ms per game frame.
        assert_eq!(frames, [6, 7, 7]);
    }

    #[test]
    fn a_speed_change_keeps_the_time_left_over() {
        let mut clock = GameClock::default();
        // 33.3 ms is not enough for one frame at 42 ms; it carries over to the faster speed.
        assert_eq!(clock.next_video_frame(42), 0);
        assert_eq!(clock.next_video_frame(5), 13);
    }

    /// Whatever the speeds, the game never runs ahead of the video, and never falls behind by a
    /// whole game frame.
    #[test]
    fn game_time_follows_video_time_at_changing_speeds() {
        let mut clock = GameClock::default();
        let mut played = 0;
        let speeds = [5, 12, 22, 32, 42, 84, 167];
        for video_frame in 1..=100_000i64 {
            let ms = speeds[(video_frame * 7919 % speeds.len() as i64) as usize];
            played += clock.next_video_frame(ms) * ms * VIDEO_FPS;
            let elapsed = video_frame * 1000;
            assert!(played <= elapsed);
            assert!(elapsed - played < ms * VIDEO_FPS);
        }
    }
}
