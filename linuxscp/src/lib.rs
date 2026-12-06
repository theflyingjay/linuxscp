//! LinuxSCP core: SSH transport, remote file operations and the transfer
//! engine. The GTK UI lives in the binary; everything here is UI-free and
//! testable.

pub mod bundle;
pub mod fsops;
pub mod i18n;
pub mod remote;
pub mod runtime;
pub mod sandbox;
// Saved passwords: the Secret Service everywhere but on macOS, which has
// its keychain instead. Both files offer the same `set`, `get` and `delete`.
#[cfg(not(target_os = "macos"))]
pub mod secrets;
#[cfg(target_os = "macos")]
#[path = "secrets_macos.rs"]
pub mod secrets;
pub mod sessions;
pub mod settings;
pub mod ssh;
pub mod transfers;
pub mod types;
