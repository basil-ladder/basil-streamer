pub mod announcer;
pub mod bets;
pub mod bot;
pub mod camera;
pub mod chat;
pub mod game;
pub mod music;
pub mod overlay;
pub mod picture;
pub mod queue;
pub mod relay;
pub mod stream;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;
