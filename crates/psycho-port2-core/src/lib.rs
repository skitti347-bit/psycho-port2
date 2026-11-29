//! Core constants and shared state for psycho-port2.

/// Canonical name of the game executable inside a dump directory.
pub const GAME_EXE: &str = "game_scarlett_master.exe";

/// The law of the project: modest-hardware budget (MiB).
pub const TARGET_VRAM_MIB: u64 = 8 * 1024;
pub const TARGET_RAM_MIB: u64 = 16 * 1024;
