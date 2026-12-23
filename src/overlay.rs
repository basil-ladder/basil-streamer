//! The information drawn over the game: clock and speed, the players, and what is in production.
use crate::camera::Shot;
use crate::picture::{HEIGHT, OverlayFrame, TextureChange, WIDTH};
use bw_formats::game_data::DataFiles;
use bw_render::Graphics;
use bw_sim::state::Sim;
use bw_types::map::{CONTROLLER_COMPUTER_GAME, CONTROLLER_OCCUPIED};
use egui::epaint::textures::TextureFilter;
use egui::epaint::{ImageData, Primitive};
use std::collections::VecDeque;

const MS_PER_GAME_FRAME: i32 = 42;
/// APM counts the commands of the last 10 seconds of game time.
const APM_WINDOW: i32 = 10_000 / MS_PER_GAME_FRAME;
const PRODUCTION_ROWS: usize = 12;
const BACKGROUND: egui::Color32 = egui::Color32::from_black_alpha(190);

/// The egui context for the whole stream. One context keeps the drawing thread's textures in
/// step across games.
pub fn context() -> egui::Context {
    let ctx = egui::Context::default();
    ctx.set_visuals(egui::Visuals::dark());
    ctx.global_style_mut(|style| {
        for font in style.text_styles.values_mut() {
            font.size *= 1.2;
        }
        // egui lays a box out in its size from the frame before, so wrapped text would keep a box
        // as narrow as its shortest content ever was.
        style.wrap_mode = Some(egui::TextWrapMode::Extend);
    });
    ctx
}

/// What the overlay shows besides the game.
#[derive(Default)]
pub struct Extras {
    /// The games after this one, one line each.
    pub next_games: Vec<String>,
    /// Where viewers can download the replay; set after the game.
    pub link: Option<String>,
    /// Set after the game, for the result panel.
    pub ending: Option<Ending>,
}

#[derive(Clone, Copy)]
pub enum Ending {
    /// The player slot that won.
    Winner(usize),
    /// The replay ends without a clear winner.
    GameOver,
    TimeLimit,
}

pub struct Hud {
    ctx: egui::Context,
    icons: bw_hud::Icons,
    text: bw_hud::Text,
    names: Vec<String>,
    /// Player slots that play: not empty, no observer.
    players: Vec<usize>,
    /// Command counts per player at recent game frames, oldest first.
    commands: VecDeque<(i32, [u32; 12])>,
}

impl Hud {
    /// Call at the start of the replay: players are those with units on the map.
    pub fn new(
        ctx: &egui::Context,
        files: &DataFiles,
        sim: &Sim,
        gfx: &Graphics,
        names: Vec<String>,
    ) -> Hud {
        let players = (0..8)
            .filter(|&p| {
                let controller = sim.players[p].controller;
                (controller == CONTROLLER_OCCUPIED || controller == CONTROLLER_COMPUTER_GAME)
                    && !sim.player_units[p].to_vec(&sim.player_unit_links).is_empty()
            })
            .collect();
        Hud {
            icons: bw_hud::Icons::new(ctx, sim, gfx),
            ctx: ctx.clone(),
            text: bw_hud::Text::new(files),
            names,
            players,
            commands: VecDeque::new(),
        }
    }

