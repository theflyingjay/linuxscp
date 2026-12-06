//! The macOS application bundle: where a self-contained copy of the app
//! keeps its files.
//!
//! A Linux package installs into fixed places (`/usr/share/...`). A Mac app
//! is one folder that can sit anywhere, so its files are found from where
//! the program itself is:
//!
//! ```text
//! LinuxSCP.app/Contents/MacOS/linuxscp          the program
//! LinuxSCP.app/Contents/MacOS/linuxscp-askpass  its helper
//! LinuxSCP.app/Contents/Frameworks/             GTK and the other libraries
//! LinuxSCP.app/Contents/Resources/share/        what a package puts in /usr/share
//! LinuxSCP.app/Contents/Resources/lib/          GTK's loadable modules
//! ```
//!
//! `packaging/macos` builds that folder. Everywhere else, and for a program
//! run straight from the build tree, there is no bundle and nothing here
//! applies.

use std::path::{Path, PathBuf};

/// The bundle's `Resources` directory, if `exe` is the program of a bundle.
fn resources_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    if macos.file_name()? != "MacOS" || contents.file_name()? != "Contents" {
        return None;
    }
    Some(contents.join("Resources"))
}

/// The `Resources` directory of the bundle this program runs from.
fn resources() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    // Started through a symlink, the program is still where it really is.
    let exe = exe.canonicalize().unwrap_or(exe);
    resources_of(&exe).filter(|dir| dir.is_dir())
}

/// The bundle's `share` directory: the counterpart of `/usr/share`.
pub fn share_dir() -> Option<PathBuf> {
    resources().map(|dir| dir.join("share"))
}

/// What GTK and its libraries have to be told to use the files that came
/// in the bundle rather than look where they were built: variable names
/// and the paths they are set to.
#[cfg(any(target_os = "macos", test))]
fn gtk_environment(resources: &Path) -> Vec<(&'static str, PathBuf)> {
    vec![
        // Icon themes and everything else looked up through XDG.
        ("XDG_DATA_DIRS", resources.join("share")),
        // GTK's own settings schemas (the file chooser's, for one).
        (
            "GSETTINGS_SCHEMA_DIR",
            resources.join("share/glib-2.0/schemas"),
        ),
        // The image loaders, SVG among them, which the icons need.
        (
            "GDK_PIXBUF_MODULE_FILE",
            resources.join("lib/gdk-pixbuf-2.0/2.10.0/loaders.cache"),
        ),
        ("GTK_EXE_PREFIX", resources.to_path_buf()),
        ("GTK_DATA_PREFIX", resources.to_path_buf()),
    ]
}

/// Prepare the process for GTK on macOS. Call first thing in `main`,
/// before any thread exists.
///
/// Inside a bundle, GTK is pointed at the bundle's files. In every case,
/// GTK is told to draw in software unless the user chose a renderer: that
/// is the one way of drawing this app has been checked with on a Mac.
#[cfg(target_os = "macos")]
pub fn prepare_gtk() {
    // SAFETY: called at the start of `main`, while this is the only thread,
    // so nothing can read the environment while it changes.
    unsafe {
        if let Some(resources) = resources() {
            for (name, value) in gtk_environment(&resources) {
                std::env::set_var(name, value);
            }
        }
        if std::env::var_os("GSK_RENDERER").is_none() {
            std::env::set_var("GSK_RENDERER", "cairo");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_program_inside_contents_macos_has_resources() {
        assert_eq!(
            resources_of(Path::new(
                "/Applications/LinuxSCP.app/Contents/MacOS/linuxscp"
            )),
            Some(PathBuf::from(
                "/Applications/LinuxSCP.app/Contents/Resources"
            ))
        );
        // A build tree, a Linux package, a Homebrew prefix.
        assert_eq!(resources_of(Path::new("/src/target/debug/linuxscp")), None);
        assert_eq!(resources_of(Path::new("/usr/bin/linuxscp")), None);
        assert_eq!(
            resources_of(Path::new("/opt/homebrew/Contents/bin/linuxscp")),
            None
        );
        assert_eq!(resources_of(Path::new("linuxscp")), None);
    }

    #[test]
    fn gtk_is_pointed_at_the_bundle_only() {
        let resources = Path::new("/Applications/LinuxSCP.app/Contents/Resources");
        let environment = gtk_environment(resources);
        assert!(!environment.is_empty());
        for (name, value) in &environment {
            assert!(value.starts_with(resources), "{name} = {}", value.display());
        }
        let value = |name: &str| {
            environment
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(
            value("XDG_DATA_DIRS"),
            Some(resources.join("share")),
            "one directory, so nothing installed on the Mac is mixed in"
        );
    }
}
