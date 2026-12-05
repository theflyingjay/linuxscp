//! In-app text editor for ~/.ssh/config, opened from the site manager so
//! hosts can be added or fixed without leaving the app. It finds and
//! replaces text (see `find_bar`), shows where the cursor is, which is also
//! the way to a line by its number, and asks before it closes with edits
//! that were not saved.

use adw::prelude::*;
use gtk::glib;

use super::find_bar::{FindBar, icon_button};
use linuxscp::ssh::config::ssh_dir;
use linuxscp::tr;

/// Show the editor; `on_saved` runs after a successful write so the caller
/// can re-parse the host list.
pub fn show(parent: &impl IsA<gtk::Widget>, on_saved: impl Fn() + 'static) {
    let path = ssh_dir().join("config");
    let content = std::fs::read_to_string(&path).unwrap_or_default();

    let header = adw::HeaderBar::new();
    header.set_show_end_title_buttons(false);
    header.set_show_start_title_buttons(false);
    let title = adw::WindowTitle::new(&tr!("Edit SSH Config"), &path.to_string_lossy());
    header.set_title_widget(Some(&title));
    let cancel_btn = gtk::Button::with_label(&tr!("Cancel"));
    let save_btn = gtk::Button::with_label(&tr!("Save"));
    save_btn.add_css_class("suggested-action");
    let find_btn = icon_button("edit-find-symbolic", &tr!("Find (Ctrl+F)"));
    let replace_btn = icon_button(
        "edit-find-replace-symbolic",
        &tr!("Find and Replace (Ctrl+H)"),
    );
    header.pack_start(&cancel_btn);
    // Packed from the end inwards, which leaves Save outermost.
    header.pack_end(&save_btn);
    header.pack_end(&replace_btn);
    header.pack_end(&find_btn);

    let buffer = gtk::TextBuffer::new(None);
    buffer.set_text(&content);
    // Setting the text leaves the cursor after it. Start at the top, which
    // is what the view shows and what the position below should say.
    buffer.place_cursor(&buffer.start_iter());
    let view = gtk::TextView::builder()
        .buffer(&buffer)
        .monospace(true)
        .top_margin(10)
        .bottom_margin(10)
        .left_margin(12)
        .right_margin(12)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&view)
        .build();

    let find_bar = FindBar::new(&view);
    {
        let find_bar = find_bar.clone();
        find_btn.connect_clicked(move |_| find_bar.open(false));
    }
    {
        let find_bar = find_bar.clone();
        replace_btn.connect_clicked(move |_| find_bar.open(true));
    }

    let hint = gtk::Label::new(Some(&tr!(
        "Host blocks defined here appear in the host list and are used by \
         the system ssh — aliases, jump hosts, keys and all.",
    )));
    hint.add_css_class("caption");
    hint.add_css_class("dim-label");
    hint.set_wrap(true);
    hint.set_xalign(0.0);
    hint.set_hexpand(true);
    hint.set_margin_start(12);
    hint.set_margin_top(6);
    hint.set_margin_bottom(8);

    // Where the cursor is, in the corner under the text. It is also the
    // way to a line by its number, which is how ssh points at a mistake in
    // the config ("line 12: Bad configuration option").
    let position = gtk::Label::new(None);
    position.add_css_class("caption");
    position.add_css_class("numeric");
    let line_entry = gtk::Entry::builder()
        .placeholder_text(tr!("Line number"))
        .input_purpose(gtk::InputPurpose::Digits)
        .width_chars(8)
        .build();
    let go_btn = gtk::Button::with_label(&tr!("Go"));
    go_btn.add_css_class("suggested-action");
    let goto_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    goto_box.append(&line_entry);
    goto_box.append(&go_btn);
    let goto_popover = gtk::Popover::builder().child(&goto_box).build();
    let position_btn = gtk::MenuButton::builder()
        .child(&position)
        .popover(&goto_popover)
        .direction(gtk::ArrowType::Up)
        .tooltip_text(tr!("Go to Line (Ctrl+I)"))
        .valign(gtk::Align::Center)
        .margin_end(6)
        .build();
    position_btn.add_css_class("flat");

    let show_position = move |buffer: &gtk::TextBuffer| {
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        position.set_text(&tr!(
            "Ln {}, Col {}",
            cursor.line() + 1,
            cursor.line_offset() + 1
        ));
    };
    show_position(&buffer);
    buffer.connect_cursor_position_notify(show_position);

    {
        // Go to Line starts out empty each time it opens.
        let line_entry = line_entry.clone();
        goto_popover.connect_show(move |_| {
            line_entry.set_text("");
            line_entry.remove_css_class("error");
        });
    }
    {
        // However it closes, the keyboard goes back to the text. A popover
        // that pops down hands it to the button it belongs to, and does so
        // after saying that it closed: hence the wait.
        let view = view.clone();
        goto_popover.connect_closed(move |_| {
            let view = view.clone();
            glib::idle_add_local_once(move || {
                view.grab_focus();
            });
        });
    }
    line_entry.connect_changed(|entry| entry.remove_css_class("error"));
    let go_to_line = {
        let view = view.clone();
        let buffer = buffer.clone();
        let line_entry = line_entry.clone();
        move || {
            let Some(line) = parse_line_number(&line_entry.text()) else {
                line_entry.add_css_class("error");
                return;
            };
            // The buffer counts its lines from 0. A number past the last
            // line means the last line.
            let line = (line - 1).min(buffer.line_count() - 1);
            if let Some(start) = buffer.iter_at_line(line) {
                buffer.place_cursor(&start);
            }
            goto_popover.popdown();
            view.scroll_to_mark(&buffer.get_insert(), 0.25, false, 0.0, 0.0);
        }
    };
    {
        let go_to_line = go_to_line.clone();
        line_entry.connect_activate(move |_| go_to_line());
    }
    go_btn.connect_clicked(move |_| go_to_line());

    let status = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    status.append(&hint);
    status.append(&position_btn);

    let content_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content_box.append(&scroller);
    content_box.append(&status);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.add_top_bar(find_bar.widget());
    toolbar.set_content(Some(&content_box));

    // Shortcuts for the whole editor, wherever in it the keyboard is. They
    // run in the bubble phase, after the text and the fields have seen the
    // key: these are keys they have no use for, and an input method that
    // wants one of them gets it first.
    let shortcuts = gtk::ShortcutController::new();
    {
        let find_bar = find_bar.clone();
        add_shortcut(&shortcuts, "<Control>f", move || {
            find_bar.open(false);
            true
        });
    }
    {
        let find_bar = find_bar.clone();
        add_shortcut(&shortcuts, "<Control>h", move || {
            find_bar.open(true);
            true
        });
    }
    {
        let find_bar = find_bar.clone();
        add_shortcut(&shortcuts, "F3|<Control>g", move || {
            find_bar.find_next();
            true
        });
    }
    {
        let find_bar = find_bar.clone();
        add_shortcut(&shortcuts, "<Shift>F3|<Control><Shift>g", move || {
            find_bar.find_previous();
            true
        });
    }
    {
        let position_btn = position_btn.clone();
        add_shortcut(&shortcuts, "<Control>i", move || {
            position_btn.popup();
            true
        });
    }
    {
        // Escape closes the find bar first. With the bar closed the key is
        // not used here and goes on to the dialog, where it is the key to
        // close with.
        let find_bar = find_bar.clone();
        add_shortcut(&shortcuts, "Escape", move || {
            let open = find_bar.is_open();
            find_bar.close();
            open
        });
    }
    toolbar.add_controller(shortcuts);

    let dialog = adw::Dialog::builder()
        .title(tr!("Edit SSH Config"))
        .content_width(720)
        .content_height(560)
        .child(&toolbar)
        .build();

    // Closing asks first when there are edits that were not saved. With
    // `can-close` off, every way of closing the dialog comes here instead:
    // Cancel, Escape, and closing the window the dialog is in.
    dialog.set_can_close(false);
    {
        let buffer = buffer.clone();
        dialog.connect_close_attempt(move |dialog| {
            let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
            if text.as_str() == content {
                dialog.force_close();
                return;
            }
            let alert = adw::AlertDialog::builder()
                .heading(tr!("Discard Changes?"))
                .body(tr!(
                    "Changes to ~/.ssh/config that were not saved will be lost."
                ))
                .close_response("keep")
                .default_response("keep")
                .build();
            alert.add_response("keep", &tr!("Keep Editing"));
            alert.add_response("discard", &tr!("Discard"));
            alert.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
            let editor = dialog.clone();
            alert.connect_response(None, move |_, response| {
                if response == "discard" {
                    editor.force_close();
                }
            });
            alert.present(Some(dialog));
        });
    }
    {
        let dialog = dialog.clone();
        cancel_btn.connect_clicked(move |_| {
            dialog.close();
        });
    }
    {
        let dialog = dialog.clone();
        let parent = parent.clone().upcast::<gtk::Widget>();
        save_btn.connect_clicked(move |_| {
            let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
            match write_config(&path, text.as_str()) {
                Ok(()) => {
                    on_saved();
                    dialog.force_close();
                }
                Err(err) => {
                    let alert = adw::AlertDialog::builder()
                        .heading(tr!("Could Not Save"))
                        .body(format!("{err}"))
                        .build();
                    alert.add_response("ok", &tr!("OK"));
                    alert.present(Some(&parent));
                }
            }
        });
    }

    dialog.present(Some(parent));
    view.grab_focus();
}