    pub fn frame(&mut self, sim: &Sim, gfx: &Graphics, shot: &Shot, extras: &Extras) -> OverlayFrame {
        self.commands
            .push_back((sim.current_frame, sim.action_st.command_counts));
        while self
            .commands
            .get(1)
            .is_some_and(|c| c.0 <= sim.current_frame - APM_WINDOW)
        {
            self.commands.pop_front();
        }
        let ctx = self.ctx.clone();
        let out = ctx.run_ui(screen(), |ui| {
            // The game stands still under the result, so a speed would be wrong.
            self.clock(ui.ctx(), sim, shot, extras.ending.is_none());
            self.player_table(ui.ctx(), sim, gfx, shot);
            self.production(ui.ctx(), sim, gfx);
            next_games(ui.ctx(), &extras.next_games);
            if let Some(ending) = extras.ending {
                self.ending(ui.ctx(), sim, gfx, ending);
            }
            if let Some(link) = &extras.link {
                egui::Area::new(egui::Id::unique("link"))
                    .pivot(egui::Align2::LEFT_BOTTOM)
                    .fixed_pos(egui::pos2(8.0, HEIGHT as f32 - 8.0))
                    .show(ui.ctx(), |ui| {
                        panel().show(ui, |ui| ui.small(format!("Replay: {link}")));
                    });
            }
        });
        finish(&ctx, out)
    }

