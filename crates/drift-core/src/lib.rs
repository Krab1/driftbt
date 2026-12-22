//! Engine-agnostic domain logic for Drift. No UI, no Tauri, no HTTP server.

pub mod background;
pub mod bandwidth;
pub mod engine;
pub mod fsmove;
pub mod errors;
pub mod events;
mod existing;
pub mod geoip;
pub mod guard;
pub mod ipfilter;
pub mod ipfilter_source;
pub mod jsonfile;
pub mod lock;
pub mod library;
pub mod manager;
pub mod model;
pub mod netctl;
pub mod off_limits;
pub mod open_args;
pub mod playlist;
pub mod plugins;
pub mod private_file;
pub mod queue;
pub mod rules;
pub mod schedule;
pub mod search;
pub mod service;
pub mod settings;
pub mod settings_check;
pub mod simulator;
pub mod stream;
pub mod ticker;
pub mod watch;
pub mod when_done;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
