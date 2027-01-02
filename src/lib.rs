//! Rustty is a performance-focused CLI for LLMs.
//!
//! The terminal is written in Rust for Linux and macOS (Apple Silicon). The
//! cell grid is drawn on the GPU (Vulkan on Linux, Metal on macOS): glyphs
//! stay in VRAM, the parser stays off the present path, and only dirty rows
//! are uploaded. On Linux, scrollback is staged for the Intel NPU.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("Rustty supports Linux and macOS");

#[cfg(target_os = "linux")]
mod activate;
pub mod activity;
pub mod agent;
pub mod app;
#[cfg(target_os = "linux")]
mod blur;
pub mod cell;
mod clipboard;
pub mod color;
pub mod confirm;
pub mod copy;
pub mod desktop;
#[cfg(target_os = "linux")]
mod dnd;
pub mod font;
mod ft;
pub mod gpu;
mod graphics;
pub mod input;
pub mod keymap;
pub mod limits;
#[cfg(target_os = "macos")]
mod macos;
pub mod menu;
#[cfg(target_os = "linux")]
mod notify;
pub mod npu;
pub mod openwith;
pub mod pty;
pub mod remote;
#[cfg(target_os = "linux")]
mod scope;
pub mod search;
pub mod session;
pub mod settings;
pub mod simd;
pub mod tabs;
pub mod term;
pub mod titlebar;
pub mod voice;

pub use cell::{Cell, BOLD, DIM, ITALIC, REVERSE, SPACER, UNDERLINE, WIDE};
pub use term::Term;
