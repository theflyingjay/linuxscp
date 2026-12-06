//! Whether the app runs inside a Flatpak sandbox.
//!
//! In the sandbox the app sees its own files and the home folder, and runs
//! the `ssh` that comes with its runtime. It cannot see or start the
//! programs of the system it is installed on, so the few things that need
//! one are done differently there, or are not offered:
//!
//! - "Open Terminal Here" needs a terminal emulator, which there is none of.
//! - A file is opened for editing by asking the desktop to open it, where
//!   outside the sandbox the app starts the text editor itself.

use std::path::Path;
use std::sync::OnceLock;

/// The file Flatpak puts at the root of every sandbox.
const FLATPAK_INFO: &str = "/.flatpak-info";

/// True when running as a Flatpak.
pub fn is_flatpak() -> bool {
    static FLATPAK: OnceLock<bool> = OnceLock::new();
    *FLATPAK.get_or_init(|| Path::new(FLATPAK_INFO).exists())
}
