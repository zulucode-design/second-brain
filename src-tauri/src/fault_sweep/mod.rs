//! What is left behind when a file step of a command fails, or the app dies in it.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod cases;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod libc_hooks;
mod registry;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod sweep;
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub use sweep::interrupt;
