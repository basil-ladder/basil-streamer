//! Decides where the stream looks, whose vision it shows, and how fast the game plays.
//!
//! Each video frame, the game is reduced to a [`Snapshot`]; the [`Director`] picks the most
//! interesting place in it and moves the camera there.
use bw_sim::state::{Sim, sprite_flags, unit_status};
use bw_types::Xy;
use bw_types::ids::UnitTypeId;
use bw_types::rules::Anim;

const VIDEO_FPS: u64 = 30;
/// A new target may take over from a lower priority after this many video frames.
const MIN_HOLD: u64 = 2 * VIDEO_FPS;
/// After this many video frames, any target may take over.
const MAX_HOLD: u64 = 6 * VIDEO_FPS;
/// Share of the remaining distance the camera moves per video frame.
const EASE: f64 = 0.08;
/// Farther than this, the camera cuts instead of panning: a pan across the map shows nothing.
const CUT_DISTANCE: f64 = 1600.0;

/// Fighting units this close to each other count as one fight.
const FIGHT_RADIUS: i32 = 256;
/// Army units this close to each other count as one group.
const ARMY_RADIUS: i32 = 160;
/// Distance at which a unit is "at" an enemy start location.
const ENEMY_BASE_RADIUS: i32 = 640;
/// Distance from its own start location at which a worker is out of its base.
const OWN_BASE_RADIUS: i32 = 320;
/// Game frames during which scouting workers are worth watching.
const SCOUT_UNTIL: i32 = 7500;

// Milliseconds per game frame. 42 is the game's "fastest" speed, the speed games are played at.
const SKIP: i64 = 5;
const QUICK: i64 = 12;
const BRISK: i64 = 22;
const SWIFT: i64 = 32;
const NORMAL: i64 = 42;
const SLOW_MOTION: i64 = 84;
/// Game frames at the start that play at SKIP speed: nothing happens yet.
const OPENING: i32 = 30 * 24;
/// Without a fight for this many game frames, the game plays at SKIP speed.
const QUIET: i32 = 5 * 60 * 24;
/// A player only counts as beaten after 3 minutes, and once the condition has held for 20 s.
/// Measured on 286 bot games, see `src/bin/decided.rs`: never the wrong player.
const BEATEN_FROM: i32 = 3 * 60 * 24;
const BEATEN_HOLD: i32 = 20 * 24;
/// The opponent's total supply must be this many times the player's, and at least 40.
const BEATEN_RATIO: i32 = 4;
const BEATEN_SUPPLY: i32 = 2 * 40;

/// A unit, identified across frames by its table slot and the slot's generation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct UnitKey(pub u32, pub u32);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Worker,
    /// A unit that needs supply and is no worker.
    Army,
    /// A transport carrying units.
    LoadedTransport,
    FallingNuke,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct Unit {
    pub key: UnitKey,
    pub owner: usize,
    pub pos: Xy,
    pub kind: Kind,
    /// In half supply, as the game counts.
    pub supply: i32,
    /// Attacking or under attack.
    pub fighting: bool,
}

/// A player's strength, from all completed units, including those inside buildings or transports.
#[derive(Clone, Copy, Default, Debug)]
pub struct Balance {
    pub workers: i32,
    /// In half supply, as the game counts.
    pub army: i32,
    /// Supply in use, units in production included, in half supply.
    pub supply: i32,
}

/// What the director needs to know about one game frame.
pub struct Snapshot {
    pub game_frame: i32,
    /// The units of the 8 player slots that are on the map.
    pub units: Vec<Unit>,
    /// Start location of each player slot that has one.
    pub start_locations: [Option<Xy>; 8],
    pub balance: [Balance; 8],
}

