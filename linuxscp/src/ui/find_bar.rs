//! Find and Find & Replace for a text view: a bar that slides open above
//! the text, with a find row and, in replace mode, a replace row under it.
//!
//! The search is for literal text, ignoring case unless Match case is on.
//! Every match is highlighted, the one the search stands on more strongly.
//! That one is also selected in the text, so it can be typed over or
//! copied, but the search does not depend on it staying selected (see
//! `current_match`).
//!
//! Finding the matches is plain Rust over the buffer's text (`find_matches`
//! and its neighbours at the end of this file), which keeps it testable
//! without a display. The bar turns the offsets it gets from there into
//! highlights and selections.
//!
//! Keys the bar handles itself, while the keyboard is in it: Enter and
//! Shift+Enter (also Ctrl+G and Ctrl+Shift+G) in the find field go to the
//! next and the previous match, Escape there closes the bar, and Enter in
//! the replace field replaces. Shortcuts that have to work from the text as
//! well are for whoever shows the bar to add.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, glib};

use linuxscp::tr;

/// A stretch of the text as character offsets into the buffer: where it
/// starts, and where it ends (one past its last character). A match is one,
/// and so is the selection.
type Span = (i32, i32);

/// The highlight behind every match, and the stronger one behind the match
/// the search stands on. Both are translucent: the text keeps the colour
/// the theme gives it and stays legible on a light and on a dark background.
const MATCH_COLOR: gdk::RGBA = gdk::RGBA::new(0.96, 0.83, 0.18, 0.35);
const CURRENT_COLOR: gdk::RGBA = gdk::RGBA::new(1.0, 0.47, 0.0, 0.55);

/// Space between the widgets of the bar, in both directions.
const SPACING: i32 = 6;

pub struct FindBar {
    /// What the caller places above the text; slides open and shut.
    root: gtk::Revealer,
    view: gtk::TextView,
    buffer: gtk::TextBuffer,
    find_entry: gtk::SearchEntry,
    replace_entry: gtk::Entry,
    /// The Replace and Replace All buttons, shown along with `replace_entry`.
    replace_actions: gtk::Box,
    /// "3 of 12", "12 results", "No results".
    count: gtk::Label,
    match_case: gtk::ToggleButton,
    /// Previous, Next, Replace and Replace All: of no use without a match.
    match_buttons: [gtk::Button; 4],
    match_tag: gtk::TextTag,
    current_tag: gtk::TextTag,
    /// The matches of the last search, in the order they occur in the text.
    /// Kept up to date while the bar is open; empty while it is closed.
    matches: RefCell<Vec<Span>>,
    /// Set while a replace edits the buffer, which is then searched once
    /// when it is done rather than after each of its changes.
    replacing: Cell<bool>,
}