/// Add a keyboard shortcut to `controller`. `trigger` is written the way
/// `gtk::ShortcutTrigger::parse_string` reads it. `action` returns whether
/// it used the key; a key it did not use goes on to whoever is next.
fn add_shortcut(
    controller: &gtk::ShortcutController,
    trigger: &str,
    action: impl Fn() -> bool + 'static,
) {
    let trigger = gtk::ShortcutTrigger::parse_string(trigger);
    debug_assert!(trigger.is_some(), "not a shortcut trigger");
    let action = gtk::CallbackAction::new(move |_, _| {
        if action() {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    controller.add_shortcut(gtk::Shortcut::new(trigger, Some(action)));
}

/// The line number typed into Go to Line, counted from 1, if it is one.
/// A number too large to hold is still a line past the end, so it comes
/// back as the largest there is.
fn parse_line_number(text: &str) -> Option<i32> {
    let digits = text.trim();
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let line = digits.parse::<i32>().unwrap_or(i32::MAX);
    (line >= 1).then_some(line)
}

/// Write the config, creating ~/.ssh (0700) and the file (0600) when they
/// do not exist yet, and preserving the mode when they do.
fn write_config(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    if let Some(dir) = path.parent().filter(|dir| !dir.exists()) {
        std::fs::DirBuilder::new().mode(0o700).create(dir)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_line_number;

    #[test]
    fn line_numbers_are_whole_numbers_from_one() {
        assert_eq!(parse_line_number("12"), Some(12));
        assert_eq!(parse_line_number(" 12 \n"), Some(12));
        assert_eq!(parse_line_number("007"), Some(7));
        assert_eq!(parse_line_number("1"), Some(1));
        // There is no line 0, and nothing else is a line number either.
        assert_eq!(parse_line_number("0"), None);
        assert_eq!(parse_line_number("000"), None);
        assert_eq!(parse_line_number(""), None);
        assert_eq!(parse_line_number("   "), None);
        assert_eq!(parse_line_number("-3"), None);
        assert_eq!(parse_line_number("+3"), None);
        assert_eq!(parse_line_number("12a"), None);
        assert_eq!(parse_line_number("1 2"), None);
        assert_eq!(parse_line_number("1.5"), None);
    }

    #[test]
    fn a_number_too_large_to_hold_is_a_line_past_the_end() {
        assert_eq!(parse_line_number("2147483647"), Some(i32::MAX));
        assert_eq!(parse_line_number("2147483648"), Some(i32::MAX));
        assert_eq!(
            parse_line_number("99999999999999999999999999"),
            Some(i32::MAX)
        );
    }
}