impl Snapshot {
    pub fn new(sim: &Sim) -> Snapshot {
        let mut units = Vec::new();
        let mut balance = [Balance::default(); 8];
        for owner in 0..8 {
            let b = &mut balance[owner];
            b.supply = (0..3).map(|r| sim.supply_used[owner][r].0).sum();
            for u in sim.player_units[owner].to_vec(&sim.player_unit_links) {
                let unit = &sim.units[u];
                let t = unit.unit_type;
                if sim.u_completed(u) {
                    if sim.ut_worker(t) {
                        b.workers += 1;
                    } else if !sim.ut_building(t) {
                        b.army += sim.unit_types[t as usize].supply_required.0;
                    }
                }
                if unit.sprite.is_none()
                    || sim.sprites[unit.sprite].flags & sprite_flags::HIDDEN != 0
                    || sim.u_status_flag(u, unit_status::LOADED)
                    || sim.ut_turret(t)
                    || sim.u_hallucination(u)
                {
                    continue;
                }
                let supply = sim.unit_types[t as usize].supply_required.0;
                let kind = if t == UnitTypeId::TerranNuclearMissile {
                    if unit.flingy.velocity.y.0 > 0 {
                        Kind::FallingNuke
                    } else {
                        Kind::Other
                    }
                } else if sim.ut_worker(t) {
                    Kind::Worker
                } else if matches!(
                    t,
                    UnitTypeId::ZergOverlord | UnitTypeId::TerranDropship | UnitTypeId::ProtossShuttle
                ) && unit.loaded_units.iter().any(|r| r.0 != 0)
                {
                    Kind::LoadedTransport
                } else if supply > 0 && !sim.ut_building(t) {
                    Kind::Army
                } else {
                    Kind::Other
                };
                units.push(Unit {
                    key: UnitKey(u.0, unit.unit_id_generation),
                    owner,
                    pos: sim.sprites[unit.sprite].position,
                    kind,
                    supply,
                    fighting: attacking(sim, u) || under_attack(sim, u),
                });
            }
        }
        let mut start_locations = [None; 8];
        for (p, start) in start_locations.iter_mut().enumerate() {
            let at = sim.start_locations[p];
            if at != Xy::default() {
                *start = Some(at);
            }
        }
        Snapshot {
            game_frame: sim.current_frame,
            units,
            start_locations,
            balance,
        }
    }
}

/// Whether `me` has lost in all but name: no workers and no bigger army, or far behind in supply.
fn is_beaten(me: &Balance, other: &Balance) -> bool {
    (me.workers == 0 && me.army <= other.army)
        || (other.supply >= BEATEN_SUPPLY && other.supply >= BEATEN_RATIO * me.supply)
}

/// BWAPI's `isAttacking`: the unit that deals the damage (the turret, for a tank) plays an attack
/// animation and has a target.
fn attacking(sim: &Sim, u: bw_sim::arena::UnitId) -> bool {
    let unit = &sim.units[u];
    let dealer = if unit.subunit.is_some() { unit.subunit } else { u };
    let sprite = sim.units[dealer].sprite;
    if sprite.is_none() || sim.sprites[sprite].main_image.is_none() {
        return false;
    }
    let anim = sim.images[sim.sprites[sprite].main_image].iscript_state.animation;
    matches!(
        anim,
        Anim::GndAttkInit | Anim::GndAttkRpt | Anim::AirAttkInit | Anim::AirAttkRpt
    ) && unit.order_target.unit.is_some()
}

/// BWAPI's `isUnderAttack`: the minimap still blinks for the unit in the "attacked" colour.
fn under_attack(sim: &Sim, u: bw_sim::arena::UnitId) -> bool {
    let unit = &sim.units[u];
    unit.last_event_color == 174 && unit.last_event_timer != 0
}

/// Something worth watching.
#[derive(Clone, Copy, Debug)]
struct Interest {
    priority: u8,
    /// Bigger is better among the same priority.
    score: i32,
    /// The camera follows this unit.
    anchor: UnitKey,
    owner: usize,
    pos: Xy,
}

fn distance(a: Xy, b: Xy) -> i32 {
    let (dx, dy) = ((a.x - b.x) as i64, (a.y - b.y) as i64);
    ((dx * dx + dy * dy) as f64).sqrt() as i32
}

fn near_enemy_start(s: &Snapshot, u: &Unit) -> bool {
    s.start_locations.iter().enumerate().any(|(p, at)| {
        p != u.owner && at.is_some_and(|at| distance(at, u.pos) <= ENEMY_BASE_RADIUS)
    })
}

fn out_of_own_base(s: &Snapshot, u: &Unit) -> bool {
    s.start_locations[u.owner].is_some_and(|at| distance(at, u.pos) > OWN_BASE_RADIUS)
}

/// The unit with the most weight of `units` within `radius` of it, and that weight.
fn densest<'a>(
    units: &[&'a Unit],
    radius: i32,
    weight: impl Fn(&Unit) -> i32,
) -> Option<(&'a Unit, i32)> {
    units
        .iter()
        .map(|a| {
            let total = units
                .iter()
                .filter(|b| distance(a.pos, b.pos) <= radius)
                .map(|b| weight(b))
                .sum();
            (*a, total)
        })
        .max_by_key(|(_, total)| *total)
}

