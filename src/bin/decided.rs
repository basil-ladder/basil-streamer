//! Logs each 1v1 replay's balance once per game second, to tune when a game counts as decided;
//! `tools/analyze_decided.py` scores rules on the log.
//! One line per replay: path, player names, then samples "frame|w,a,s,v|w,a,s,v" for workers, army
//! supply, total supply (as the director counts them) and victory state (3: won, 1 or 2: left).
use basil_stream_master::camera::Snapshot;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

/// Once per game second.
const STEP: i32 = 24;
/// Longer games are cut off: the stream stops at 35 minutes of video anyway.
const MAX_FRAMES: i32 = 60 * 60 * 24;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [data_dir, replays @ ..] = args.as_slice() else {
        eprintln!("usage: decided <data-dir> <replay>...");
        std::process::exit(2);
    };
    let files = bw_formats::game_data::DataFiles::open(data_dir).expect("cannot open archives");
    let data = Rc::new(bw_formats::game_data::load_game_data(&files).expect("bad game data"));
    let melee = bw_formats::chk::parse_triggers(&data.melee_triggers).expect("bad melee triggers");
    for path in replays {
        let result = catch_unwind(AssertUnwindSafe(|| log(&data, &melee, path)));
        match result {
            Ok(Ok(line)) => println!("{line}"),
            Ok(Err(err)) => eprintln!("{path}: {err}"),
            Err(_) => eprintln!("{path}: crashed"),
        }
    }
}

fn log(
    data: &Rc<bw_types::rules::GameData>,
    melee: &[bw_types::map::Trigger],
    path: &str,
) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let replay = bw_formats::replay::parse_replay(&bytes).map_err(|e| e.to_string())?;
    let map = bw_formats::chk::parse_map(&replay.map).map_err(|e| e.to_string())?;
    let mut sim = bw_sim::map_load::start_replay(data.clone(), &replay, &map, melee)?;
    let players: Vec<usize> = (0..8)
        .filter(|&p| !sim.player_units[p].to_vec(&sim.player_unit_links).is_empty())
        .collect();
    if players.len() != 2 {
        return Err(format!("not 1v1: {} players", players.len()));
    }
    let names: Vec<String> = players
        .iter()
        .map(|&p| bw_hud::decode_name(&replay.player_names[p]).replace(['\t', '|', ';'], " "))
        .collect();
    let mut samples = Vec::new();
    while !sim.replay_is_done() && sim.current_frame < MAX_FRAMES {
        sim.replay_next_frame();
        if sim.current_frame % STEP == 0 {
            let balance = Snapshot::new(&sim).balance;
            let cells: Vec<String> = players
                .iter()
                .map(|&p| {
                    let b = balance[p];
                    let state = sim.players[p].victory_state;
                    format!("{},{},{},{state}", b.workers, b.army / 2, b.supply / 2)
                })
                .collect();
            samples.push(format!("{}|{}", sim.current_frame, cells.join("|")));
        }
    }
    Ok(format!("{path}\t{}\t{}", names.join(" vs "), samples.join(";")))
}