    fn ending(&self, ctx: &egui::Context, sim: &Sim, gfx: &Graphics, ending: Ending) {
        let seconds = sim.current_frame * MS_PER_GAME_FRAME / 1000;
        egui::Area::new(egui::Id::unique("ending"))
            .pivot(egui::Align2::CENTER_CENTER)
            .fixed_pos(egui::pos2(WIDTH as f32 / 2.0, HEIGHT as f32 / 2.0))
            .show(ctx, |ui| {
                panel().inner_margin(24.0).show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        let big = |text: &str, color| egui::RichText::new(text).size(40.0).color(color);
                        match ending {
                            Ending::Winner(p) => {
                                ui.horizontal(|ui| {
                                    let name = self.names.get(p).map_or("", |n| n.as_str());
                                    ui.label(big(name, bw_hud::player_color(sim, gfx, p)).strong());
                                    ui.label(big("wins", egui::Color32::WHITE));
                                });
                            }
                            Ending::GameOver => {
                                ui.label(big("Game over", egui::Color32::WHITE));
                            }
                            Ending::TimeLimit => {
                                ui.label(big("Time limit reached", egui::Color32::WHITE));
                            }
                        }
                        ui.label(
                            egui::RichText::new(format!(
                                "Game time {}:{:02}",
                                seconds / 60,
                                seconds % 60
                            ))
                            .size(20.0),
                        );
                    });
                });
            });
    }

    fn apm(&self, p: usize) -> u32 {
        let (Some(old), Some(now)) = (self.commands.front(), self.commands.back()) else {
            return 0;
        };
        let frames = now.0 - old.0;
        if frames <= 0 {
            return 0;
        }
        let commands = now.1[p] - old.1[p];
        (commands as f64 * 60_000.0 / MS_PER_GAME_FRAME as f64 / frames as f64) as u32
    }

    /// Game time, what the stream shows, and how much faster than normal the game plays.
    fn clock(&self, ctx: &egui::Context, sim: &Sim, shot: &Shot, show_speed: bool) {
        let seconds = sim.current_frame * MS_PER_GAME_FRAME / 1000;
        egui::Area::new(egui::Id::unique("clock"))
            .fixed_pos(egui::pos2(8.0, 8.0))
            .show(ctx, |ui| {
                panel().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("{:02}:{:02}", seconds / 60, seconds % 60))
                                .monospace()
                                .size(26.0)
                                .color(egui::Color32::WHITE),
                        );
                        let speed = MS_PER_GAME_FRAME as f64 / shot.ms_per_game_frame as f64;
                        // Keeps its space while hidden, so the title does not move.
                        ui.add_visible(
                            show_speed && shot.ms_per_game_frame != MS_PER_GAME_FRAME as i64,
                            egui::Label::new(
                                egui::RichText::new(format!("×{speed:.1}"))
                                    .size(20.0)
                                    .color(egui::Color32::from_rgb(255, 190, 40)),
                            ),
                        );
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.label(
                                egui::RichText::new("AI bots playing StarCraft")
                                    .strong()
                                    .color(egui::Color32::WHITE),
                            );
                            // Without "www." the site does not answer.
                            ui.small("www.basil-ladder.net");
                        });
                    });
                });
            });
    }

    fn player_table(&self, ctx: &egui::Context, sim: &Sim, gfx: &Graphics, shot: &Shot) {
        egui::Area::new(egui::Id::unique("players"))
            .pivot(egui::Align2::RIGHT_TOP)
            .fixed_pos(egui::pos2(WIDTH as f32 - 8.0, 8.0))
            .show(ctx, |ui| {
                panel().show(ui, |ui| {
                    egui::Grid::new("player grid")
                        .spacing([10.0, 4.0])
                        .show(ui, |ui| {
                            for &p in &self.players {
                                vision_mark(ui, shot.vision & (1 << p) != 0);
                                let name = self.names.get(p).map_or("", |n| n.as_str());
                                bw_hud::player_cells(
                                    ui,
                                    sim,
                                    gfx,
                                    &self.icons,
                                    p,
                                    name,
                                    Some(self.apm(p)),
                                );
                                ui.horizontal(|ui| {
                                    ui.small("army");
                                    ui.label(
                                        egui::RichText::new(format!("{:>3}", army_supply(sim, p)))
                                            .monospace(),
                                    );
                                });
                                ui.end_row();
                            }
                        });
                });
            });
    }

    /// What finishes next, for all players together.
    fn production(&self, ctx: &egui::Context, sim: &Sim, gfx: &Graphics) {
        let mut rows: Vec<(usize, bw_hud::Production)> = self
            .players
            .iter()
            .flat_map(|&p| {
                bw_hud::in_production(sim, &self.text, p)
                    .into_iter()
                    .map(move |b| (p, b))
            })
            .collect();
        if rows.is_empty() {
            return;
        }
        rows.sort_by_key(|(_, b)| b.frames_left);
        rows.truncate(PRODUCTION_ROWS);
        egui::Area::new(egui::Id::unique("production"))
            .fixed_pos(egui::pos2(8.0, 64.0))
            .show(ctx, |ui| {
                panel().show(ui, |ui| {
                    egui::Grid::new("production grid")
                        .spacing([6.0, 2.0])
                        .show(ui, |ui| {
                            for (p, b) in &rows {
                                let seconds = (b.frames_left * MS_PER_GAME_FRAME + 999) / 1000;
                                ui.label(
                                    egui::RichText::new(format!("{seconds:>3}s")).monospace(),
                                );
                                match self.icons.commands.get(b.icon) {
                                    Some(Some(t)) => {
                                        ui.add(egui::Image::new((t.id(), egui::vec2(20.0, 20.0))));
                                    }
                                    _ => {
                                        ui.label("");
                                    }
                                }
                                // The race is clear from the player's colour and the icon.
                                let name = ["Zerg ", "Terran ", "Protoss "]
                                    .iter()
                                    .find_map(|race| b.name.strip_prefix(race))
                                    .unwrap_or(&b.name);
                                let name = match b.level {
                                    Some(level) => format!("{name} {level}"),
                                    None => name.to_string(),
                                };
                                ui.label(
                                    egui::RichText::new(name)
                                        .color(bw_hud::player_color(sim, gfx, *p)),
                                );
                                ui.end_row();
                            }
                        });
                });
            });
    }
}

fn panel() -> egui::Frame {
    egui::Frame::new()
        .fill(BACKGROUND)
        .corner_radius(6.0)
        .inner_margin(6.0)
}

/// A filled dot while the view shows this player's vision.
fn vision_mark(ui: &mut egui::Ui, on: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
    if on {
        ui.painter()
            .circle_filled(rect.center(), 4.5, egui::Color32::WHITE);
    } else {
        ui.painter().circle_stroke(
            rect.center(),
            4.5,
            egui::Stroke::new(1.0, egui::Color32::from_gray(110)),
        );
    }
}