/// Everything worth watching in this frame; the caller picks the best.
fn interests(s: &Snapshot) -> Vec<Interest> {
    let at = |priority, score, u: &Unit| Interest {
        priority,
        score,
        anchor: u.key,
        owner: u.owner,
        pos: u.pos,
    };
    let mut found = Vec::new();
    for u in &s.units {
        match u.kind {
            Kind::FallingNuke => found.push(at(5, 0, u)),
            Kind::LoadedTransport if near_enemy_start(s, u) => found.push(at(2, 0, u)),
            Kind::Worker if s.game_frame <= SCOUT_UNTIL => {
                if near_enemy_start(s, u) {
                    found.push(at(2, 0, u));
                } else if out_of_own_base(s, u) {
                    found.push(at(0, 0, u));
                }
            }
            _ => {}
        }
    }
    // The biggest fight, by the supply in it; a fight between workers still counts.
    let fighting: Vec<&Unit> = s.units.iter().filter(|u| u.fighting).collect();
    if let Some((u, score)) = densest(&fighting, FIGHT_RADIUS, |b| b.supply.max(1)) {
        found.push(at(3, score, u));
    }
    // The biggest group of one player's army.
    let army: Vec<&Unit> = s.units.iter().filter(|u| u.kind == Kind::Army).collect();
    for owner in 0..8 {
        let own: Vec<&Unit> = army.iter().filter(|u| u.owner == owner).copied().collect();
        if let Some((u, score)) = densest(&own, ARMY_RADIUS, |b| b.supply)
            && own.iter().filter(|b| distance(u.pos, b.pos) <= ARMY_RADIUS).count() > 1
        {
            found.push(at(1, score, u));
        }
    }
    found
}

/// What one video frame shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shot {
    /// Top-left corner of the view on the map.
    pub view: Xy,
    /// Players whose vision counts, one bit each; 0 shows everything.
    pub vision: u8,
    /// Game speed until the next video frame.
    pub ms_per_game_frame: i64,
}

pub struct Director {
    map_size: Xy,
    view_size: Xy,
    video_frame: u64,
    target: Option<Interest>,
    /// Video frame at which the current target was chosen.
    chosen_at: u64,
    /// Centre of the view.
    camera: (f64, f64),
    /// Rises while units fight and falls otherwise, in video frames; see `update`.
    combat: u64,
    last_fight_frame: i32,
    /// The player slots with units at the start.
    players: Vec<usize>,
    /// The player that counts as beaten, and the game frame since when.
    beaten: Option<(usize, i32)>,
}

impl Director {
    pub fn new(map_size: Xy, view_size: Xy, start: Xy) -> Director {
        Director {
            map_size,
            view_size,
            video_frame: 0,
            target: None,
            chosen_at: 0,
            camera: (start.x as f64, start.y as f64),
            combat: 0,
            last_fight_frame: 0,
            players: Vec::new(),
            beaten: None,
        }
    }

