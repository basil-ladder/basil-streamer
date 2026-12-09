//! Renders one replay to a video file as fast as the machine allows, to check the stream's
//! picture and sound without streaming.
use basil_stream_master::game::{Game, VIDEO_FPS};
use basil_stream_master::overlay::{self, Extras};
use basil_stream_master::stream::Stream;
use std::collections::BTreeMap;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [data_dir, replay_path, out_path, ffmpeg_options @ ..] = args.as_slice() else {
        eprintln!("usage: render <data-dir> <replay> <out.mp4> [ffmpeg output options...]");
        std::process::exit(2);
    };
    let replay = std::fs::read(replay_path).expect("cannot read replay");
    let ctx = overlay::context();
    let mut game = Game::load(data_dir.as_ref(), &replay, &ctx).expect("cannot load replay");
    let default = ["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac", "-b:a", "128k"];
    let options: Vec<String> = if ffmpeg_options.is_empty() {
        default.iter().map(|s| s.to_string()).collect()
    } else {
        ffmpeg_options.to_vec()
    };
    let output = options.into_iter().chain([out_path.clone()]).collect();
    let mut stream = Stream::new(output, Vec::new(), false, false);

    let started = Instant::now();
    // Video frames spent at each game speed, for the summary.
    let mut at_speed = BTreeMap::<i64, u64>::new();
    while !game.is_done() {
        let frame = game.next_frame(&Extras::default());
        *at_speed.entry(game.ms_per_game_frame()).or_default() += 1;
        if !stream.send(frame) {
            break;
        }
    }
    let frames = stream.frames();
    let status = stream.finish();
    let secs = started.elapsed().as_secs_f64();
    for (ms, n) in at_speed {
        eprintln!(
            "  {ms:>2} ms per game frame: {:.1} min of video",
            n as f64 / VIDEO_FPS as f64 / 60.0
        );
    }
    // Our own threads only, without ffmpeg: what the stream costs on top of encoding.
    let cpu = {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        let secs = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        secs(usage.ru_utime) + secs(usage.ru_stime)
    };
    eprintln!("CPU without ffmpeg: {:.2} ms per frame", cpu * 1000.0 / frames as f64);
    eprintln!(
        "{frames} video frames in {secs:.1} s: {:.0} fps, {:.1}x real time, ffmpeg {status:?}",
        frames as f64 / secs,
        frames as f64 / secs / VIDEO_FPS as f64
    );
}
