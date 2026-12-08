//! Plays a whole replay and measures how fast the simulation runs and how long a stream-sized
//! picture takes to draw, to check that one CPU core can keep up with a live stream.
use std::rc::Rc;
use std::time::{Duration, Instant};

const WIDTH: usize = 1280;
const HEIGHT: usize = 720;
/// The fastest speed the stream uses is 5 ms per game frame: 200 game frames per second.
const NEEDED_SIM_FPS: f64 = 200.0;
const VIDEO_FPS: f64 = 30.0;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [data_dir, replay_path] = args.as_slice() else {
        eprintln!("usage: bench <data-dir> <replay>");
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

    let map_w = (sim.map_tile_width * 32) as i32;
    let map_h = (sim.map_tile_height * 32) as i32;
    let overlay = bw_render::Overlay::default();
    let mut indexed = vec![0u8; WIDTH * HEIGHT];
    let mut rgba = vec![0u8; WIDTH * HEIGHT * 4];

    let mut sim_time = Duration::ZERO;
    let mut draw_times = Vec::new();
    let mut convert_time = Duration::ZERO;
    let mut frames = 0u64;
    while !sim.replay_is_done() {
        let t = Instant::now();
        sim.replay_next_frame();
        sim_time += t.elapsed();
        frames += 1;

        // Draw once per 8 game frames, moving the view across the map so that busy and empty
        // areas both count.
        if frames % 8 == 0 {
            let step = (frames / 8) as i32;
            let view = bw_render::View {
                x: (step * 97).rem_euclid((map_w - WIDTH as i32).max(1)),
                y: (step * 61).rem_euclid((map_h - HEIGHT as i32).max(1)),
                width: WIDTH,
                height: HEIGHT,
                vision: 0,
            };
            let t = Instant::now();
            bw_render::draw(&sim, &gfx, &view, &overlay, &mut indexed);
            draw_times.push(t.elapsed());
            let t = Instant::now();
            bw_render::to_rgba(&gfx, &indexed, &mut rgba);
            convert_time += t.elapsed();
        }
    }

    draw_times.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let draw_mean = draw_times.iter().sum::<Duration>() / draw_times.len() as u32;
    let p99 = draw_times[draw_times.len() * 99 / 100];
    let max = *draw_times.last().unwrap();
    let convert_mean = convert_time / draw_times.len() as u32;
    let sim_fps = frames as f64 / sim_time.as_secs_f64();

    // One second of stream at the fastest speed: 200 game frames plus 30 pictures.
    let busy = NEEDED_SIM_FPS / sim_fps + VIDEO_FPS * (ms(draw_mean) + ms(convert_mean)) / 1000.0;

    println!("game frames      {frames} ({} min of game time)", frames * 42 / 60_000);
    println!("simulation       {sim_fps:.0} game frames/s (need {NEEDED_SIM_FPS:.0})");
    println!(
        "draw {WIDTH}x{HEIGHT}   mean {:.2} ms, p99 {:.2} ms, max {:.2} ms ({} pictures)",
        ms(draw_mean),
        ms(p99),
        ms(max),
        draw_times.len()
    );
    println!("to_rgba          mean {:.2} ms", ms(convert_mean));
    println!("core busy at fastest speed: {:.0}%", busy * 100.0);
}