/// Supply of the player's finished units that fight, in whole units.
fn army_supply(sim: &Sim, p: usize) -> i32 {
    sim.player_units[p]
        .to_vec(&sim.player_unit_links)
        .into_iter()
        .filter(|&u| {
            let t = sim.units[u].unit_type;
            sim.u_completed(u) && !sim.ut_worker(t) && !sim.ut_building(t)
        })
        .map(|u| sim.unit_types[sim.units[u].unit_type as usize].supply_required.0)
        .sum::<i32>()
        / 2
}

/// The picture between games: `lines` in the middle of a black screen, the first one large.
pub fn title_card(ctx: &egui::Context, lines: &[String], upcoming: &[String]) -> OverlayFrame {
    let out = ctx.run_ui(screen(), |ui| {
        egui::Area::new(egui::Id::unique("title"))
            .pivot(egui::Align2::CENTER_CENTER)
            .fixed_pos(egui::pos2(WIDTH as f32 / 2.0, HEIGHT as f32 / 2.0))
            .show(ui.ctx(), |ui| {
                ui.vertical_centered(|ui| {
                    for (i, line) in lines.iter().enumerate() {
                        let size = if i == 0 { 40.0 } else { 26.0 };
                        ui.label(
                            egui::RichText::new(line)
                                .size(size)
                                .color(egui::Color32::WHITE),
                        );
                    }
                });
            });
        next_games(ui.ctx(), upcoming);
    });
    finish(ctx, out)
}

fn next_games(ctx: &egui::Context, games: &[String]) {
    if games.is_empty() {
        return;
    }
    egui::Area::new(egui::Id::unique("next games"))
        .pivot(egui::Align2::RIGHT_BOTTOM)
        .fixed_pos(egui::pos2(WIDTH as f32 - 8.0, HEIGHT as f32 - 8.0))
        .show(ctx, |ui| {
            panel().show(ui, |ui| {
                ui.small("Next games");
                for game in games {
                    ui.label(game);
                }
            });
        });
}

fn screen() -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(WIDTH as f32, HEIGHT as f32),
        )),
        ..Default::default()
    }
}

/// Turns egui's output into what the drawing thread needs.
fn finish(ctx: &egui::Context, mut out: egui::FullOutput) -> OverlayFrame {
    let mut textures = Vec::new();
    for (id, deltas) in std::mem::take(&mut out.textures_delta.set) {
        for delta in deltas {
            let ImageData::Color(image) = &delta.image;
            textures.push(TextureChange {
                id,
                pos: delta.pos,
                size: image.size,
                pixels: image.pixels.clone(),
                nearest: delta.options.magnification == TextureFilter::Nearest,
            });
        }
    }
    let freed = std::mem::take(&mut out.textures_delta.free)
        .into_iter()
        .collect();
    let meshes = ctx
        .tessellate(std::mem::take(&mut out.shapes), out.pixels_per_point)
        .into_iter()
        .filter_map(|p| match p.primitive {
            Primitive::Mesh(mesh) => Some((p.clip_rect, mesh)),
            Primitive::Callback(_) => None,
        })
        .collect();
    OverlayFrame {
        textures,
        meshes,
        freed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_games_width(ctx: &egui::Context, games: &[String]) -> f32 {
        title_card(ctx, &[], games);
        ctx.memory(|m| m.area_rect(egui::Id::unique("next games")))
            .unwrap()
            .width()
    }

    /// egui lays a box out in its size from the frame before; longer text must still widen it.
    #[test]
    fn boxes_grow_after_short_text() {
        let long = vec!["Hao Pan (T) vs XIAOYICOG2019 (T) on | iCCup | Fighting Spirit 1.3".to_string()];
        let fresh = next_games_width(&context(), &long);
        let ctx = context();
        next_games_width(&ctx, &["A vs B".to_string()]);
        next_games_width(&ctx, &long);
        assert_eq!(next_games_width(&ctx, &long), fresh);
    }
}