    pub fn update(&mut self, s: &Snapshot) -> Shot {
        self.video_frame += 1;
        if self.players.is_empty() {
            self.players = (0..8).filter(|&p| s.units.iter().any(|u| u.owner == p)).collect();
        }

        // The current target moves with its unit and ends when the unit is gone.
        if let Some(t) = &mut self.target {
            match s.units.iter().find(|u| u.key == t.anchor) {
                Some(u) => t.pos = u.pos,
                None => self.target = None,
            }
        }
        let best = interests(s)
            .into_iter()
            .max_by_key(|i| (i.priority, i.score));
        let held = self.video_frame - self.chosen_at;
        let switch = match (&self.target, &best) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(t), Some(b)) => {
                b.anchor != t.anchor
                    && (held >= MAX_HOLD || (held >= MIN_HOLD && b.priority > t.priority))
            }
        };
        if switch {
            self.target = best;
            self.chosen_at = self.video_frame;
        }

        if let Some(t) = &self.target {
            let (tx, ty) = (t.pos.x as f64, t.pos.y as f64);
            let (dx, dy) = (tx - self.camera.0, ty - self.camera.1);
            if (dx * dx + dy * dy).sqrt() > CUT_DISTANCE {
                self.camera = (tx, ty);
            } else {
                self.camera.0 += dx * EASE;
                self.camera.1 += dy * EASE;
            }
        }

        // A short skirmish does not slow the game down; a fight that goes on for a few seconds
        // does, and the game stays slow for a while after it.
        let fighting = s.units.iter().any(|u| u.fighting);
        if fighting {
            self.last_fight_frame = s.game_frame;
            self.combat += 2;
            if self.combat >= 4 * VIDEO_FPS {
                self.combat = 13 * VIDEO_FPS;
            }
        } else {
            self.combat = self.combat.saturating_sub(1);
        }
        let in_combat = self.combat > 3 * VIDEO_FPS;
        let priority = self.target.map_or(0, |t| t.priority);
        let decided = self.decided(s);
        let ms_per_game_frame = if decided {
            // The fights of a decided game still show, briefly.
            if in_combat { QUICK } else { SKIP }
        } else if s.game_frame < OPENING
            || s.game_frame - self.last_fight_frame > QUIET
        {
            SKIP
        } else if priority == 0 || !in_combat {
            QUICK
        } else {
            match priority {
                1 => BRISK,
                2 => SWIFT,
                5 => SLOW_MOTION,
                _ => NORMAL,
            }
        };

        let vision = match self.target {
            Some(t) if t.priority > 0 => 1 << t.owner,
            _ => 0,
        };
        let clamp = |centre: f64, view: i32, map: i32| {
            (centre as i32 - view / 2).clamp(0, (map - view).max(0))
        };
        Shot {
            view: Xy {
                x: clamp(self.camera.0, self.view_size.x, self.map_size.x),
                y: clamp(self.camera.1, self.view_size.y, self.map_size.y),
            },
            vision,
            ms_per_game_frame,
        }
    }
}

impl Director {
    /// Whether one side of a 1v1 has counted as beaten for long enough. Ends as soon as it no
    /// longer holds, so that a comeback plays at normal speed.
    fn decided(&mut self, s: &Snapshot) -> bool {
        let beaten = match self.players[..] {
            [a, b] if s.game_frame >= BEATEN_FROM => [(a, b), (b, a)]
                .into_iter()
                .find(|&(me, other)| is_beaten(&s.balance[me], &s.balance[other]))
                .map(|(me, _)| me),
            _ => None,
        };
        match (beaten, self.beaten) {
            (Some(p), Some((q, _))) if p == q => {}
            (Some(p), _) => self.beaten = Some((p, s.game_frame)),
            (None, _) => self.beaten = None,
        }
        self.beaten(s.game_frame).is_some()
    }

    /// The player slots with units at the start.
    pub fn players(&self) -> &[usize] {
        &self.players
    }