impl FindBar {
    /// Build the bar for `view`. It starts out closed; [`Self::widget`] is
    /// for the caller to place above the text.
    pub fn new(view: &gtk::TextView) -> Rc<Self> {
        let buffer = view.buffer();

        let find_entry = gtk::SearchEntry::builder()
            .placeholder_text(tr!("Find"))
            .hexpand(true)
            .build();
        find_entry.update_property(&[gtk::accessible::Property::Label(&tr!("Find"))]);
        let replace_entry = gtk::Entry::builder()
            .placeholder_text(tr!("Replace with"))
            .hexpand(true)
            .build();
        replace_entry.update_property(&[gtk::accessible::Property::Label(&tr!("Replace with"))]);

        // Right-aligned and of a steady width, so the find field does not
        // change size whenever the count does.
        let count = gtk::Label::builder().xalign(1.0).width_chars(10).build();
        count.add_css_class("dim-label");
        count.add_css_class("numeric");

        let previous = icon_button("go-up-symbolic", &tr!("Previous match"));
        let next = icon_button("go-down-symbolic", &tr!("Next match"));
        let steps = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        steps.add_css_class("linked");
        steps.append(&previous);
        steps.append(&next);

        let match_case = gtk::ToggleButton::with_label("Aa");
        match_case.set_tooltip_text(Some(&tr!("Match case")));
        match_case.update_property(&[gtk::accessible::Property::Label(&tr!("Match case"))]);

        let close = icon_button("window-close-symbolic", &tr!("Close"));
        close.add_css_class("flat");

        let replace = gtk::Button::with_label(&tr!("Replace"));
        let replace_all = gtk::Button::with_label(&tr!("Replace All"));

        // Two columns rather than two rows, so that Tab goes from the find
        // field straight to the replace field. Both columns are homogeneous
        // and as tall as the bar, which keeps their rows level.
        let entries = gtk::Box::new(gtk::Orientation::Vertical, SPACING);
        entries.set_homogeneous(true);
        entries.set_hexpand(true);
        entries.append(&find_entry);
        entries.append(&replace_entry);

        let find_actions = gtk::Box::new(gtk::Orientation::Horizontal, SPACING);
        find_actions.append(&count);
        find_actions.append(&steps);
        find_actions.append(&match_case);
        find_actions.append(&close);
        let replace_actions = gtk::Box::new(gtk::Orientation::Horizontal, SPACING);
        replace_actions.append(&replace);
        replace_actions.append(&replace_all);
        let actions = gtk::Box::new(gtk::Orientation::Vertical, SPACING);
        actions.set_homogeneous(true);
        actions.append(&find_actions);
        actions.append(&replace_actions);

        let content = gtk::Box::new(gtk::Orientation::Horizontal, SPACING);
        content.set_margin_start(12);
        content.set_margin_end(6);
        content.set_margin_bottom(8);
        content.append(&entries);
        content.append(&actions);

        let root = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .child(&content)
            .build();

        // Added in this order: where both apply, the later tag wins.
        let match_tag = gtk::TextTag::builder()
            .background_rgba(&MATCH_COLOR)
            .build();
        let current_tag = gtk::TextTag::builder()
            .background_rgba(&CURRENT_COLOR)
            .build();
        let tags = buffer.tag_table();
        tags.add(&match_tag);
        tags.add(&current_tag);

        let this = Rc::new(Self {
            root,
            view: view.clone(),
            buffer,
            find_entry,
            replace_entry,
            replace_actions,
            count,
            match_case,
            match_buttons: [
                previous.clone(),
                next.clone(),
                replace.clone(),
                replace_all.clone(),
            ],
            match_tag,
            current_tag,
            matches: RefCell::new(Vec::new()),
            replacing: Cell::new(false),
        });

        this.find_entry
            .connect_changed(this.handler(Self::query_changed));
        this.match_case
            .connect_toggled(this.handler(Self::query_changed));
        this.find_entry
            .connect_activate(this.handler(|bar| bar.step(true)));
        this.find_entry
            .connect_next_match(this.handler(|bar| bar.step(true)));
        this.find_entry
            .connect_previous_match(this.handler(|bar| bar.step(false)));
        this.find_entry
            .connect_stop_search(this.handler(Self::close));
        this.replace_entry
            .connect_activate(this.handler(Self::replace));
        previous.connect_clicked(this.handler(|bar| bar.step(false)));
        next.connect_clicked(this.handler(|bar| bar.step(true)));
        close.connect_clicked(this.handler(Self::close));
        replace.connect_clicked(this.handler(Self::replace));
        replace_all.connect_clicked(this.handler(Self::replace_all));
        {
            // Shift+Enter in the find field. Plain Enter is the entry's
            // `activate`; with Shift held it would do nothing.
            let weak = Rc::downgrade(&this);
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            keys.connect_key_pressed(move |_, key, _, modifier| {
                use gdk::{Key, ModifierType};
                let enter = matches!(key, Key::Return | Key::KP_Enter | Key::ISO_Enter);
                let only_shift = modifier.contains(ModifierType::SHIFT_MASK)
                    && !modifier.intersects(
                        ModifierType::CONTROL_MASK
                            | ModifierType::ALT_MASK
                            | ModifierType::SUPER_MASK,
                    );
                match weak.upgrade() {
                    Some(this) if enter && only_shift => {
                        this.step(false);
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            });
            this.find_entry.add_controller(keys);
        }

        // The text is edited and the cursor moved behind the bar's back,
        // by typing and clicking in the view.
        {
            let weak = Rc::downgrade(&this);
            this.buffer.connect_changed(move |_| {
                if let Some(this) = weak.upgrade() {
                    if this.is_open() && !this.replacing.get() {
                        this.refresh();
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(&this);
            this.buffer.connect_mark_set(move |buffer, _, mark| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let selection_moved =
                    *mark == buffer.get_insert() || *mark == buffer.selection_bound();
                if selection_moved && this.is_open() && !this.replacing.get() {
                    this.update_current();
                }
            });
        }

        this
    }

    /// A handler for a signal of one of the bar's own widgets, which runs
    /// `action` on the bar. It holds a weak reference: the bar holds those
    /// widgets, and they must not hold it in return.
    fn handler<W: 'static>(
        self: &Rc<Self>,
        action: impl Fn(&Self) + 'static,
    ) -> impl Fn(&W) + 'static {
        let weak = Rc::downgrade(self);
        move |_| {
            if let Some(this) = weak.upgrade() {
                action(&this);
            }
        }
    }

    /// The bar itself, for the caller to place above the text.
    pub fn widget(&self) -> &gtk::Revealer {
        &self.root
    }

    pub fn is_open(&self) -> bool {
        self.root.reveals_child()
    }

    /// Show the bar with the keyboard in its find field, and with the
    /// replace row if `replace` is set. Text selected in the view, when it
    /// is within one line, becomes what is searched for; otherwise the last
    /// search is offered again. The selection is not moved: that is for the
    /// first key typed, or Enter.
    pub fn open(&self, replace: bool) {
        self.replace_entry.set_visible(replace);
        self.replace_actions.set_visible(replace);
        self.root.set_reveal_child(true);
        if let Some(selected) = self.selected_text() {
            self.find_entry.set_text(&selected);
        }
        self.refresh();
        self.find_entry.grab_focus();
        self.find_entry.select_region(0, -1);
    }

    /// Hide the bar, take its highlights off the text and hand the keyboard
    /// back to the text.
    pub fn close(&self) {
        if !self.is_open() {
            return;
        }
        self.root.set_reveal_child(false);
        self.refresh();
        self.view.grab_focus();
    }

    /// Go to the next match after the selection, wrapping around at the end
    /// of the text. With the bar closed, open it first: that searches for
    /// the selected text, or for what was searched for last.
    pub fn find_next(&self) {
        self.find(true);
    }

    /// Go to the previous match before the selection; see
    /// [`Self::find_next`].
    pub fn find_previous(&self) {
        self.find(false);
    }

    fn find(&self, forward: bool) {
        if !self.is_open() {
            self.open(false);
        }
        self.step(forward);
    }

    /// What is selected in the text, if it is something to search for: some
    /// text within one line.
    fn selected_text(&self) -> Option<glib::GString> {
        let (start, end) = self.buffer.selection_bounds()?;
        let text = self.buffer.text(&start, &end, true);
        (!text.contains('\n')).then_some(text)
    }

    /// The selection. With nothing selected, it starts and ends where the
    /// cursor is.
    fn selection(&self) -> Span {
        match self.buffer.selection_bounds() {
            Some((start, end)) => (start.offset(), end.offset()),
            None => {
                let cursor = self.buffer.cursor_position();
                (cursor, cursor)
            }
        }
    }

    /// Search the buffer again and highlight what is found. A closed bar
    /// finds nothing, which takes the highlights away. The selection is
    /// left alone.
    fn refresh(&self) {
        let (start, end) = self.buffer.bounds();
        let found = if self.is_open() {
            find_matches(
                &self.buffer.text(&start, &end, true),
                &self.find_entry.text(),
                self.match_case.is_active(),
            )
        } else {
            Vec::new()
        };
        self.buffer.remove_tag(&self.match_tag, &start, &end);
        for &(from, to) in &found {
            self.buffer.apply_tag(
                &self.match_tag,
                &self.buffer.iter_at_offset(from),
                &self.buffer.iter_at_offset(to),
            );
        }
        *self.matches.borrow_mut() = found;
        self.update_current();
    }

    /// Mark the match the search stands on, if it stands on one, and bring
    /// the count and the buttons up to date.
    fn update_current(&self) {
        let matches = self.matches.borrow();
        let current = current_match(&matches, self.selection());

        let (start, end) = self.buffer.bounds();
        self.buffer.remove_tag(&self.current_tag, &start, &end);
        if let Some(index) = current {
            let (from, to) = matches[index];
            self.buffer.apply_tag(
                &self.current_tag,
                &self.buffer.iter_at_offset(from),
                &self.buffer.iter_at_offset(to),
            );
        }

        let searching = self.is_open() && !self.find_entry.text().is_empty();
        let count = match current {
            Some(index) => tr!("{} of {}", index + 1, matches.len()),
            None if !matches.is_empty() => count_results(matches.len()),
            None if searching => tr!("No results"),
            None => String::new(),
        };
        self.count.set_text(&count);
        if searching && matches.is_empty() {
            self.find_entry.add_css_class("error");
        } else {
            self.find_entry.remove_css_class("error");
        }

        let any = !matches.is_empty();
        drop(matches);
        // A button that is switched off while the keyboard is on it leaves
        // the window with the keyboard nowhere, and no key reaching the
        // editor: Replace All does that to itself. The text gets it instead.
        if !any && self.match_buttons.iter().any(|button| button.is_focus()) {
            self.view.grab_focus();
        }
        for button in &self.match_buttons {
            button.set_sensitive(any);
        }
    }

    /// Select `found` in the text and scroll it into view.
    fn select(&self, (from, to): Span) {
        self.buffer.select_range(
            &self.buffer.iter_at_offset(from),
            &self.buffer.iter_at_offset(to),
        );
        self.view
            .scroll_to_mark(&self.buffer.get_insert(), 0.2, false, 0.0, 0.0);
    }

    /// Go to the first match that starts at `from` or later, or, when there
    /// is none, to the first one in the text.
    fn select_from(&self, from: i32) {
        let found = {
            let matches = self.matches.borrow();
            next_match(&matches, from).map(|index| matches[index])
        };
        if let Some(found) = found {
            self.select(found);
        }
    }

    /// What to find changed: search again, and go to the first match from
    /// where the selection starts. Typing more of a word thus stays on the
    /// match it is on for as long as that still matches.
    fn query_changed(&self) {
        self.refresh();
        let (from, _) = self.selection();
        self.select_from(from);
    }

    /// Go to the next match after the selection, or to the previous one
    /// before it, wrapping around at either end of the text.
    fn step(&self, forward: bool) {
        let selection = self.selection();
        let found = {
            let matches = self.matches.borrow();
            let index = if forward {
                match_after(&matches, selection)
            } else {
                previous_match(&matches, selection.0)
            };
            index.map(|index| matches[index])
        };
        if let Some(found) = found {
            self.select(found);
        }
    }

    /// Replace the match the search stands on and go on to the next one.
    /// When the search stands on none, only go to the next one: what gets
    /// replaced is always a match that was shown first.
    fn replace(&self) {
        let current = {
            let matches = self.matches.borrow();
            current_match(&matches, self.selection()).map(|index| matches[index])
        };
        let Some((from, to)) = current else {
            self.step(true);
            return;
        };
        let with = self.replace_entry.text();
        self.edit(|buffer| replace_range(buffer, from, to, &with));
        // From behind what was put in, so that a replacement which itself
        // contains the search text is not found again right away.
        self.select_from(from + with.chars().count() as i32);
    }

    /// Replace every match. It is a single step to undo.
    fn replace_all(&self) {
        let matches = self.matches.borrow().clone();
        if matches.is_empty() {
            return;
        }
        let with = self.replace_entry.text();
        self.edit(|buffer| {
            // Back to front: the offsets of the matches still to be
            // replaced are then not moved by the ones already done.
            for &(from, to) in matches.iter().rev() {
                replace_range(buffer, from, to, &with);
            }
        });
        // Rather than the "No results" that is now true of most searches,
        // until the next search or the next move of the cursor.
        self.count.set_text(&tr!("{} replaced", matches.len()));
        self.find_entry.remove_css_class("error");
    }

    /// Run `change` on the buffer as one step to undo, then search again.
    fn edit(&self, change: impl FnOnce(&gtk::TextBuffer)) {
        self.replacing.set(true);
        self.buffer.begin_user_action();
        change(&self.buffer);
        self.buffer.end_user_action();
        self.replacing.set(false);
        self.refresh();
    }
}

/// A button that shows only an icon. `label` names it, in its tooltip and
/// to assistive technology.
pub fn icon_button(icon: &str, label: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_tooltip_text(Some(label));
    button.update_property(&[gtk::accessible::Property::Label(label)]);
    button
}

/// Put `with` in the place of the text between two offsets.
fn replace_range(buffer: &gtk::TextBuffer, from: i32, to: i32, with: &str) {
    let mut start = buffer.iter_at_offset(from);
    let mut end = buffer.iter_at_offset(to);
    buffer.delete(&mut start, &mut end);
    buffer.insert(&mut start, with);
}

/// "1 result" / "12 results".
fn count_results(n: usize) -> String {
    let n = u32::try_from(n).unwrap_or(u32::MAX);
    format!("{} {}", n, linuxscp::i18n::ngettext("result", "results", n))
}

/// Where `needle` occurs in `text`, as character offsets (the unit a text
/// buffer counts in), in the order of the text. The occurrences found do
/// not overlap: "aa" is in "aaaa" twice, not three times.
///
/// Without `match_case`, both are compared in lower case. That can turn one
/// character into several ("İ" is an "i" and a dot above), so the text is
/// searched in that form with each character remembering the one in `text`
/// it came from; a match has to start and end with whole characters of
/// `text`.
fn find_matches(text: &str, needle: &str, match_case: bool) -> Vec<Span> {
    let needle: Vec<char> = if match_case {
        needle.chars().collect()
    } else {
        needle.chars().flat_map(char::to_lowercase).collect()
    };
    if needle.is_empty() {
        return Vec::new();
    }
    // The characters as they are compared, each with the offset in `text`
    // of the character it stands for.
    let mut hay: Vec<(char, i32)> = Vec::with_capacity(text.len());
    for (offset, c) in text.chars().enumerate() {
        let offset = offset as i32;
        if match_case {
            hay.push((c, offset));
        } else {
            hay.extend(c.to_lowercase().map(|lower| (lower, offset)));
        }
    }
    // True where a character of `text` starts in `hay`, or `hay` ends.
    let whole = |at: usize| at == 0 || at == hay.len() || hay[at].1 != hay[at - 1].1;

    let mut matches = Vec::new();
    let mut at = 0;
    while at + needle.len() <= hay.len() {
        let end = at + needle.len();
        let found =
            whole(at) && whole(end) && hay[at..end].iter().map(|(c, _)| c).eq(needle.iter());
        if found {
            matches.push((hay[at].1, hay[end - 1].1 + 1));
            at = end;
        } else {
            at += 1;
        }
    }
    matches
}

/// The match the search stands on, given the selection: the one that starts
/// where the selection does, when the selection is that match or is empty,
/// a cursor at its start.
///
/// The cursor counts because a selection does not last. A text buffer keeps
/// its selection only until something else is selected, in the find field
/// for one: there is a single primary selection, and a buffer that loses it
/// is left with just the cursor, where its selection started.
fn current_match(matches: &[Span], (from, to): Span) -> Option<usize> {
    let index = matches
        .binary_search_by_key(&from, |&(start, _)| start)
        .ok()?;
    (to == from || to == matches[index].1).then_some(index)
}

/// The match Next goes to from `selection`: the next one after the match
/// the search stands on, which a cursor at its start has yet to pass, or
/// else after the selection.
fn match_after(matches: &[Span], selection: Span) -> Option<usize> {
    let from = match current_match(matches, selection) {
        Some(index) => matches[index].1,
        None => selection.1,
    };
    next_match(matches, from)
}

/// The match to go forward to from offset `from`: the first that starts
/// there or later, or, past the last one, the first of all. `None` only
/// when there are no matches. `matches` are in the order of the text.
fn next_match(matches: &[Span], from: i32) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let index = matches.partition_point(|&(start, _)| start < from);
    Some(if index == matches.len() { 0 } else { index })
}

/// The match to go back to from offset `before`: the last that ends there
/// or earlier, or, before the first one, the last of all. `None` only when
/// there are no matches. `matches` are in the order of the text.
fn previous_match(matches: &[Span], before: i32) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let index = matches.partition_point(|&(_, end)| end <= before);
    Some(if index == 0 {
        matches.len() - 1
    } else {
        index - 1
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "Host web\n\tHostName 10.0.0.5\nhost db\n";

    #[test]
    fn finds_every_occurrence_ignoring_case_by_default() {
        assert_eq!(
            find_matches(CONFIG, "host", false),
            [(0, 4), (10, 14), (28, 32)]
        );
        assert_eq!(
            find_matches(CONFIG, "HOST", false),
            [(0, 4), (10, 14), (28, 32)]
        );
        // The offsets select what was searched for.
        let chars: Vec<char> = CONFIG.chars().collect();
        for (start, end) in find_matches(CONFIG, "host", false) {
            let found: String = chars[start as usize..end as usize].iter().collect();
            assert_eq!(found.to_lowercase(), "host");
        }
    }

    #[test]
    fn match_case_tells_upper_from_lower() {
        assert_eq!(find_matches(CONFIG, "Host", true), [(0, 4), (10, 14)]);
        assert_eq!(find_matches(CONFIG, "host", true), [(28, 32)]);
        assert!(find_matches(CONFIG, "HOST", true).is_empty());
    }

    #[test]
    fn nothing_to_find_finds_nothing() {
        assert!(find_matches(CONFIG, "", false).is_empty());
        assert!(find_matches(CONFIG, "", true).is_empty());
        assert!(find_matches("", "host", false).is_empty());
        assert!(find_matches("ho", "host", false).is_empty());
        assert!(find_matches(CONFIG, "port", false).is_empty());
    }

    #[test]
    fn matches_do_not_overlap() {
        assert_eq!(find_matches("aaaa", "aa", false), [(0, 2), (2, 4)]);
        assert_eq!(find_matches("aaa", "aa", false), [(0, 2)]);
        assert_eq!(find_matches("abababa", "aba", true), [(0, 3), (4, 7)]);
    }

    #[test]
    fn a_search_can_span_lines_and_whitespace() {
        assert_eq!(find_matches(CONFIG, "web\n\thost", false), [(5, 14)]);
        assert_eq!(find_matches("a  b", " ", false), [(1, 2), (2, 3)]);
    }

    #[test]
    fn offsets_count_characters_not_bytes() {
        // A comment in Chinese above the host: 7 characters, 15 bytes.
        let text = "# 生产环境\nHost web\n";
        assert_eq!(find_matches(text, "Host", false), [(7, 11)]);
        assert_eq!(find_matches(text, "生产", false), [(2, 4)]);
        assert_eq!(find_matches("héllo héllo", "É", false), [(1, 2), (7, 8)]);
    }

    #[test]
    fn lower_casing_that_adds_characters_keeps_the_offsets_right() {
        // "İ" is one character and two once in lower case; what follows it
        // is still found where it is in the text.
        let text = "İstanbul host";
        assert_eq!(find_matches(text, "host", false), [(9, 13)]);
        assert_eq!(find_matches(text, "İ", false), [(0, 1)]);
        assert_eq!(find_matches(text, "İs", false), [(0, 2)]);
        // Half of a character is not a match: neither the "i" that "İ"
        // starts with in lower case, nor the dot it ends with.
        assert!(find_matches("İ", "i", false).is_empty());
        assert!(find_matches("İ", "\u{307}", false).is_empty());
        assert!(find_matches(text, "i", false).is_empty());
    }

    #[test]
    fn next_wraps_around_past_the_last_match() {
        let matches = [(2, 4), (10, 12), (20, 22)];
        assert_eq!(next_match(&matches, 0), Some(0));
        // A match that starts where the search does is the next one.
        assert_eq!(next_match(&matches, 2), Some(0));
        assert_eq!(next_match(&matches, 3), Some(1));
        assert_eq!(next_match(&matches, 4), Some(1));
        assert_eq!(next_match(&matches, 12), Some(2));
        assert_eq!(next_match(&matches, 20), Some(2));
        assert_eq!(next_match(&matches, 21), Some(0));
        assert_eq!(next_match(&matches, 500), Some(0));
        assert_eq!(next_match(&[], 0), None);
        assert_eq!(next_match(&[(2, 4)], 4), Some(0));
    }

    #[test]
    fn previous_wraps_around_before_the_first_match() {
        let matches = [(2, 4), (10, 12), (20, 22)];
        assert_eq!(previous_match(&matches, 500), Some(2));
        // A match that ends where the search starts is the previous one.
        assert_eq!(previous_match(&matches, 22), Some(2));
        assert_eq!(previous_match(&matches, 21), Some(1));
        assert_eq!(previous_match(&matches, 20), Some(1));
        assert_eq!(previous_match(&matches, 10), Some(0));
        assert_eq!(previous_match(&matches, 4), Some(0));
        assert_eq!(previous_match(&matches, 3), Some(2));
        assert_eq!(previous_match(&matches, 0), Some(2));
        assert_eq!(previous_match(&[], 0), None);
        assert_eq!(previous_match(&[(2, 4)], 2), Some(0));
    }

    #[test]
    fn the_search_stands_on_a_selected_match_or_a_cursor_at_its_start() {
        let matches = [(2, 4), (10, 12)];
        assert_eq!(current_match(&matches, (2, 4)), Some(0));
        assert_eq!(current_match(&matches, (10, 12)), Some(1));
        // What is left of the selection once something else is selected.
        assert_eq!(current_match(&matches, (2, 2)), Some(0));
        assert_eq!(current_match(&matches, (10, 10)), Some(1));
        // Part of a match, more than a match, a cursor elsewhere.
        assert_eq!(current_match(&matches, (2, 3)), None);
        assert_eq!(current_match(&matches, (2, 12)), None);
        assert_eq!(current_match(&matches, (3, 4)), None);
        assert_eq!(current_match(&matches, (3, 3)), None);
        assert_eq!(current_match(&matches, (4, 4)), None);
        assert_eq!(current_match(&matches, (0, 0)), None);
        assert_eq!(current_match(&[], (0, 0)), None);
    }

    #[test]
    fn stepping_from_a_match_goes_to_its_neighbours() {
        let matches = find_matches(CONFIG, "host", false);
        // Forward from a selected match, back from its start.
        let (start, end) = matches[1];
        assert_eq!(match_after(&matches, (start, end)), Some(2));
        assert_eq!(previous_match(&matches, start), Some(0));
        let (start, end) = matches[2];
        assert_eq!(match_after(&matches, (start, end)), Some(0));
        assert_eq!(previous_match(&matches, start), Some(1));
        // The same from the cursor a lost selection leaves behind: Next
        // does not stay on the match it was already on.
        let (start, _) = matches[1];
        assert_eq!(match_after(&matches, (start, start)), Some(2));
        assert_eq!(previous_match(&matches, start), Some(0));
    }

    #[test]
    fn next_from_elsewhere_starts_after_the_selection() {
        let matches = [(2, 4), (10, 12), (20, 22)];
        // A cursor before, inside and after a match.
        assert_eq!(match_after(&matches, (0, 0)), Some(0));
        assert_eq!(match_after(&matches, (3, 3)), Some(1));
        assert_eq!(match_after(&matches, (4, 4)), Some(1));
        // A selection that is not a match: from its end.
        assert_eq!(match_after(&matches, (0, 11)), Some(2));
        assert_eq!(match_after(&matches, (2, 3)), Some(1));
        assert_eq!(match_after(&matches, (21, 30)), Some(0));
        assert_eq!(match_after(&[], (0, 0)), None);
    }
}
