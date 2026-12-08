//! Renders a replay to a video file through ffmpeg, as fast as the machine allows.
use std::io::Write;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use basil_stream_master::camera::{Director, Snapshot};
use bw_types::Xy;

const WIDTH: usize = 1280;
const HEIGHT: usize = 720;
const VIDEO_FPS: i64 = 30;
const AUDIO_RATE: usize = 48_000;
const SAMPLES_PER_FRAME: usize = AUDIO_RATE / VIDEO_FPS as usize;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [data_dir, replay_path, out_path] = args.as_slice() else {
        eprintln!("usage: render <data-dir> <replay> <out.mp4>");
        std::process::exit(2);
    };

    let files = bw_formats::game_data::DataFiles::open(data_dir).expect("cannot open archives");
    let data = bw_formats::game_data::load_game_data(&files).expect("cannot load game data");
    let melee = bw_formats::chk::parse_triggers(&data.melee_triggers).expect("bad melee triggers");
    let replay = bw_formats::replay::parse_replay(&std::fs::read(replay_path).expect("cannot read replay"))
        .expect("cannot parse replay");
    let map = bw_formats::chk::parse_map(&replay.map).expect("cannot parse map");
    let mut sim = bw_sim::map_load::start_replay(Rc::new(data), &replay, &map, &melee)
        .expect("cannot start replay");
    let gfx = bw_render::Graphics::load(&files, &sim).expect("cannot load graphics");
    sim.record_sounds = true;
    let mut sound = bw_sound::Sound::new(&files).expect("cannot load sound table");
    sound.volume = 100;
    let mut mixer = bw_sound::Mixer::default();

    let map_w = (sim.map_tile_width * 32) as i32;
    let map_h = (sim.map_tile_height * 32) as i32;
    let start = sim
        .start_locations
        .iter()
        .find(|p| p.x != 0 || p.y != 0)
        .copied()
        .unwrap_or_default();
    let mut director = Director::new(
        Xy { x: map_w, y: map_h },
        Xy { x: WIDTH as i32, y: HEIGHT as i32 },
        start,
    );

    // ffmpeg reads only one input from stdin, so audio comes through a named pipe.
    let fifo = std::env::temp_dir().join(format!("basil-audio-{}", std::process::id()));
    let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path; mkfifo has no other preconditions.
    if unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) } != 0 {
        panic!("cannot create {}: {}", fifo.display(), std::io::Error::last_os_error());
    }

    let mut ffmpeg = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .args(["-s", &format!("{WIDTH}x{HEIGHT}"), "-r", &VIDEO_FPS.to_string()])
        // Tagging the input, not the output, keeps ffmpeg from inserting a colour conversion.
        .args(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709"])
        .args(["-color_range", "tv"])
        .args(["-i", "-"])
        .args(["-f", "s16le", "-ar", &AUDIO_RATE.to_string(), "-ac", "2"])
        .arg("-i")
        .arg(&fifo)
        .args(["-c:v", "libx264", "-preset", "ultrafast"])
        .args(["-c:a", "aac", "-b:a", "128k"])
        .arg(out_path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("cannot start ffmpeg");
    let mut stdin = ffmpeg.stdin.take().unwrap();

    // The writer thread converts colours and feeds ffmpeg while the main thread plays and draws
    // the next frame. Two buffers in flight keep both busy without unbounded memory.
    let yuv = YuvTable::new(&gfx.palette);
    let (to_writer, from_main) = mpsc::sync_channel::<Vec<u8>>(2);
    let (to_main, from_writer) = mpsc::channel::<Vec<u8>>();
    for _ in 0..3 {
        to_main.send(vec![0u8; WIDTH * HEIGHT]).unwrap();
    }
    let writer = std::thread::spawn(move || {
        let mut out = vec![0u8; WIDTH * HEIGHT * 3 / 2];
        for indexed in from_main {
            yuv.convert(&indexed, &mut out);
            to_main.send(indexed).ok();
            stdin.write_all(&out).expect("ffmpeg stopped reading");
        }
    });

    // Unbounded, because opening the pipe waits until ffmpeg has read the first video frames;
    // the video channel already keeps the main thread from running ahead.
    let (to_audio, from_main_audio) = mpsc::channel::<Vec<u8>>();
    let audio_writer = std::thread::spawn({
        let fifo = fifo.clone();
        move || {
            let mut pipe = std::fs::File::create(&fifo).expect("cannot open audio pipe");
            for samples in from_main_audio {
                pipe.write_all(&samples).expect("ffmpeg stopped reading audio");
            }
        }
    });

    let started = Instant::now();
    let overlay = bw_render::Overlay::default();
    let mut video_frames = 0u64;
    let mut audio_time = Duration::ZERO;
    let mut camera_time = Duration::ZERO;
    let mut clock = GameClock::default();
    let mut shot = director.update(&Snapshot::new(&sim));
    // Video frames spent at each game speed, for the summary.
    let mut at_speed = std::collections::BTreeMap::<i64, u64>::new();
    while !sim.replay_is_done() {
        *at_speed.entry(shot.ms_per_game_frame).or_default() += 1;
        for _ in 0..clock.next_video_frame(shot.ms_per_game_frame) {
            if sim.replay_is_done() {
                break;
            }
            sim.replay_next_frame();
        }
        let camera_started = Instant::now();
        shot = director.update(&Snapshot::new(&sim));
        camera_time += camera_started.elapsed();
        let view = bw_render::View {
            x: shot.view.x,
            y: shot.view.y,
            width: WIDTH,
            height: HEIGHT,
            vision: shot.vision,
        };
        let audio_started = Instant::now();
        let now = Duration::from_nanos(video_frames * 1_000_000_000 / VIDEO_FPS as u64);
        let screen = (view.x, view.y, WIDTH as i32, HEIGHT as i32);
        for event in sim.sounds.drain(..) {
            if let Some(start) = sound.play(&files, event, screen, now) {
                mixer.start(start);
            }
        }
        let mut mono = [0f32; SAMPLES_PER_FRAME];
        mixer.mix(&mut mono, AUDIO_RATE as f64);
        let mut pcm = Vec::with_capacity(SAMPLES_PER_FRAME * 4);
        for v in mono {
            let s = (v * 32767.0).round() as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        audio_time += audio_started.elapsed();
        // Audio before video: if ffmpeg waits for audio up to this frame, it is already sent.
        to_audio.send(pcm).unwrap();

        let mut indexed = from_writer.recv().unwrap();
        bw_render::draw(&sim, &gfx, &view, &overlay, &mut indexed);
        to_writer.send(indexed).unwrap();
        video_frames += 1;
    }
    drop(to_writer);
    drop(to_audio);
    writer.join().unwrap();
    audio_writer.join().unwrap();
    let status = ffmpeg.wait().expect("ffmpeg did not run");
    std::fs::remove_file(&fifo).ok();

    let secs = started.elapsed().as_secs_f64();
    let per_frame = |d: Duration| d.as_secs_f64() * 1000.0 / video_frames as f64;
    eprintln!(
        "audio: {:.3} ms, camera: {:.3} ms per video frame",
        per_frame(audio_time),
        per_frame(camera_time)
    );
    for (ms, frames) in at_speed {
        eprintln!(
            "  {ms:>2} ms per game frame: {:.1} min of video",
            frames as f64 / VIDEO_FPS as f64 / 60.0
        );
    }
    eprintln!(
        "{video_frames} video frames in {secs:.1} s: {:.0} fps, {:.1}x real time, ffmpeg {status}",
        video_frames as f64 / secs,
        video_frames as f64 / secs / VIDEO_FPS as f64
    );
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

/// BT.709 limited-range Y, Cb and Cr for each palette colour. Converting here instead of in
/// ffmpeg is a table lookup per pixel, and the pipe carries half the bytes of RGB.
struct YuvTable {
    y: [u8; 256],
    cb: [u16; 256],
    cr: [u16; 256],
}

impl YuvTable {
    fn new(palette: &[u8]) -> YuvTable {
        let mut t = YuvTable {
            y: [0; 256],
            cb: [0; 256],
            cr: [0; 256],
        };
        for i in 0..256 {
            let [r, g, b] = [0, 1, 2].map(|c| palette[4 * i + c] as f64 / 255.0);
            let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            t.y[i] = (16.0 + 219.0 * luma).round() as u8;
            t.cb[i] = (128.0 + 224.0 * (b - luma) / 1.8556).round() as u16;
            t.cr[i] = (128.0 + 224.0 * (r - luma) / 1.5748).round() as u16;
        }
        t
    }

    /// Writes a yuv420p picture: the Y plane, then Cb and Cr at half size, each the mean of a
    /// 2×2 block.
    fn convert(&self, indexed: &[u8], out: &mut [u8]) {
        let (y_plane, chroma) = out.split_at_mut(WIDTH * HEIGHT);
        let (cb_plane, cr_plane) = chroma.split_at_mut(WIDTH * HEIGHT / 4);
        for (y, &c) in y_plane.iter_mut().zip(indexed) {
            *y = self.y[c as usize];
        }
        for row in 0..HEIGHT / 2 {
            let top = &indexed[2 * row * WIDTH..][..WIDTH];
            let bottom = &indexed[(2 * row + 1) * WIDTH..][..WIDTH];
            let cb_row = &mut cb_plane[row * WIDTH / 2..][..WIDTH / 2];
            let cr_row = &mut cr_plane[row * WIDTH / 2..][..WIDTH / 2];
            for x in 0..WIDTH / 2 {
                let block = [top[2 * x], top[2 * x + 1], bottom[2 * x], bottom[2 * x + 1]];
                let cb: u16 = block.iter().map(|&c| self.cb[c as usize]).sum();
                let cr: u16 = block.iter().map(|&c| self.cr[c as usize]).sum();
                cb_row[x] = ((cb + 2) / 4) as u8;
                cr_row[x] = ((cr + 2) / 4) as u8;
            }
        }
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
