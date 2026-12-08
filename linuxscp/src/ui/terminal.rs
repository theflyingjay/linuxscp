//! The embedded terminal docked under the panes.
//!
//! Linux only: it is a VTE widget, which is GTK4 and therefore not available
//! on macOS, where "Open Terminal Here" keeps launching the system terminal.
//! The ssh command is the same `ssh::terminal` builds for the external case,
//! so the connection settings and the starting directory are identical.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gio, glib};
use vte4::prelude::*;

use linuxscp::tr;

pub struct TerminalPane {
    pub root: gtk::Box,
    terminal: vte4::Terminal,
    title: gtk::Label,
    status: gtk::Label,
    /// True between spawning the child and its exiting; used to decide
    /// whether "Open Terminal Here" should focus or start a new shell.
    running: Rc<Cell<bool>>,
}

impl TerminalPane {
    pub fn new() -> Self {
        let terminal = vte4::Terminal::new();
        terminal.set_hexpand(true);
        terminal.set_vexpand(true);
        terminal.set_scrollback_lines(10_000);
        terminal.set_cursor_blink_mode(vte4::CursorBlinkMode::On);

        let title = gtk::Label::new(None);
        title.add_css_class("heading");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);

        let status = gtk::Label::new(None);
        status.add_css_class("dim-label");
        status.set_xalign(0.0);
        status.set_visible(false);

        let hide = gtk::Button::from_icon_name("pan-down-symbolic");
        hide.set_tooltip_text(Some(&tr!("Hide terminal")));
        hide.add_css_class("flat");

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.set_margin_start(8);
        header.set_margin_end(8);
        header.set_margin_top(4);
        header.set_margin_bottom(4);
        header.append(&title);
        header.append(&status);
        header.append(&hide);

        let scroller = gtk::ScrolledWindow::builder()
            .child(&terminal)
            .vexpand(true)
            .build();

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        root.append(&header);
        root.append(&scroller);
        hide.connect_clicked({
            let root = root.clone();
            move |_| root.set_visible(false)
        });

        let running = Rc::new(Cell::new(false));
        terminal.connect_child_exited({
            let status = status.clone();
            let running = running.clone();
            move |_, code| {
                status.set_text(&tr!("Process exited ({})", code));
                status.set_visible(true);
                running.set(false);
            }
        });

        Self {
            root,
            terminal,
            title,
            status,
            running,
        }
    }

    pub fn is_open(&self) -> bool {
        self.root.is_visible()
    }

    pub fn is_running(&self) -> bool {
        self.running.get()
    }

    pub fn focus(&self) {
        self.terminal.grab_focus();
    }

    /// Show the pane and run `argv` in it, at `cwd` when given (local panes;
    /// a remote shell changes directory on the server itself).
    pub fn show_for(&self, title: &str, argv: &[String], cwd: Option<&Path>) {
        self.title.set_text(title);
        self.status.set_visible(false);
        self.root.set_visible(true);
        self.terminal.reset(true, true);

        let args: Vec<&str> = argv.iter().map(String::as_str).collect();
        let cwd = cwd.and_then(|dir| dir.to_str().map(str::to_owned));
        let running = self.running.clone();
        running.set(true);
        self.terminal.spawn_async(
            vte4::PtyFlags::DEFAULT,
            cwd.as_deref(),
            &args,
            &[],
            glib::SpawnFlags::DEFAULT,
            || {},
            -1,
            None::<&gio::Cancellable>,
            move |result| {
                if let Err(err) = result {
                    eprintln!("linuxscp: could not start the terminal: {err}");
                    running.set(false);
                }
            },
        );
        self.terminal.grab_focus();
    }
}