    /// The player that has counted as beaten for long enough, as of `game_frame`.
    pub fn beaten(&self, game_frame: i32) -> Option<usize> {
        self.beaten
            .filter(|&(_, since)| game_frame - since >= BEATEN_HOLD)
            .map(|(p, _)| p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAP: Xy = Xy { x: 4096, y: 4096 };
    const VIEW: Xy = Xy { x: 1280, y: 720 };

    fn unit(key: u32, owner: usize, x: i32, y: i32, kind: Kind, supply: i32, fighting: bool) -> Unit {
        Unit {
            key: UnitKey(key, 0),
            owner,
            pos: Xy { x, y },
            kind,
            supply,
            fighting,
        }
    }

    fn snapshot(game_frame: i32, units: Vec<Unit>) -> Snapshot {
        let mut start_locations = [None; 8];
        start_locations[0] = Some(Xy { x: 300, y: 300 });
        start_locations[1] = Some(Xy { x: 3800, y: 3800 });
        Snapshot {
            game_frame,
            units,
            start_locations,
            balance: [Balance::default(); 8],
        }
    }

    /// Two marines of player 0 standing together near (2000, 1000).
    fn army_group() -> Vec<Unit> {
        vec![
            unit(1, 0, 2000, 1000, Kind::Army, 2, false),
            unit(2, 0, 2040, 1000, Kind::Army, 2, false),
        ]
    }

    /// Player 1's zealots fight player 0's marines near (1000, 3000).
    fn fight() -> Vec<Unit> {
        vec![
            unit(10, 1, 1000, 3000, Kind::Army, 4, true),
            unit(11, 0, 1060, 3000, Kind::Army, 2, true),
        ]
    }

    /// Runs `frames` video frames on the same snapshot and returns the last shot.
    fn run(d: &mut Director, s: &Snapshot, frames: u64) -> Shot {
        let mut shot = d.update(s);
        for _ in 1..frames {
            shot = d.update(s);
        }
        shot
    }

    fn centre(shot: Shot) -> Xy {
        Xy {
            x: shot.view.x + VIEW.x / 2,
            y: shot.view.y + VIEW.y / 2,
        }
    }

    #[test]
    fn a_fight_beats_an_army_group() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 1000, y: 2900 });
        let units = [army_group(), fight()].concat();
        let shot = run(&mut d, &snapshot(5000, units), 90);
        assert!(distance(centre(shot), Xy { x: 1030, y: 3000 }) < 40);
        assert_ne!(shot.vision, 0);
    }

    #[test]
    fn the_bigger_fight_wins() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 2000, y: 2000 });
        let mut units = fight();
        units.extend([
            unit(20, 0, 3000, 1000, Kind::Army, 2, true),
            unit(21, 1, 3050, 1000, Kind::Army, 2, true),
            unit(22, 1, 3020, 1040, Kind::Army, 8, true),
        ]);
        let shot = run(&mut d, &snapshot(5000, units), 120);
        assert!(distance(centre(shot), Xy { x: 3020, y: 1020 }) < 60);
    }

    #[test]
    fn a_higher_priority_takes_over_only_after_the_minimum_hold() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 2000, y: 1000 });
        run(&mut d, &snapshot(5000, army_group()), 1);
        let with_fight = snapshot(5000, [army_group(), fight()].concat());
        run(&mut d, &with_fight, MIN_HOLD - 1);
        assert_eq!(d.target.unwrap().priority, 1);
        run(&mut d, &with_fight, 1);
        assert_eq!(d.target.unwrap().priority, 3);
    }

    #[test]
    fn the_same_priority_takes_over_only_after_the_maximum_hold() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 2000, y: 1000 });
        run(&mut d, &snapshot(5000, army_group()), 1);
        // Player 1's bigger group appears elsewhere.
        let mut units = army_group();
        units.extend([
            unit(30, 1, 3000, 3000, Kind::Army, 4, false),
            unit(31, 1, 3040, 3000, Kind::Army, 4, false),
        ]);
        let s = snapshot(5000, units);
        run(&mut d, &s, MAX_HOLD - 1);
        assert_eq!(d.target.unwrap().owner, 0);
        run(&mut d, &s, 1);
        assert_eq!(d.target.unwrap().owner, 1);
    }

    #[test]
    fn a_dead_target_is_dropped_at_once() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 1000, y: 3000 });
        run(&mut d, &snapshot(5000, fight()), 10);
        // The army group is a lower priority, but the fight's units are gone.
        run(&mut d, &snapshot(5000, army_group()), 1);
        assert_eq!(d.target.unwrap().priority, 1);
    }

    #[test]
    fn a_far_target_is_cut_to_and_a_near_one_panned_to() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 300, y: 300 });
        let shot = d.update(&snapshot(5000, fight()));
        assert!(distance(centre(shot), Xy { x: 1030, y: 3000 }) < 40);
        let mut d = Director::new(MAP, VIEW, Xy { x: 1000, y: 2700 });
        let shot = d.update(&snapshot(5000, fight()));
        assert!(centre(shot).y > 2700 && centre(shot).y < 2800);
    }

    #[test]
    fn the_view_stays_on_the_map() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 0, y: 0 });
        let shot = d.update(&snapshot(5000, vec![]));
        assert_eq!(shot.view, Xy { x: 0, y: 0 });
    }

    #[test]
    fn vision_is_everything_without_a_target_and_for_wandering_workers() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 300, y: 300 });
        assert_eq!(d.update(&snapshot(1000, vec![])).vision, 0);
        let worker = vec![unit(40, 0, 1000, 1000, Kind::Worker, 2, false)];
        assert_eq!(d.update(&snapshot(1000, worker)).vision, 0);
    }

    #[test]
    fn a_scouting_worker_at_the_enemy_base_shows_the_scout_s_vision() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 300, y: 300 });
        let scout = vec![unit(40, 0, 3700, 3700, Kind::Worker, 2, false)];
        let shot = d.update(&snapshot(3000, scout));
        assert_eq!(shot.vision, 1 << 0);
    }

    #[test]
    fn speed_skips_the_opening_and_quiet_times() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 300, y: 300 });
        assert_eq!(d.update(&snapshot(100, army_group())).ms_per_game_frame, SKIP);
        assert_eq!(d.update(&snapshot(OPENING + 1, army_group())).ms_per_game_frame, QUICK);
        assert_eq!(
            d.update(&snapshot(QUIET + 2, army_group())).ms_per_game_frame,
            SKIP
        );
    }

    #[test]
    fn a_fight_slows_down_only_when_it_lasts() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 1000, y: 3000 });
        let s = snapshot(5000, fight());
        // Under 3 s of fighting raises `combat` by 2 per video frame to just under the limit.
        assert_eq!(run(&mut d, &s, 3 * VIDEO_FPS / 2).ms_per_game_frame, QUICK);
        assert_eq!(run(&mut d, &s, 1).ms_per_game_frame, NORMAL);
        // After 4 s of fighting, it stays slow for a while after the fight ends.
        run(&mut d, &s, VIDEO_FPS / 2);
        let calm = snapshot(5100, army_group());
        assert_eq!(run(&mut d, &calm, 5 * VIDEO_FPS).ms_per_game_frame, BRISK);
    }

    #[test]
    fn a_falling_nuke_plays_in_slow_motion() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 1000, y: 3000 });
        let s = snapshot(5000, fight());
        run(&mut d, &s, 4 * VIDEO_FPS);
        let mut units = fight();
        units.push(unit(50, 0, 1200, 3000, Kind::FallingNuke, 0, false));
        let shot = run(&mut d, &snapshot(5000, units), MIN_HOLD + 1);
        assert_eq!(shot.ms_per_game_frame, SLOW_MOTION);
    }

    fn balance(workers: i32, army: i32, supply: i32) -> Balance {
        // Given in whole supply, stored in halves.
        Balance {
            workers,
            army: 2 * army,
            supply: 2 * supply,
        }
    }

    #[test]
    fn beaten_means_no_workers_or_far_behind_in_supply() {
        let strong = balance(30, 40, 90);
        assert!(is_beaten(&balance(0, 4, 4), &strong));
        // Without workers but with the bigger army, for example after an all-in.
        assert!(!is_beaten(&balance(0, 50, 50), &strong));
        assert!(is_beaten(&balance(10, 10, 22), &strong));
        assert!(!is_beaten(&balance(10, 10, 23), &strong));
        // 4:1 early in the game is not enough: the stronger side needs 40 supply.
        assert!(!is_beaten(&balance(5, 0, 5), &balance(30, 6, 39)));
    }

    /// Player 1 has nothing left but one worker-less zergling; player 0 a full army.
    fn decided_game(game_frame: i32, units: Vec<Unit>) -> Snapshot {
        let mut s = snapshot(game_frame, units);
        s.balance[0] = balance(30, 40, 90);
        s.balance[1] = balance(0, 1, 1);
        s
    }

    fn both_players() -> Vec<Unit> {
        let mut units = army_group();
        units.push(unit(20, 1, 3800, 3800, Kind::Army, 1, false));
        units
    }

    #[test]
    fn a_decided_game_skips_once_it_has_held_for_a_while() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 300, y: 300 });
        let start = BEATEN_FROM + 100;
        d.last_fight_frame = start;
        let speed = |d: &mut Director, frame| d.update(&decided_game(frame, both_players())).ms_per_game_frame;
        assert_eq!(speed(&mut d, start), QUICK);
        assert_eq!(speed(&mut d, start + BEATEN_HOLD - 1), QUICK);
        assert_eq!(speed(&mut d, start + BEATEN_HOLD), SKIP);
        // A comeback ends it at once.
        let mut s = decided_game(start + BEATEN_HOLD + 1, both_players());
        s.balance[1] = balance(12, 10, 30);
        assert_eq!(d.update(&s).ms_per_game_frame, QUICK);
    }

    #[test]
    fn a_decided_game_still_shows_fights_but_quickly() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 1000, y: 3000 });
        let start = BEATEN_FROM + 100;
        d.update(&decided_game(start, fight()));
        let shot = run(&mut d, &decided_game(start + BEATEN_HOLD, fight()), 4 * VIDEO_FPS);
        assert_eq!(shot.ms_per_game_frame, QUICK);
    }

    #[test]
    fn nothing_counts_as_beaten_before_three_minutes() {
        let mut d = Director::new(MAP, VIEW, Xy { x: 300, y: 300 });
        d.update(&decided_game(OPENING + 1, both_players()));
        let shot = d.update(&decided_game(BEATEN_FROM - 1, both_players()));
        assert_eq!(shot.ms_per_game_frame, QUICK);
    }
}
