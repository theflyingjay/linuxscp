//! A check that an installed copy is complete and starts, for package tests.
//!
//! With `LINUXSCP_SELF_CHECK` set, the app starts as usual. Once its main
//! window is up it looks for everything it needs from its package and from
//! the system, prints one line per item, and quits. The exit status is 0
//! only if nothing is missing:
//!
//! ```text
//! $ LINUXSCP_SELF_CHECK=1 linuxscp
//! LinuxSCP 0.8.0 self-check
//! ok       ssh: /usr/bin/ssh
//! ok       askpass helper: /usr/bin/linuxscp-askpass
//! ok       translation zh_CN: /usr/share/locale/zh_CN/LC_MESSAGES/linuxscp.mo
//! ok       completion sound: /usr/share/linuxscp/sounds/success.mp3
//! ok       application icon: /usr/share/icons/hicolor/128x128/apps/io.github.theflyingjay.LinuxSCP.png
//! ok       main window: shown
//! self-check passed
//! ```
//!
//! Each line says where the thing was found, so a test can tell a file of
//! the package from one that happened to be lying around. Nothing here is
//! translated: the output is for scripts and build logs.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;

/// Set when the check found something missing; `main` makes it the exit
/// status.
static FAILED: AtomicBool = AtomicBool::new(false);

/// How long the window gets to come up before it is looked at.
const SETTLE: Duration = Duration::from_millis(1500);

/// One thing the app needs, and where it was found.
struct Item {
    name: String,
    found: Option<String>,
}

impl Item {
    fn new(name: impl Into<String>, found: Option<String>) -> Self {
        Self {
            name: name.into(),
            found,
        }
    }

    fn file(name: impl Into<String>, path: Option<PathBuf>) -> Self {
        Self::new(name, path.map(|path| path.display().to_string()))
    }
}

/// Whether this start is a self-check (`LINUXSCP_SELF_CHECK` set to anything
/// but nothing or `0`).
pub fn requested() -> bool {
    std::env::var_os("LINUXSCP_SELF_CHECK").is_some_and(|value| !value.is_empty() && value != "0")
}

/// Whether the check ran and found something missing.
pub fn failed() -> bool {
    FAILED.load(Ordering::Relaxed)
}

/// Check once `window` has had time to appear, print the result, and quit
/// the application.
pub fn schedule(window: &adw::ApplicationWindow) {
    let window = window.clone();
    glib::timeout_add_local_once(SETTLE, move || {
        let (text, passed) = report(env!("CARGO_PKG_VERSION"), &items(&window));
        print!("{text}");
        if !passed {
            FAILED.store(true, Ordering::Relaxed);
        }
        if let Some(application) = window.application() {
            application.quit();
        }
    });
}

/// Look for everything, in the order it is reported.
fn items(window: &adw::ApplicationWindow) -> Vec<Item> {
    let mut items = vec![
        Item::file("ssh", crate::app::which("ssh")),
        Item::file("askpass helper", linuxscp::ssh::askpass::helper_path()),
    ];
    let locale_dir = linuxscp::i18n::locale_dir();
    for (language, _) in linuxscp::i18n::AVAILABLE {
        // English is the text in the program itself.
        if language == "en" {
            continue;
        }
        let catalog = locale_dir
            .join(language)
            .join("LC_MESSAGES")
            .join(format!("{}.mo", linuxscp::i18n::DOMAIN));
        items.push(Item::file(
            format!("translation {language}"),
            catalog.is_file().then_some(catalog),
        ));
    }
    items.push(Item::file(
        "completion sound",
        crate::ui::notify::sound_path(),
    ));
    items.push(Item::new("application icon", application_icon(window)));
    items.push(Item::new(
        "main window",
        window.is_mapped().then(|| "shown".to_string()),
    ));
    items
}

/// Where the icon theme finds the application's icon, if it does.
fn application_icon(window: &adw::ApplicationWindow) -> Option<String> {
    let theme = gtk::IconTheme::for_display(&gtk::prelude::WidgetExt::display(window));
    if !theme.has_icon(crate::APP_ID) {
        return None;
    }
    let file = theme
        .lookup_icon(
            crate::APP_ID,
            &[],
            128,
            1,
            gtk::TextDirection::None,
            gtk::IconLookupFlags::empty(),
        )
        .file()
        .and_then(|file| file.path());
    Some(file.as_deref().map_or_else(
        || "in the icon theme".to_string(),
        |path: &Path| path.display().to_string(),
    ))
}

/// The lines to print, and whether everything was found.
fn report(version: &str, items: &[Item]) -> (String, bool) {
    let mut text = format!("LinuxSCP {version} self-check\n");
    let mut missing = 0;
    for item in items {
        match &item.found {
            Some(found) => text.push_str(&format!("ok       {}: {found}\n", item.name)),
            None => {
                missing += 1;
                text.push_str(&format!("MISSING  {}\n", item.name));
            }
        }
    }
    if missing == 0 {
        text.push_str("self-check passed\n");
    } else {
        text.push_str(&format!("self-check FAILED: {missing} missing\n"));
    }
    (text, missing == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_only_when_everything_was_found() {
        let found = [
            Item::file("ssh", Some(PathBuf::from("/usr/bin/ssh"))),
            Item::new("main window", Some("shown".into())),
        ];
        let (text, passed) = report("1.2.3", &found);
        assert!(passed);
        assert_eq!(
            text,
            "LinuxSCP 1.2.3 self-check\n\
             ok       ssh: /usr/bin/ssh\n\
             ok       main window: shown\n\
             self-check passed\n"
        );

        let one_missing = [
            Item::file("ssh", Some(PathBuf::from("/usr/bin/ssh"))),
            Item::file("completion sound", None),
            Item::new("main window", Some("shown".into())),
        ];
        let (text, passed) = report("1.2.3", &one_missing);
        assert!(!passed);
        assert_eq!(
            text,
            "LinuxSCP 1.2.3 self-check\n\
             ok       ssh: /usr/bin/ssh\n\
             MISSING  completion sound\n\
             ok       main window: shown\n\
             self-check FAILED: 1 missing\n"
        );
    }

    #[test]
    fn nothing_to_look_for_is_not_a_failure() {
        let (text, passed) = report("1.2.3", &[]);
        assert!(passed);
        assert!(text.ends_with("self-check passed\n"));
    }
}
