//! Steamserver-Downloader core library.
//! The GUI is intentionally kept separate from SteamCMD and filesystem backends.

pub mod app;
pub mod catalog;
pub mod catalog_source;
pub mod config;
pub mod credentials;
pub mod diagnostics;
pub mod fsutil;
pub mod i18n;
pub mod installer;
pub mod logging;
pub mod process;
pub mod shell;
pub mod steamapi;
pub mod steamcmd;
pub mod tasks;
pub mod tray;
pub mod updater;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const APP_NAME: &str = "Steamserver-Downloader";
