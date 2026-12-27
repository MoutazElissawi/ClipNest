//! ClipNest, Rust rewrite. The recorder host comes first; the Slint app follows.
#![recursion_limit = "256"] // json! of the 49 default settings
pub mod audio;
pub mod autostart;
pub mod catalog;
pub mod client;
pub mod config;
pub mod editor;
pub mod engine;
pub mod fullscreen;
pub mod host;
pub mod hotkeys;
pub mod icons;
pub mod join;
pub mod library;
pub mod media;
pub mod obs;
pub mod playback;
pub mod player;
pub mod process;
pub mod replay;
pub mod runtime;
pub mod system_events;
pub mod tasks;
pub mod theme;
pub mod toast;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
