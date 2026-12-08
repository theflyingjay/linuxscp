//! Main window: dual panes, transfer queue, keyboard model, event dispatch.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::ui::connect_dialog::{self, SiteManagerHandlers};
use crate::ui::edit::EditManager;
use crate::ui::pane::Pane;
use crate::ui::prompts;
use crate::ui::properties;
use crate::ui::queue::QueueView;
use crate::ui::site_editor::SecretUpdate;
use crate::ui::tab_strip::TabStrip;
#[cfg(not(target_os = "macos"))]
use crate::ui::terminal::TerminalPane;
use crate::ui::workspace::Workspace;
use linuxscp::i18n;
use linuxscp::runtime::runtime;
use linuxscp::settings::{Folder, Settings, Site};
use linuxscp::tr;
use linuxscp::types::{
    Backend, ConnectSpec, Elevation, Event, FsEntry, SessionId, TransferRequest,
};
use linuxscp::{fsops, secrets, sessions, ssh, transfers};

/// Height the transfer queue opens at until the user drags it.
const DEFAULT_QUEUE_HEIGHT: i32 = 200;
/// Thickness of a paned divider in the Adwaita stylesheet; the queue's
/// height is measured without it.
const PANED_HANDLE: i32 = 1;
/// Width of a pane's bookmarks dropdown.
const BOOKMARKS_WIDTH: i32 = 340;
/// Tallest the list in a bookmarks dropdown grows before it scrolls.
const BOOKMARKS_MAX_HEIGHT: i32 = 320;

/// The widgets of one pane's bookmarks dropdown.
#[derive(Clone)]
struct BookmarkMenu {
    popover: gtk::Popover,
    /// "Bookmark this folder".
    add: gtk::Button,
    list: gtk::ListBox,
}

impl BookmarkMenu {
    /// Give the keyboard focus to the row at `index`, or to the last row
    /// when there are fewer; with no rows at all, to the add button.
    fn focus_row(&self, index: i32) {
        let mut rows = 0;
        while self.list.row_at_index(rows).is_some() {
            rows += 1;
        }
        match self.list.row_at_index(index.min(rows - 1)) {
            Some(row) => row.grab_focus(),
            None => self.add.grab_focus(),
        };
    }
}

/// Files marked by Copy/Cut, pasted into a pane later.
#[derive(Clone)]
struct ClipboardState {
    backend: Backend,
    /// Directory the items were copied from (same-dir pastes are no-ops).
    dir: String,
    items: Vec<FsEntry>,
    cut: bool,
}

pub struct App {
    pub window: adw::ApplicationWindow,
    pub toasts: adw::ToastOverlay,
    pub queue: Rc<QueueView>,
    /// WinSCP-style session tabs; each page holds a [`Workspace`].
    tabs: adw::TabView,
    /// The tab bar strip; only held here so its (weakly bound) signal
    /// handlers stay wired for the life of the window.
    _tab_strip: Rc<TabStrip>,
    workspaces: RefCell<Vec<Rc<Workspace>>>,
    /// The embedded terminal, docked under the panes (Linux only).
    #[cfg(not(target_os = "macos"))]
    terminal: Rc<TerminalPane>,
    /// Window-wide "show hidden files" state, applied to every pane.
    hidden: Cell<bool>,
    /// Header toggle mirroring [`Self::hidden`] so the keyboard shortcut and
    /// button stay in sync.
    hidden_btn: gtk::ToggleButton,
    /// Remembered split position, applied to each new tab's paned.
    left_width: Cell<Option<i32>>,
    events_tx: async_channel::Sender<Event>,
    settings: RefCell<Settings>,
    /// Last successful connect spec per session id, for reconnects.
    session_specs: RefCell<HashMap<SessionId, ConnectSpec>>,
    clipboard: RefCell<Option<ClipboardState>>,
    notifier: crate::ui::notify::Notifier,
    /// Double-click editing: temp copies, save watching, re-uploads.
    edit: Rc<EditManager>,
}

impl App {
    pub fn build(app: &adw::Application) -> Rc<Self> {
        let (events_tx, events_rx) = async_channel::unbounded::<Event>();

        let queue = QueueView::new();

        let header = adw::HeaderBar::new();
        let title = adw::WindowTitle::new("LinuxSCP", "");
        header.set_title_widget(Some(&title));

        let hidden_btn = gtk::ToggleButton::new();
        hidden_btn.set_icon_name("view-conceal-symbolic");
        hidden_btn.set_tooltip_text(Some(&tr!("Show hidden files (Ctrl+H)")));
        header.pack_end(&hidden_btn);

        // The embedded terminal needs no external emulator, so it is
        // offered in a Flatpak too. macOS still launches the system one.
        let can_open_terminal = true;

        let menu = gtk::gio::Menu::new();
        if can_open_terminal {
            menu.append(Some(&tr!("Open Terminal Here")), Some("win.terminal"));
        }
        menu.append(Some(&tr!("Save as Site…")), Some("win.bookmark"));
        menu.append(Some(&tr!("Preferences")), Some("win.preferences"));
        menu.append(Some(&tr!("Keyboard Shortcuts")), Some("win.shortcuts"));
        menu.append(Some(&tr!("About LinuxSCP")), Some("win.about"));
        let menu_btn = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .build();
        header.pack_end(&menu_btn);

        if can_open_terminal {
            let terminal_btn = gtk::Button::from_icon_name("utilities-terminal-symbolic");
            terminal_btn.set_tooltip_text(Some(&tr!("Open terminal here (Ctrl+T)")));
            terminal_btn.set_action_name(Some("win.terminal"));
            header.pack_start(&terminal_btn);
        }

        // Session tabs (WinSCP-style): a strip under the header plus the
        // view that shows the selected tab's dual-pane workspace. See
        // `TabStrip` for how the tabs are sized and flipped through.
        let tabs = adw::TabView::new();
        tabs.set_vexpand(true);
        let tab_strip = TabStrip::new(&tabs);

        // The transfer queue docks under the panes in a vertical paned, so
        // it can be dragged taller or shorter just like the left/right
        // split. Only the panes resize with the window; the queue keeps the
        // height it was given. It is always shown, so finished jobs stay on
        // record until the user clears them.
        // The terminal sits between the panes and the transfer queue, so
        // all three splits can be dragged on their own.
        #[cfg(not(target_os = "macos"))]
        let terminal = Rc::new(TerminalPane::new());
        #[cfg(not(target_os = "macos"))]
        terminal.root.set_visible(false);

        #[cfg(not(target_os = "macos"))]
        let top: gtk::Widget = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .start_child(&tabs)
            .end_child(&terminal.root)
            .resize_start_child(true)
            .resize_end_child(false)
            .shrink_start_child(false)
            .shrink_end_child(true)
            .build()
            .upcast();
        #[cfg(target_os = "macos")]
        let top: gtk::Widget = tabs.clone().upcast();

        let content = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .start_child(&top)
            .end_child(&queue.root)
            .resize_start_child(true)
            .resize_end_child(false)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .vexpand(true)
            .build();

        let toolbar_view = adw::ToolbarView::new();
        toolbar_view.add_top_bar(&header);
        toolbar_view.add_top_bar(&tab_strip.root);
        toolbar_view.set_content(Some(&content));

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&toolbar_view));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("LinuxSCP")
            .default_width(1280)
            .default_height(760)
            .content(&toasts)
            .build();

        let settings = Settings::load();
        let notifier = crate::ui::notify::Notifier::new(app);
        let hidden = settings.show_hidden;
        let left_width = settings.left_width;
        queue.set_height(settings.queue_height.unwrap_or(DEFAULT_QUEUE_HEIGHT));
        let edit = EditManager::new(&window, &toasts, events_tx.clone());

        let this = Rc::new(Self {
            window,
            toasts,
            queue,
            tabs,
            _tab_strip: tab_strip.clone(),
            workspaces: RefCell::new(Vec::new()),
            #[cfg(not(target_os = "macos"))]
            terminal,
            hidden: Cell::new(hidden),
            hidden_btn: hidden_btn.clone(),
            left_width: Cell::new(left_width),
            events_tx,
            settings: RefCell::new(settings),
            session_specs: RefCell::new(HashMap::new()),
            clipboard: RefCell::new(None),
            notifier,
            edit,
        });

        this.wire_tabs();
        this.wire_shortcuts();
        this.wire_actions();
        this.wire_hidden_toggle(&hidden_btn);
        this.spawn_event_loop(events_rx);

        // The first, always-present tab; the site manager opens over it at
        // launch (see main.rs) so a saved site is one click away.
        this.add_workspace(&tr!("My Server"));

        {
            let this = this.clone();
            tab_strip
                .new_session
                .connect_clicked(move |_| this.new_session());
        }
        {
            let this = this.clone();
            this.queue
                .clone()
                .set_on_finished(move || this.reload_all_panes());
        }
        {
            // Queue rows name their session the same way the tabs do.
            let weak = Rc::downgrade(&this);
            this.queue
                .set_session_names(move |id| weak.upgrade()?.session_label(id));
        }
        // Open the queue at its remembered height. The paned has no size
        // until its first layout, so ask for that height up front (the
        // paned honours the end child's minimum when it first splits), then
        // pin the divider there on the first laid-out frame and drop the
        // request so the divider can be dragged shorter again. The paned
        // position is the height of the panes above the queue.
        {
            let queue = this.queue.clone();
            let saved = queue.height();
            queue.root.set_height_request(saved);
            content.add_tick_callback(move |paned, _| {
                let total = paned.height();
                if total <= 0 {
                    return glib::ControlFlow::Continue;
                }
                paned.set_position((total - saved - PANED_HANDLE).max(0));
                queue.root.set_height_request(-1);
                glib::ControlFlow::Break
            });
        }

        // Reflect persisted hidden-files preference on the toggle.
        if hidden {
            hidden_btn.set_active(true);
        }

        // Persist geometry and preferences on close.
        {
            let this = this.clone();
            this.window.clone().connect_close_request(move |_| {
                this.persist();
                glib::Propagation::Proceed
            });
        }

        this
    }

    fn persist(&self) {
        let width = self
            .active_workspace()
            .map(|ws| ws.root.position())
            .or_else(|| self.left_width.get());
        let mut settings = self.settings.borrow_mut();
        settings.show_hidden = self.hidden.get();
        if let Some(width) = width {
            settings.left_width = Some(width);
        }
        settings.queue_height = Some(self.queue.height());
        settings.save();
    }

    /// The workspace of the selected tab (falling back to the first tab).
    fn active_workspace(&self) -> Option<Rc<Workspace>> {
        let selected = self.tabs.selected_page();
        let workspaces = self.workspaces.borrow();
        workspaces
            .iter()
            .find(|ws| ws.page().as_ref() == selected.as_ref())
            .or_else(|| workspaces.first())
            .cloned()
    }

    /// The workspace containing `pane`, if any.
    fn workspace_of_pane(&self, pane: &Rc<Pane>) -> Option<Rc<Workspace>> {
        self.workspaces
            .borrow()
            .iter()
            .find(|ws| ws.has_pane(pane))
            .cloned()
    }

    fn active_pane(&self) -> Rc<Pane> {
        self.active_workspace()
            .map(|ws| ws.active_pane())
            .expect("there is always at least one workspace")
    }

    fn inactive_pane(&self) -> Rc<Pane> {
        self.active_workspace()
            .map(|ws| ws.inactive_pane())
            .expect("there is always at least one workspace")
    }

    /// Run `f` for every pane across all tabs (e.g. global refresh).
    fn for_each_pane(&self, f: impl Fn(&Rc<Pane>)) {
        for ws in self.workspaces.borrow().iter() {
            for pane in ws.panes() {
                f(&pane);
            }
        }
    }

    fn reload_all_panes(&self) {
        self.for_each_pane(|pane| pane.reload());
    }

    /// Reload every pane currently showing `dir` on `backend`. Used after a
    /// change so the pane that made it — and any other pane or tab viewing
    /// the same directory — both pick it up. Panes elsewhere (and unrelated
    /// remote sessions) are left alone.
    fn reload_views(&self, backend: Backend, dir: &str) {
        self.for_each_pane(|pane| {
            if pane.backend() == backend && pane.current_dir() == dir {
                pane.reload();
            }
        });
    }

    pub fn toast(&self, message: &str) {
        self.toasts.add_toast(adw::Toast::new(message));
    }

    // ---- Tabs / workspaces ----------------------------------------------

    fn wire_tabs(self: &Rc<Self>) {
        // Clean up sessions when a tab is closed, and keep at least one tab.
        {
            let this = self.clone();
            self.tabs.connect_close_page(move |view, page| {
                if let Some(ws) = this.workspace_for_page(page) {
                    for pane in ws.panes() {
                        if let Some(id) = pane.session_id() {
                            sessions::close(id);
                            this.session_specs.borrow_mut().remove(&id);
                        }
                    }
                }
                view.close_page_finish(page, true);
                glib::Propagation::Stop
            });
        }
        {
            let this = self.clone();
            self.tabs.connect_page_detached(move |_, page, _| {
                this.workspaces
                    .borrow_mut()
                    .retain(|ws| ws.page().as_ref() != Some(page));
                // Never leave the window tab-less.
                if this.tabs.n_pages() == 0 {
                    this.add_workspace(&tr!("My Server"));
                }
            });
        }
    }

    fn workspace_for_page(&self, page: &adw::TabPage) -> Option<Rc<Workspace>> {
        self.workspaces
            .borrow()
            .iter()
            .find(|ws| ws.page().as_ref() == Some(page))
            .cloned()
    }

    /// Build a new tab (local|local), wire it, and select it.
    fn add_workspace(self: &Rc<Self>, default_title: &str) -> Rc<Workspace> {
        let ws = Workspace::new(default_title, self.left_width.get());
        let page = self.tabs.append(&ws.root);
        page.set_title(default_title);
        page.set_icon(Some(&themed_icon("computer-symbolic")));
        ws.set_page(page);
        self.workspaces.borrow_mut().push(ws.clone());

        self.wire_workspace(&ws);

        // Start both panes in the local start folder; apply the current
        // hidden state.
        let start = self.local_start_dir();
        for pane in ws.panes() {
            pane.set_show_hidden(self.hidden.get());
            pane.open_local(start.clone());
        }

        if let Some(page) = ws.page() {
            self.tabs.set_selected_page(&page);
        }
        ws
    }

    /// The folder local panes open in, from Preferences; `None` for the
    /// home folder.
    fn local_start_dir(&self) -> Option<String> {
        self.settings.borrow().start_dir().map(str::to_owned)
    }

    /// Open a fresh session tab and immediately show the site manager for
    /// its right pane (the New Session action).
    fn new_session(self: &Rc<Self>) {
        let ws = self.add_workspace(&tr!("New Session"));
        self.open_site_manager(ws.right.clone());
    }

    fn wire_workspace(self: &Rc<Self>, ws: &Rc<Workspace>) {
        for (pane, is_left) in [(ws.left.clone(), true), (ws.right.clone(), false)] {
            // Track which pane is active within its workspace.
            let focus = gtk::EventControllerFocus::new();
            {
                let this = self.clone();
                let pane_for_focus = pane.clone();
                focus.connect_enter(move |_| {
                    if let Some(ws) = this.workspace_of_pane(&pane_for_focus) {
                        ws.set_left_active(is_left);
                    }
                });
            }
            pane.view.add_controller(focus);

            // New folder button: same flow as F7 / the context menu.
            {
                let this = self.clone();
                let pane_for_btn = pane.clone();
                pane.new_folder_button.connect_clicked(move |_| {
                    this.mkdir_in(pane_for_btn.clone());
                });
            }

            // Connect / disconnect buttons.
            {
                let this = self.clone();
                let pane_for_btn = pane.clone();
                pane.connect_button.connect_clicked(move |_| {
                    this.open_site_manager(pane_for_btn.clone());
                });
            }
            {
                let this = self.clone();
                let pane_for_btn = pane.clone();
                pane.disconnect_button.connect_clicked(move |_| {
                    pane_for_btn.to_local(this.local_start_dir());
                    if let Some(ws) = this.workspace_of_pane(&pane_for_btn) {
                        this.refresh_tab_title(&ws);
                    }
                });
            }

            self.wire_bookmarks(&pane);
            self.wire_context_menu(&pane);
            {
                let this = self.clone();
                pane.setup_drop_target(move |payload, dst_pane| {
                    this.transfer_into(payload.source, payload.items, &dst_pane);
                });
            }
            {
                let this = self.clone();
                pane.setup_external_drop_target(move |paths, dst_pane| {
                    this.transfer_external_into(paths, &dst_pane);
                });
            }

            // Double-click / Enter on a regular file: open it in the editor.
            {
                let this = self.clone();
                let pane_for_edit = pane.clone();
                pane.set_on_file_activate(move |entry| {
                    this.edit.open(pane_for_edit.backend(), entry);
                });
            }
        }
    }

    // ---- Local folder bookmarks -------------------------------------------

    /// Give `pane` its bookmarks dropdown: a button that bookmarks the
    /// folder the pane is showing, above the bookmarked folders. Bookmarks
    /// are shared by every pane, so the list is filled from the settings
    /// each time the dropdown opens.
    fn wire_bookmarks(self: &Rc<Self>, pane: &Rc<Pane>) {
        let add = gtk::Button::with_label(&tr!("Bookmark this folder"));
        // The margins keep the scroller from clipping the list's outline.
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .margin_top(2)
            .margin_bottom(2)
            .margin_start(2)
            .margin_end(2)
            .build();
        let empty = gtk::Label::builder()
            .label(tr!("No bookmarks yet"))
            .css_classes(["dim-label"])
            .margin_top(12)
            .margin_bottom(12)
            .build();
        list.set_placeholder(Some(&empty));
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(BOOKMARKS_MAX_HEIGHT)
            .child(&list)
            .build();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
        content.set_width_request(BOOKMARKS_WIDTH);
        content.append(&add);
        content.append(&scroller);
        // Start-aligned, so the dropdown opens over its own pane.
        let popover = gtk::Popover::builder()
            .child(&content)
            .halign(gtk::Align::Start)
            .build();
        pane.bookmark_button.set_popover(Some(&popover));

        let menu = BookmarkMenu { popover, add, list };
        {
            let this = self.clone();
            let pane = pane.clone();
            let menu_for_show = menu.clone();
            menu.popover
                .connect_show(move |_| this.fill_bookmarks(&pane, &menu_for_show));
        }
        {
            let this = self.clone();
            let pane = pane.clone();
            let menu_for_add = menu.clone();
            menu.add.connect_clicked(move |_| {
                let dir = pane.current_dir();
                this.with_settings_saved(|s| {
                    s.add_local_bookmark(&dir);
                });
                this.fill_bookmarks(&pane, &menu_for_add);
                // The button has just switched itself off; hand the
                // keyboard focus to the new row, which is the last one.
                menu_for_add.focus_row(i32::MAX);
            });
        }
    }

    /// Fill a bookmarks dropdown from the settings: one row per bookmarked
    /// folder, opening it in `pane` when activated, with a button to remove
    /// it.
    fn fill_bookmarks(self: &Rc<Self>, pane: &Rc<Pane>, menu: &BookmarkMenu) {
        let saved: Vec<String> = self
            .settings
            .borrow()
            .bookmarked_dirs()
            .map(str::to_owned)
            .collect();
        menu.add.set_sensitive(!saved.contains(&pane.current_dir()));
        // Row by row: `remove_all` would take the placeholder with it.
        while let Some(row) = menu.list.row_at_index(0) {
            menu.list.remove(&row);
        }
        for (index, dir) in (0i32..).zip(saved) {
            // The root folder has no name of its own.
            let name = match fsops::file_name(&dir) {
                "" => dir.as_str(),
                name => name,
            };
            let row = adw::ActionRow::builder()
                .title(name)
                .subtitle(&dir)
                .subtitle_lines(1)
                .tooltip_text(&dir)
                .use_markup(false)
                .activatable(true)
                .build();
            let remove = gtk::Button::from_icon_name("user-trash-symbolic");
            remove.set_tooltip_text(Some(&tr!("Remove bookmark")));
            remove.set_valign(gtk::Align::Center);
            remove.add_css_class("flat");
            row.add_suffix(&remove);
            {
                let pane = pane.clone();
                let popover = menu.popover.clone();
                let dir = dir.clone();
                row.connect_activated(move |_| {
                    popover.popdown();
                    pane.navigate(dir.clone());
                    pane.view.grab_focus();
                });
            }
            {
                let this = self.clone();
                let pane = pane.clone();
                let menu = menu.clone();
                remove.connect_clicked(move |_| {
                    this.with_settings_saved(|s| {
                        s.remove_local_bookmark(&dir);
                    });
                    this.fill_bookmarks(&pane, &menu);
                    // The clicked button went with its row; keep the
                    // keyboard focus where the row was.
                    menu.focus_row(index);
                });
            }
            menu.list.append(&row);
        }
    }

    /// Open the active pane's bookmarks dropdown (Ctrl+D).
    fn show_bookmarks(&self) {
        let pane = self.active_pane();
        if pane.backend().is_remote() {
            self.toast(&tr!("Bookmarks are for local folders"));
        } else {
            pane.bookmark_button.popup();
        }
    }

    /// Display name for a session, as its tab shows it: the saved site's
    /// name when the "site name on tabs" preference is on (and the session
    /// came from a saved site), otherwise the host. Shared with the queue
    /// rows' session labels. `None` once the session is closed.
    fn session_label(&self, id: SessionId) -> Option<String> {
        let use_name = self.settings.borrow().tab_shows_name;
        let name = self
            .session_specs
            .borrow()
            .get(&id)
            .map(|spec| spec.display_name.clone())
            .filter(|name| use_name && !name.is_empty());
        name.or_else(|| sessions::get(id).map(|handle| handle.host))
    }

    /// Set a tab's title/icon from its right pane's connection (or the
    /// workspace default when local).
    fn refresh_tab_title(&self, ws: &Rc<Workspace>) {
        let Some(page) = ws.page() else {
            return;
        };
        // The right pane is the conventional "session" side; fall back to a
        // remote left pane so an unusual setup still shows the host.
        let remote = [&ws.right, &ws.left]
            .into_iter()
            .find_map(|pane| pane.session_id());
        match remote {
            Some(id) => {
                let text = self.session_label(id).unwrap_or_else(|| tr!("Remote"));
                page.set_title(&text);
                page.set_tooltip(&text);
                page.set_icon(Some(&themed_icon("network-server-symbolic")));
            }
            None => {
                page.set_title(&ws.default_title());
                page.set_tooltip("");
                page.set_icon(Some(&themed_icon("computer-symbolic")));
            }
        }
    }

    // ---- Context menu ----------------------------------------------------

    /// The right-click menu shared by both panes; per-item availability is
    /// controlled through the actions' enabled state at popup time.
    fn context_menu_model() -> gio::Menu {
        let clipboard = gio::Menu::new();
        clipboard.append(Some(&tr!("Copy")), Some("ctx.copy"));
        clipboard.append(Some(&tr!("Cut")), Some("ctx.cut"));
        clipboard.append(Some(&tr!("Paste")), Some("ctx.paste"));
        clipboard.append(Some(&tr!("Copy To…")), Some("ctx.copy-to"));

        let files = gio::Menu::new();
        files.append(Some(&tr!("Rename…")), Some("ctx.rename"));
        files.append(Some(&tr!("New Symlink…")), Some("ctx.symlink"));

        let danger = gio::Menu::new();
        danger.append(Some(&tr!("Delete")), Some("ctx.delete"));

        let dir = gio::Menu::new();
        dir.append(Some(&tr!("New Folder…")), Some("ctx.new-folder"));
        dir.append(Some(&tr!("Refresh")), Some("ctx.refresh"));

        let props = gio::Menu::new();
        props.append(Some(&tr!("Properties")), Some("ctx.properties"));

        let root = gio::Menu::new();
        root.append_section(None, &clipboard);
        root.append_section(None, &files);
        root.append_section(None, &danger);
        root.append_section(None, &dir);
        root.append_section(None, &props);
        root
    }

    fn wire_context_menu(self: &Rc<Self>, pane: &Rc<Pane>) {
        let group = gio::SimpleActionGroup::new();
        let action = |name: &str| {
            let action = gio::SimpleAction::new(name, None);
            group.add_action(&action);
            action
        };
        macro_rules! wire {
            ($action:expr, $this:ident, $pane:ident => $body:expr) => {{
                let $this = self.clone();
                let $pane = pane.clone();
                $action.connect_activate(move |_, _| $body);
            }};
        }

        let copy = action("copy");
        wire!(copy, this, pane => this.clip_selection(&pane, false));
        let cut = action("cut");
        wire!(cut, this, pane => this.clip_selection(&pane, true));
        let paste = action("paste");
        wire!(paste, this, pane => this.paste_into(&pane));
        let copy_to = action("copy-to");
        wire!(copy_to, this, pane => this.copy_selection_to(&pane));
        let rename = action("rename");
        wire!(rename, this, pane => this.rename_in(pane.clone()));
        let symlink = action("symlink");
        wire!(symlink, this, pane => this.symlink_selection(&pane));
        let delete = action("delete");
        wire!(delete, this, pane => this.delete_in(pane.clone()));
        let new_folder = action("new-folder");
        wire!(new_folder, this, pane => this.mkdir_in(pane.clone()));
        let refresh = action("refresh");
        {
            let pane = pane.clone();
            refresh.connect_activate(move |_, _| pane.reload());
        }
        let show_properties = action("properties");
        wire!(show_properties, this, pane => this.properties_of_selection(&pane));

        pane.view.insert_action_group("ctx", Some(&group));

        let popover = gtk::PopoverMenu::from_model(Some(&Self::context_menu_model()));
        popover.set_parent(&pane.view);
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);

        let this = self.clone();
        let pane_for_menu = pane.clone();
        pane.set_context_menu(move |x, y| {
            let count = pane_for_menu.selected_entries().len();
            copy.set_enabled(count > 0);
            cut.set_enabled(count > 0);
            copy_to.set_enabled(count > 0);
            delete.set_enabled(count > 0);
            show_properties.set_enabled(count > 0);
            rename.set_enabled(count == 1);
            symlink.set_enabled(count == 1);
            paste.set_enabled(this.clipboard.borrow().is_some());
            popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            popover.popup();
        });
    }

    fn wire_actions(self: &Rc<Self>) {
        let group = gtk::gio::SimpleActionGroup::new();

        let terminal = gtk::gio::SimpleAction::new("terminal", None);
        {
            let this = self.clone();
            terminal.connect_activate(move |_, _| this.open_terminal());
        }
        group.add_action(&terminal);

        let bookmark = gtk::gio::SimpleAction::new("bookmark", None);
        {
            let this = self.clone();
            bookmark.connect_activate(move |_, _| this.bookmark_current());
        }
        group.add_action(&bookmark);

        let preferences = gtk::gio::SimpleAction::new("preferences", None);
        {
            let this = self.clone();
            preferences.connect_activate(move |_, _| this.show_preferences());
        }
        group.add_action(&preferences);

        let shortcuts = gtk::gio::SimpleAction::new("shortcuts", None);
        {
            let this = self.clone();
            shortcuts.connect_activate(move |_, _| this.show_shortcuts());
        }
        group.add_action(&shortcuts);

        let about = gtk::gio::SimpleAction::new("about", None);
        {
            let this = self.clone();
            about.connect_activate(move |_, _| this.show_about());
        }
        group.add_action(&about);

        self.window.insert_action_group("win", Some(&group));
    }

    fn show_preferences(self: &Rc<Self>) {
        // Interface language: gettext can only switch at startup, so the row
        // persists the choice and asks for a restart.
        let language_group = adw::PreferencesGroup::builder()
            .title(tr!("Language"))
            .description(tr!("Restart LinuxSCP to apply a new language"))
            .build();
        let system_default = tr!("System default");
        let mut names: Vec<&str> = vec![&system_default];
        names.extend(i18n::AVAILABLE.iter().map(|(_, native)| *native));
        let language_model = gtk::StringList::new(&names);
        // Row 0 is the system locale; the rest map onto `AVAILABLE`.
        let selected_language = self
            .settings
            .borrow()
            .language
            .as_deref()
            .and_then(|saved| i18n::AVAILABLE.iter().position(|(code, _)| *code == saved))
            .map_or(0, |index| index as u32 + 1);
        let language_row = adw::ComboRow::builder()
            .title(tr!("Language"))
            .model(&language_model)
            .selected(selected_language)
            .build();
        {
            let this = self.clone();
            language_row.connect_selected_notify(move |row| {
                let language = row
                    .selected()
                    .checked_sub(1)
                    .and_then(|index| i18n::AVAILABLE.get(index as usize))
                    .map(|(code, _)| (*code).to_string());
                this.with_settings_saved(|s| s.language = language);
                this.toast(&tr!("Language saved — restart LinuxSCP to apply it"));
            });
        }
        language_group.add(&language_row);

        let group = adw::PreferencesGroup::builder()
            .title(tr!("Notifications"))
            .description(tr!("How LinuxSCP tells you a transfer has finished"))
            .build();

        let (sound_on, desktop_on) = {
            let s = self.settings.borrow();
            (s.notify_sound, s.notify_desktop)
        };

        let sound_row = adw::SwitchRow::builder()
            .title(tr!("Play sound on completion"))
            .subtitle(tr!("Plays a success chime when a transfer finishes"))
            .active(sound_on)
            .build();
        let desktop_row = adw::SwitchRow::builder()
            .title(tr!("Desktop notifications"))
            .subtitle(tr!("Show a GNOME notification when a transfer finishes"))
            .active(desktop_on)
            .build();

        // Persist immediately on toggle; a "Test" button previews the sound.
        {
            let this = self.clone();
            let sound_row_ref = sound_row.clone();
            sound_row.connect_active_notify(move |row| {
                let active = row.is_active();
                this.with_settings_saved(|s| s.notify_sound = active);
                if active {
                    this.notifier.play_success();
                }
                let _ = &sound_row_ref;
            });
        }
        {
            let this = self.clone();
            desktop_row.connect_active_notify(move |row| {
                let active = row.is_active();
                this.with_settings_saved(|s| s.notify_desktop = active);
            });
        }

        group.add(&sound_row);
        group.add(&desktop_row);

        let tabs_group = adw::PreferencesGroup::builder()
            .title(tr!("Tabs"))
            .description(tr!("How connected tabs are labeled"))
            .build();
        let tab_name_row = adw::SwitchRow::builder()
            .title(tr!("Show site name on tabs"))
            .subtitle(tr!(
                "Show the saved site's name on the tab instead of its host"
            ))
            .active(self.settings.borrow().tab_shows_name)
            .build();
        {
            let this = self.clone();
            tab_name_row.connect_active_notify(move |row| {
                let active = row.is_active();
                this.with_settings_saved(|s| s.tab_shows_name = active);
                for ws in this.workspaces.borrow().iter() {
                    this.refresh_tab_title(ws);
                }
            });
        }
        tabs_group.add(&tab_name_row);

        let page = adw::PreferencesPage::new();
        page.add(&language_group);
        page.add(&self.local_files_group());
        page.add(&self.config_hosts_group());
        page.add(&group);
        page.add(&tabs_group);
        let dialog = adw::PreferencesDialog::new();
        dialog.set_title(&tr!("Preferences"));
        dialog.add(&page);
        dialog.present(Some(&self.window));
    }

    /// The Preferences group for the local start folder: a row showing the
    /// folder, with one button to pick another and one to go back to the
    /// home folder. Saved on every change, like the other preferences;
    /// panes that are already open stay where they are.
    fn local_files_group(self: &Rc<Self>) -> adw::PreferencesGroup {
        let start_row = adw::ActionRow::builder()
            .title(tr!("Start folder"))
            .use_markup(false)
            .build();
        let flat_button = |icon: &str, tooltip: String| {
            let button = gtk::Button::from_icon_name(icon);
            button.set_tooltip_text(Some(&tooltip));
            button.set_valign(gtk::Align::Center);
            button.add_css_class("flat");
            button
        };
        let reset = flat_button("go-home-symbolic", tr!("Use the home folder"));
        let choose = flat_button("document-open-symbolic", tr!("Choose a folder…"));
        start_row.add_suffix(&reset);
        start_row.add_suffix(&choose);
        start_row.set_activatable_widget(Some(&choose));

        // Put the saved folder on the row.
        let show_saved = {
            let this = self.clone();
            let start_row = start_row.clone();
            let reset = reset.clone();
            let choose = choose.clone();
            move || {
                let start = this.local_start_dir();
                // A button that is switched off while it has the keyboard
                // focus leaves the dialog without one, and Escape with it.
                if start.is_none() && reset.has_focus() {
                    choose.grab_focus();
                }
                reset.set_sensitive(start.is_some());
                start_row.set_subtitle(&start.unwrap_or_else(|| tr!("Home folder")));
            }
        };
        show_saved();

        {
            let this = self.clone();
            let show_saved = show_saved.clone();
            choose.connect_clicked(move |_| {
                let dialog = gtk::FileDialog::builder()
                    .title(tr!("Select start folder"))
                    .modal(true)
                    .build();
                let initial = this
                    .local_start_dir()
                    .map(std::path::PathBuf::from)
                    .or_else(dirs::home_dir);
                if let Some(dir) = initial {
                    dialog.set_initial_folder(Some(&gio::File::for_path(dir)));
                }
                let window = this.window.clone();
                let this = this.clone();
                let show_saved = show_saved.clone();
                dialog.select_folder(Some(&window), gio::Cancellable::NONE, move |picked| {
                    // Cancelled, or a place without a local path: keep the
                    // folder that was set.
                    let Some(path) = picked.ok().and_then(|folder| folder.path()) else {
                        return;
                    };
                    let dir = path.to_string_lossy().into_owned();
                    this.with_settings_saved(|s| s.local_start_dir = Some(dir));
                    show_saved();
                });
            });
        }
        {
            let this = self.clone();
            reset.connect_clicked(move |_| {
                this.with_settings_saved(|s| s.local_start_dir = None);
                show_saved();
            });
        }

        let group = adw::PreferencesGroup::builder()
            .title(tr!("Local Files"))
            .description(tr!(
                "Where local panes open in new tabs and after a disconnect"
            ))
            .build();
        group.add(&start_row);
        group
    }

    /// The Preferences group for the hosts from `~/.ssh/config`: who to
    /// log in to them as, which the Site Manager then has no need to ask.
    /// Saved on every change, like the other preferences; sessions that
    /// are already open stay as they are.
    fn config_hosts_group(self: &Rc<Self>) -> adw::PreferencesGroup {
        let names: Vec<String> = Elevation::ALL.iter().map(Elevation::label).collect();
        let model = gtk::StringList::new(&names.iter().map(String::as_str).collect::<Vec<_>>());
        let saved = self.settings.borrow().host_elevation;
        let login_row = adw::ComboRow::builder()
            .title(tr!("Login as"))
            .model(&model)
            .selected(
                Elevation::ALL
                    .iter()
                    .position(|choice| *choice == saved)
                    .unwrap_or(0) as u32,
            )
            .build();
        {
            let this = self.clone();
            login_row.connect_selected_notify(move |row| {
                let Some(&choice) = Elevation::ALL.get(row.selected() as usize) else {
                    return;
                };
                this.with_settings_saved(|s| s.host_elevation = choice);
            });
        }

        let group = adw::PreferencesGroup::builder()
            .title(tr!("Hosts from ~/.ssh/config"))
            .description(tr!(
                "How LinuxSCP logs in to these hosts; saved sites have their own setting"
            ))
            .build();
        group.add(&login_row);
        group
    }

    fn show_shortcuts(&self) {
        // Descriptions are translated eagerly so the message ids stay
        // literals that extraction tools can see.
        let mut shortcuts: Vec<(&str, String)> = vec![
            ("Tab", tr!("Switch active pane")),
            ("Enter", tr!("Open directory")),
            ("Double-click / Enter", tr!("Edit file in text editor")),
            ("Backspace", tr!("Parent directory")),
            ("F5", tr!("Copy to other pane")),
            ("F6", tr!("Move to other pane")),
            ("F7", tr!("New directory")),
            ("F2", tr!("Rename")),
            ("F8 / Delete", tr!("Delete")),
            ("F9", tr!("Properties (owner, group, permissions)")),
            ("Ctrl+C / Ctrl+X", tr!("Copy / cut selection")),
            ("Ctrl+V", tr!("Paste into active pane")),
            ("Right click", tr!("File context menu")),
            ("Ctrl+H", tr!("Toggle hidden files")),
            ("Ctrl+R", tr!("Refresh")),
            ("Ctrl+L", tr!("Edit path")),
            ("Ctrl+D", tr!("Bookmarks for local folders")),
            ("Tab", tr!("Complete the folder being typed in the path")),
            (
                "Up / Down",
                tr!("Pick a suggested folder in the path (Enter opens it)"),
            ),
        ];
        if !linuxscp::sandbox::is_flatpak() {
            shortcuts.push(("Ctrl+T", tr!("Open terminal here")));
        }
        let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        list.add_css_class("boxed-list");
        let group = adw::PreferencesGroup::new();
        for (keys, desc) in &shortcuts {
            let row = adw::ActionRow::builder().title(desc).build();
            let kbd = gtk::Label::new(Some(keys));
            kbd.add_css_class("dim-label");
            kbd.add_css_class("monospace");
            row.add_suffix(&kbd);
            group.add(&row);
        }
        let _ = list;

        let page = adw::PreferencesPage::new();
        page.add(&group);
        let dialog = adw::PreferencesDialog::new();
        dialog.set_title(&tr!("Keyboard Shortcuts"));
        dialog.add(&page);
        dialog.present(Some(&self.window));
    }

    fn show_about(&self) {
        let about = adw::AboutDialog::builder()
            .application_name("LinuxSCP")
            .application_icon("io.github.theflyingjay.LinuxSCP")
            .developer_name("Jacob Petrosky")
            // "Name URL" entries render as links in the Credits section.
            .developers([
                "Jacob Petrosky https://github.com/theflyingjay",
                "Christopher Bonatto https://github.com/clbonatto",
                "Ferenc Géczi https://github.com/Ferenc-",
                "SkyBlue0404 https://github.com/SkyBlue0404",
            ])
            .copyright("© 2026 Jacob Petrosky and contributors")
            .version(env!("CARGO_PKG_VERSION"))
            .license_type(gtk::License::Gpl30)
            .comments(tr!(
                "A commander-style SFTP client for GNOME. Works directly with \
                 your ~/.ssh/config and supports sudo/su elevation and resumable \
                 transfers."
            ))
            .website("https://github.com/theflyingjay/linuxscp")
            .build();
        about.add_credit_section(
            Some(&tr!("Translation")),
            &["SkyBlue0404 https://github.com/SkyBlue0404"],
        );
        about.present(Some(&self.window));
    }

    fn wire_hidden_toggle(self: &Rc<Self>, button: &gtk::ToggleButton) {
        let this = self.clone();
        button.connect_toggled(move |btn| {
            let show = btn.is_active();
            btn.set_icon_name(if show {
                "view-reveal-symbolic"
            } else {
                "view-conceal-symbolic"
            });
            this.hidden.set(show);
            this.for_each_pane(|pane| pane.set_show_hidden(show));
        });
    }

    fn wire_shortcuts(self: &Rc<Self>) {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = self.clone();
        keys.connect_key_pressed(move |_, key, _, modifier| {
            use gtk::gdk::Key;

            // A dialog owns the keyboard while it is open. libadwaita 1.7
            // keeps window-level controllers out of dialogs by itself; 1.5
            // and 1.6 do not, and there these keys would act on the panes
            // behind the dialog: Delete, Tab and Ctrl+C typed into the SSH
            // config editor, for one.
            if this.window.visible_dialog().is_some() {
                return glib::Propagation::Proceed;
            }
            // On a Mac the Command key does what Control does elsewhere.
            // Both work there.
            let ctrl = modifier.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                || (cfg!(target_os = "macos")
                    && modifier.contains(gtk::gdk::ModifierType::META_MASK));

            // Don't steal keys while typing in an entry.
            let editing =
                gtk::prelude::RootExt::focus(&this.window).is_some_and(|w| w.is::<gtk::Text>());

            match key {
                Key::F5 if !editing => this.start_transfer(false),
                Key::F6 if !editing => this.start_transfer(true),
                Key::F7 if !editing => this.mkdir(),
                Key::F2 if !editing => this.rename(),
                Key::F8 | Key::Delete if !editing => this.delete(),
                Key::F9 if !editing => {
                    this.properties_of_selection(&this.active_pane());
                }
                Key::Tab if !editing && modifier.is_empty() => {
                    let target = this.inactive_pane().clone();
                    target.view.grab_focus();
                }
                Key::c | Key::C if ctrl && !editing => {
                    this.clip_selection(&this.active_pane().clone(), false)
                }
                Key::x | Key::X if ctrl && !editing => {
                    this.clip_selection(&this.active_pane().clone(), true)
                }
                Key::v | Key::V if ctrl && !editing => this.paste_into(&this.active_pane().clone()),
                Key::h | Key::H if ctrl => {
                    // Drive the toggle so its icon and state stay in sync.
                    this.hidden_btn.set_active(!this.hidden_btn.is_active());
                }
                Key::r | Key::R if ctrl => {
                    this.active_pane().reload();
                }
                Key::l | Key::L if ctrl => {
                    this.active_pane().path_entry.grab_focus();
                }
                Key::d | Key::D if ctrl => {
                    this.show_bookmarks();
                }
                Key::t | Key::T if ctrl && !linuxscp::sandbox::is_flatpak() => {
                    this.open_terminal();
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.window.add_controller(keys);
    }

    // ---- Actions -------------------------------------------------------

    fn start_transfer(self: &Rc<Self>, move_src: bool) {
        let src = self.active_pane().clone();
        let dst = self.inactive_pane().clone();
        let items = src.selected_entries();
        if items.is_empty() {
            self.toast(&tr!("Nothing selected"));
            return;
        }
        if src.backend() == dst.backend() && src.current_dir() == dst.current_dir() {
            self.toast(&tr!("Source and destination are the same directory"));
            return;
        }
        let request = TransferRequest {
            src_backend: src.backend(),
            dst_backend: dst.backend(),
            items,
            dst_dir: dst.current_dir(),
            move_src,
            overwrite: false,
            overwrite_in_place: false,
        };
        transfers::start(request, self.events_tx.clone());
    }

    fn mkdir(self: &Rc<Self>) {
        self.mkdir_in(self.active_pane().clone());
    }

    fn mkdir_in(self: &Rc<Self>, pane: Rc<Pane>) {
        let this = self.clone();
        prompts::ask_text(
            &self.window,
            &tr!("New Directory"),
            "",
            &tr!("Create"),
            move |name| {
                let backend = pane.backend();
                let dir = pane.current_dir();
                let path = fsops::join(&dir, &name);
                let this = this.clone();
                glib::spawn_future_local(async move {
                    let result = runtime()
                        .spawn(async move { fsops::mkdir_all(backend, &path).await })
                        .await;
                    match result {
                        Ok(Ok(())) => this.reload_views(backend, &dir),
                        Ok(Err(err)) => this.toast(&tr!("Create failed: {}", format!("{err:#}"))),
                        Err(err) => this.toast(&err.to_string()),
                    }
                });
            },
        );
    }

    fn rename(self: &Rc<Self>) {
        self.rename_in(self.active_pane().clone());
    }

    fn rename_in(self: &Rc<Self>, pane: Rc<Pane>) {
        let Some(entry) = pane.focused_entry() else {
            self.toast(&tr!("Nothing selected"));
            return;
        };
        let this = self.clone();
        let initial = entry.name.clone();
        prompts::ask_text(
            &self.window,
            &tr!("Rename"),
            &initial,
            &tr!("Rename"),
            move |new_name| {
                if new_name == entry.name {
                    return;
                }
                let backend = pane.backend();
                let from = entry.path.clone();
                let dir = fsops::parent(&entry.path);
                let to = fsops::join(&dir, &new_name);
                let this = this.clone();
                glib::spawn_future_local(async move {
                    let result = runtime()
                        .spawn(async move { fsops::rename(backend, &from, &to).await })
                        .await;
                    match result {
                        Ok(Ok(())) => this.reload_views(backend, &dir),
                        Ok(Err(err)) => this.toast(&tr!("Rename failed: {}", format!("{err:#}"))),
                        Err(err) => this.toast(&err.to_string()),
                    }
                });
            },
        );
    }

    /// Open a terminal at the active pane's directory. For remote panes this
    /// launches ssh into the same account the pane is browsing — with the
    /// session's login name, port, key and other settings — cd-ing to the
    /// current directory.
    fn open_terminal(self: &Rc<Self>) {
        let pane = self.active_pane();
        let dir = pane.current_dir();
        #[cfg(target_os = "macos")]
        let terminal = self.settings.borrow().terminal.clone();

        // An embedded terminal that is already running is just brought
        // forward; the shell keeps its history and working directory.
        #[cfg(not(target_os = "macos"))]
        if self.terminal.is_open() && self.terminal.is_running() {
            self.terminal.focus();
            return;
        }

        match pane.backend() {
            Backend::Local => {
                #[cfg(not(target_os = "macos"))]
                {
                    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
                    let argv = vec![shell];
                    let title = tr!("Terminal — {}", dir);
                    self.terminal
                        .show_for(&title, &argv, Some(std::path::Path::new(&dir)));
                }
                #[cfg(target_os = "macos")]
                if let Err(err) = spawn_terminal(terminal.as_deref(), Some(&dir), None) {
                    self.toast(&tr!("Could not open terminal: {}", err));
                }
            }
            Backend::Remote(id) => {
                let Some(spec) = self.session_specs.borrow().get(&id).cloned() else {
                    self.toast(&tr!("Session is closed"));
                    return;
                };
                // Elevated (sudo/su) sessions open the terminal as the login
                // user; if the directory is root-only the remote cd fails
                // quietly and the shell starts in the home directory.
                #[cfg(not(target_os = "macos"))]
                {
                    let argv = ssh::terminal::command(&spec, &dir);
                    let title = format!("{} — {}", spec.host, dir);
                    self.terminal.show_for(&title, &argv, None);
                }
                #[cfg(target_os = "macos")]
                if let Err(err) = spawn_terminal(
                    terminal.as_deref(),
                    None,
                    Some(ssh::terminal::command(&spec, &dir)),
                ) {
                    self.toast(&tr!("Could not open terminal: {}", err));
                }
            }
        }
    }

    /// Copy explicit entries into a pane's directory (used by drag & drop).
    pub fn transfer_into(
        self: &Rc<Self>,
        src_backend: Backend,
        items: Vec<crate::ui::pane::DropPayloadItem>,
        dst_pane: &Rc<Pane>,
    ) {
        let items: Vec<_> = items.into_iter().map(|i| i.0).collect();
        if items.is_empty() {
            return;
        }
        if src_backend == dst_pane.backend() {
            self.toast(&tr!("Source and destination are the same"));
            return;
        }
        let request = TransferRequest {
            src_backend,
            dst_backend: dst_pane.backend(),
            items,
            dst_dir: dst_pane.current_dir(),
            move_src: false,
            overwrite: false,
            overwrite_in_place: false,
        };
        transfers::start(request, self.events_tx.clone());
    }

    /// Copy files dragged in from an external application (e.g. a file
    /// manager) into a pane's directory. The source is always the local
    /// filesystem, since that is the only side GTK exposes as plain paths.
    pub fn transfer_external_into(
        self: &Rc<Self>,
        paths: Vec<std::path::PathBuf>,
        dst_pane: &Rc<Pane>,
    ) {
        let (mut items, errors) = fsops::local::entries_from_paths(&paths);
        for (path, err) in errors {
            self.toast(&tr!("Could not read {}: {}", path, err));
        }
        let dst_dir = dst_pane.current_dir();
        // Unlike pane-to-pane drags, an external drop may target the local
        // pane, so the same-backend guard in `transfer_into` doesn't apply.
        // Refuse the drops that would copy a file onto itself or a folder
        // into itself; see `fsops::local::SelfCopy` for why.
        if dst_pane.backend() == Backend::Local {
            let mut onto_itself = Vec::new();
            let mut into_itself = Vec::new();
            items.retain(|item| match fsops::local::self_copy(item, &dst_dir) {
                None => true,
                Some(fsops::local::SelfCopy::OntoItself) => {
                    onto_itself.push(item.name.clone());
                    false
                }
                Some(fsops::local::SelfCopy::IntoItself) => {
                    into_itself.push(item.name.clone());
                    false
                }
            });
            if !onto_itself.is_empty() {
                self.toast(&tr!("Already in this folder: {}", onto_itself.join(", ")));
            }
            if !into_itself.is_empty() {
                self.toast(&tr!(
                    "Cannot copy a folder into itself: {}",
                    into_itself.join(", ")
                ));
            }
        }
        if items.is_empty() {
            return;
        }
        let request = TransferRequest {
            src_backend: Backend::Local,
            dst_backend: dst_pane.backend(),
            items,
            dst_dir,
            move_src: false,
            overwrite: false,
            overwrite_in_place: false,
        };
        transfers::start(request, self.events_tx.clone());
    }

    fn delete(self: &Rc<Self>) {
        self.delete_in(self.active_pane().clone());
    }

    fn delete_in(self: &Rc<Self>, pane: Rc<Pane>) {
        let entries = pane.selected_entries();
        if entries.is_empty() {
            self.toast(&tr!("Nothing selected"));
            return;
        }
        let body = if entries.len() == 1 {
            tr!("Permanently delete \u{201c}{}\u{201d}?", entries[0].name)
        } else {
            tr!("Permanently delete {} items?", entries.len())
        };
        let this = self.clone();
        let backend = pane.backend();
        prompts::confirm(
            &self.window,
            &tr!("Delete"),
            &body,
            &tr!("Delete"),
            move || {
                // Runs as a queue job: the row shows the removal count climbing
                // and can be cancelled; every pane refreshes when it finishes
                // (success, failure or cancel alike — reload_all_panes fires on
                // any terminal state, so partial deletions show up too).
                transfers::start_delete(backend, entries.clone(), this.events_tx.clone());
            },
        );
    }

    // ---- Clipboard (copy / cut / paste) ---------------------------------

    /// Remember the selection for a later paste.
    fn clip_selection(self: &Rc<Self>, pane: &Rc<Pane>, cut: bool) {
        let items = pane.selected_entries();
        if items.is_empty() {
            self.toast(&tr!("Nothing selected"));
            return;
        }
        let noun = if items.len() == 1 {
            format!("\u{201c}{}\u{201d}", items[0].name)
        } else {
            tr!("{} items", items.len())
        };
        self.toast(&tr!(
            "{} ready to {}",
            noun,
            if cut {
                tr!("move — paste somewhere")
            } else {
                tr!("copy — paste somewhere")
            }
        ));
        *self.clipboard.borrow_mut() = Some(ClipboardState {
            backend: pane.backend(),
            dir: pane.current_dir(),
            items,
            cut,
        });
    }

    fn paste_into(self: &Rc<Self>, pane: &Rc<Pane>) {
        let Some(clip) = self.clipboard.borrow().clone() else {
            self.toast(&tr!("Nothing to paste"));
            return;
        };
        let source_gone = match clip.backend {
            Backend::Remote(id) => sessions::get(id).is_none(),
            Backend::Local => false,
        };
        if source_gone {
            self.toast(&tr!("The connection the files were copied from is closed"));
            self.clipboard.borrow_mut().take();
            return;
        }
        let dst_dir = pane.current_dir();
        if clip.backend == pane.backend() && clip.dir == dst_dir {
            self.toast(&tr!("Source and destination are the same directory"));
            return;
        }

        if clip.cut && clip.backend == pane.backend() {
            // Same backend: a rename is instant. Items whose target already
            // exists (or that cross filesystems) fall back to a move job so
            // the user gets conflict prompts and progress.
            self.move_by_rename(pane.clone(), clip.clone(), dst_dir);
        } else {
            transfers::start(
                TransferRequest {
                    src_backend: clip.backend,
                    dst_backend: pane.backend(),
                    items: clip.items.clone(),
                    dst_dir,
                    move_src: clip.cut,
                    overwrite: false,
                    overwrite_in_place: false,
                },
                self.events_tx.clone(),
            );
        }
        if clip.cut {
            self.clipboard.borrow_mut().take();
        }
    }

    fn move_by_rename(self: &Rc<Self>, pane: Rc<Pane>, clip: ClipboardState, dst_dir: String) {
        let this = self.clone();
        let events = self.events_tx.clone();
        glib::spawn_future_local(async move {
            let backend = clip.backend;
            let items = clip.items.clone();
            let dst_for_task = dst_dir.clone();
            let result = runtime()
                .spawn(async move {
                    let mut leftover = Vec::new();
                    for item in items {
                        let target = fsops::join(&dst_for_task, &item.name);
                        // Never clobber silently; leave conflicts to the
                        // transfer engine and its prompts.
                        if fsops::exists(backend, &target).await
                            || fsops::rename(backend, &item.path, &target).await.is_err()
                        {
                            leftover.push(item);
                        }
                    }
                    leftover
                })
                .await;
            match result {
                Ok(leftover) => {
                    if !leftover.is_empty() {
                        transfers::start(
                            TransferRequest {
                                src_backend: backend,
                                dst_backend: backend,
                                items: leftover,
                                dst_dir,
                                move_src: true,
                                overwrite: false,
                                overwrite_in_place: false,
                            },
                            events,
                        );
                    }
                    this.reload_all_panes();
                    let _ = pane;
                }
                Err(err) => this.toast(&err.to_string()),
            }
        });
    }

    /// Prompt for a destination directory (same backend) and copy there.
    fn copy_selection_to(self: &Rc<Self>, pane: &Rc<Pane>) {
        let items = pane.selected_entries();
        if items.is_empty() {
            self.toast(&tr!("Nothing selected"));
            return;
        }
        let this = self.clone();
        let pane = pane.clone();
        let current = pane.current_dir();
        prompts::ask_text(
            &self.window,
            &tr!("Copy to Directory"),
            &current,
            &tr!("Copy"),
            move |dst_dir| {
                let dst_dir = dst_dir.trim().to_string();
                if dst_dir.is_empty() || dst_dir == pane.current_dir() {
                    this.toast(&tr!("Destination is the current directory"));
                    return;
                }
                let backend = pane.backend();
                let items = items.clone();
                let this = this.clone();
                glib::spawn_future_local(async move {
                    let dir_for_task = dst_dir.clone();
                    let created = runtime()
                        .spawn(async move { fsops::mkdir_all(backend, &dir_for_task).await })
                        .await;
                    match created {
                        Ok(Ok(())) => {
                            transfers::start(
                                TransferRequest {
                                    src_backend: backend,
                                    dst_backend: backend,
                                    items,
                                    dst_dir,
                                    move_src: false,
                                    overwrite: false,
                                    overwrite_in_place: false,
                                },
                                this.events_tx.clone(),
                            );
                        }
                        Ok(Err(err)) => {
                            this.toast(&tr!("Could not create destination: {}", format!("{err:#}")))
                        }
                        Err(err) => this.toast(&err.to_string()),
                    }
                });
            },
        );
    }

    /// Create a symlink next to the selected entry, pointing at it.
    fn symlink_selection(self: &Rc<Self>, pane: &Rc<Pane>) {
        let Some(entry) = pane.focused_entry() else {
            self.toast(&tr!("Nothing selected"));
            return;
        };
        let this = self.clone();
        let pane = pane.clone();
        prompts::ask_text(
            &self.window,
            &tr!("New Symlink"),
            &format!("{}-link", entry.name),
            &tr!("Create"),
            move |name| {
                let name = name.trim().to_string();
                if name.is_empty() || name == entry.name {
                    return;
                }
                let backend = pane.backend();
                let dir = pane.current_dir();
                let link = fsops::join(&dir, &name);
                // Same-directory link, so a relative target is the most
                // portable thing to store.
                let target = entry.name.clone();
                let this = this.clone();
                glib::spawn_future_local(async move {
                    let result = runtime()
                        .spawn(async move { fsops::symlink(backend, &link, &target).await })
                        .await;
                    match result {
                        Ok(Ok(())) => this.reload_views(backend, &dir),
                        Ok(Err(err)) => this.toast(&tr!("Symlink failed: {}", format!("{err:#}"))),
                        Err(err) => this.toast(&err.to_string()),
                    }
                });
            },
        );
    }

    fn properties_of_selection(self: &Rc<Self>, pane: &Rc<Pane>) {
        let entries = pane.selected_entries();
        if entries.is_empty() {
            self.toast(&tr!("Nothing selected"));
            return;
        }
        let this = self.clone();
        let backend = pane.backend();
        let entries_for_apply = entries.clone();
        properties::show(&self.window, backend, entries, move |request| {
            // Runs as a queue job (recursive changes can take a while on a
            // real link): progress is visible, it can be cancelled, and all
            // panes refresh when it completes.
            transfers::start_attrs(
                backend,
                entries_for_apply.clone(),
                request,
                this.events_tx.clone(),
            );
        });
    }

    // ---- Connection ----------------------------------------------------

    /// Open the site manager targeting the active tab's right (remote) pane.
    pub fn open_site_manager_active(self: &Rc<Self>) {
        if let Some(ws) = self.active_workspace() {
            self.open_site_manager(ws.right.clone());
        }
    }

    /// Open the site manager (saved sites tree + ~/.ssh/config hosts).
    pub fn open_site_manager(self: &Rc<Self>, pane: Rc<Pane>) {
        let handlers = SiteManagerHandlers {
            tree: {
                let this = self.clone();
                Box::new(move || this.settings.borrow().sites.clone())
            },
            connect: {
                let this = self.clone();
                let pane = pane.clone();
                Box::new(move |spec| this.connect_session(pane.clone(), spec))
            },
            connect_host: {
                let this = self.clone();
                let pane = pane.clone();
                Box::new(move |alias| {
                    let spec = this.settings.borrow().host_spec(&alias);
                    this.connect_session(pane.clone(), spec);
                })
            },
            save_site: {
                let this = self.clone();
                Box::new(move |site, secret, parent_id| this.save_site(site, secret, &parent_id))
            },
            delete_site: {
                let this = self.clone();
                Box::new(move |id| this.delete_site(&id))
            },
            add_folder: {
                let this = self.clone();
                Box::new(move |parent_id, name| this.add_folder(&parent_id, &name))
            },
            move_site: {
                let this = self.clone();
                Box::new(move |site_id, dest_id, before_id, append_to_end| {
                    this.with_settings_saved(|settings| {
                        if append_to_end {
                            settings.sites.move_site_to_end(&site_id, &dest_id);
                        } else {
                            settings
                                .sites
                                .move_site_to(&site_id, &dest_id, before_id.as_deref());
                        }
                    });
                })
            },
            move_folder: {
                let this = self.clone();
                Box::new(move |folder_id, dest_id, before_id| {
                    this.with_settings_saved(|settings| {
                        settings
                            .sites
                            .move_folder_to(&folder_id, &dest_id, before_id.as_deref());
                    });
                })
            },
            delete_folder: {
                let this = self.clone();
                Box::new(move |id| this.delete_folder(&id))
            },
            spec_for_site: {
                let this = self.clone();
                Box::new(move |id| this.spec_for_site(&id))
            },
        };
        connect_dialog::show(&self.window, handlers);
    }

    // ---- Site manager persistence -------------------------------------

    fn with_settings_saved(self: &Rc<Self>, f: impl FnOnce(&mut Settings)) {
        let mut settings = self.settings.borrow_mut();
        f(&mut settings);
        settings.save();
    }

    /// Create or update a site under `parent_id` (empty = root), persisting
    /// any secret change to the keyring.
    fn save_site(self: &Rc<Self>, site: Site, secret: SecretUpdate, parent_id: &str) {
        match secret {
            SecretUpdate::Set(value) => {
                if let Err(err) = secrets::set(&site.id, &value) {
                    self.toast(&tr!("Could not save password to keyring: {}", err));
                }
            }
            SecretUpdate::Clear => secrets::delete(&site.id),
            SecretUpdate::Keep => {}
        }
        let site_id = site.id.clone();
        self.with_settings_saved(|settings| {
            // Update in place if it already exists; otherwise add to parent.
            if !settings.sites.update_site(site.clone()) {
                settings
                    .sites
                    .folder_or_root_mut(parent_id)
                    .sites
                    .push(site);
            }
        });
        let _ = site_id;
        self.toast(&tr!("Site saved"));
    }

    fn delete_site(self: &Rc<Self>, id: &str) {
        secrets::delete(id);
        self.with_settings_saved(|settings| {
            settings.sites.remove_site(id);
        });
    }

    fn add_folder(self: &Rc<Self>, parent_id: &str, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let folder = Folder::new(name);
        self.with_settings_saved(|settings| {
            settings
                .sites
                .folder_or_root_mut(parent_id)
                .folders
                .push(folder);
        });
    }

    fn delete_folder(self: &Rc<Self>, id: &str) {
        // Delete keyring secrets for every site inside the folder first.
        {
            let settings = self.settings.borrow();
            if let Some(folder) = settings.sites.clone().find_folder_mut(id) {
                for site in folder.all_sites() {
                    secrets::delete(&site.id);
                }
            }
        }
        self.with_settings_saved(|settings| {
            settings.sites.remove_folder(id);
        });
    }

    /// Build a connect spec for a saved site, loading its secret.
    fn spec_for_site(self: &Rc<Self>, id: &str) -> Option<ConnectSpec> {
        let site = self
            .settings
            .borrow()
            .sites
            .all_sites()
            .into_iter()
            .find(|s| s.id == id)
            .cloned()?;
        let mut spec = site.to_spec();
        if site.has_secret {
            spec.secret = secrets::get(&site.id);
        }
        Some(spec)
    }

    pub fn connect_session(self: &Rc<Self>, pane: Rc<Pane>, spec: ConnectSpec) {
        let this = self.clone();
        let events = self.events_tx.clone();
        let id = sessions::next_id();
        self.toast(&tr!("Connecting to {}…", spec.host));
        glib::spawn_future_local(async move {
            let spec_for_task = spec.clone();
            let events_for_task = events.clone();
            let result = runtime()
                .spawn(
                    async move { ssh::connect::connect(id, spec_for_task, events_for_task).await },
                )
                .await;
            match result {
                Ok(Ok(conn)) => {
                    sessions::register(
                        id,
                        sessions::SessionHandle::new(conn.remote, conn.cancel, spec.host.clone()),
                    );
                    this.session_specs.borrow_mut().insert(id, spec.clone());
                    let label = match spec.elevation {
                        linuxscp::types::Elevation::None => spec.host.clone(),
                        _ => format!("root@{}", spec.host),
                    };
                    pane.set_backend(Backend::Remote(id), conn.initial_dir, &label);
                    if let Some(ws) = this.workspace_of_pane(&pane) {
                        this.refresh_tab_title(&ws);
                    }
                    this.toast(&tr!("Connected to {}", spec.host));
                }
                Ok(Err(err)) => {
                    prompts::confirm(
                        &this.window,
                        &tr!("Connection Failed"),
                        &format!("{err:#}"),
                        &tr!("Retry"),
                        {
                            let this = this.clone();
                            move || this.connect_session(pane.clone(), spec.clone())
                        },
                    );
                }
                Err(err) => this.toast(&err.to_string()),
            }
        });
    }

    // ---- Event dispatch --------------------------------------------------

    /// Save the current remote pane as a site in the site manager (root
    /// folder), remembering the current directory. Credentials from the live
    /// spec are stored in the keyring when present.
    pub fn bookmark_current(self: &Rc<Self>) {
        let pane = self.active_pane();
        let Backend::Remote(id) = pane.backend() else {
            self.toast(&tr!("Connect to a server first"));
            return;
        };
        let Some(spec) = self.session_specs.borrow().get(&id).cloned() else {
            return;
        };
        let mut site = Site::new(spec.host.clone(), spec.host.clone());
        site.port = spec.port;
        site.user = spec.user.clone();
        site.auth = spec.auth;
        site.identity_file = spec.identity_file.clone();
        site.protocol = spec.protocol;
        site.elevation = spec.elevation;
        site.remote_dir = Some(pane.current_dir());

        let secret = match &spec.secret {
            Some(value) if !value.is_empty() => SecretUpdate::Set(value.clone()),
            _ => SecretUpdate::Clear,
        };
        site.has_secret = matches!(secret, SecretUpdate::Set(_));
        self.save_site(site, secret, "");
    }

    /// Fire sound + desktop notification when a transfer finishes. Done and
    /// Failed notify (once each, since terminal states are emitted once);
    /// running/paused/cancelled stay quiet. The editor's own jobs skip the
    /// sound: opening a remote file and saving it are transfers underneath,
    /// but not ones the user started.
    fn on_transfer_snapshot(self: &Rc<Self>, snapshot: &linuxscp::types::TransferSnapshot) {
        let (sound, desktop) = {
            let s = self.settings.borrow();
            (s.notify_sound, s.notify_desktop)
        };
        let Some(plan) = crate::ui::notify::completion_plan(
            snapshot.kind,
            snapshot.state,
            self.edit.owns_job(snapshot.id),
            sound,
            desktop,
        ) else {
            return;
        };
        let detail = if plan.success {
            format!(
                "{} — {}",
                snapshot.title,
                crate::ui::entry_object::format_size(snapshot.total_bytes)
            )
        } else {
            snapshot
                .error
                .clone()
                .unwrap_or_else(|| snapshot.title.clone())
        };
        crate::ui::notify::run_plan(&self.notifier, &plan, &detail);
    }

    #[allow(clippy::type_complexity)]
    fn spawn_event_loop(self: &Rc<Self>, events_rx: async_channel::Receiver<Event>) {
        let this = self.clone();
        glib::spawn_future_local(async move {
            while let Ok(event) = events_rx.recv().await {
                match event {
                    Event::Prompt(request) => prompts::show_prompt(&this.window, request),
                    Event::Conflict(request) => prompts::show_conflict(&this.window, request),
                    Event::TransferUpdate(snapshot) => {
                        // Keep this ahead of `on_job_terminal`: it asks the
                        // edit manager whether the job is one of its own,
                        // and the manager forgets a job once it has ended.
                        this.on_transfer_snapshot(&snapshot);
                        // Edit downloads/uploads piggyback on the queue;
                        // the manager reacts when its jobs finish.
                        this.edit.on_job_terminal(&snapshot);
                        this.queue.update(snapshot);
                    }
                    Event::SessionClosed { id, reason } => {
                        sessions::forget(id);
                        let spec = this.session_specs.borrow_mut().remove(&id);
                        let mut affected: Vec<Rc<Pane>> = Vec::new();
                        for ws in this.workspaces.borrow().iter() {
                            for pane in ws.panes() {
                                if pane.session_id() == Some(id) {
                                    affected.push(pane);
                                }
                            }
                        }
                        let start = this.local_start_dir();
                        for pane in &affected {
                            pane.to_local(start.clone());
                            if let Some(ws) = this.workspace_of_pane(pane) {
                                this.refresh_tab_title(&ws);
                            }
                        }
                        // Offer a one-click reconnect for unexpected drops.
                        match (spec, affected.into_iter().next()) {
                            (Some(spec), Some(pane)) => {
                                let toast = adw::Toast::new(&tr!("Connection lost: {}", reason));
                                toast.set_button_label(Some(&tr!("Reconnect")));
                                toast.set_timeout(8);
                                let this2 = this.clone();
                                toast.connect_button_clicked(move |_| {
                                    this2.connect_session(pane.clone(), spec.clone());
                                });
                                this.toasts.add_toast(toast);
                            }
                            _ => this.toast(&tr!("Connection lost: {}", reason)),
                        }
                    }
                }
            }
        });
    }
}

/// Open a terminal window on macOS, in a folder or running a command (full
/// argv): in Terminal, or in the terminal application named in the settings.
#[cfg(target_os = "macos")]
fn spawn_terminal(
    configured: Option<&str>,
    workdir: Option<&str>,
    command: Option<Vec<String>>,
) -> std::io::Result<()> {
    let app = configured.unwrap_or("Terminal");
    let mut open = std::process::Command::new("/usr/bin/open");
    open.arg("-a").arg(app);
    match command {
        // A terminal application runs a .command file in a new window.
        Some(argv) => open.arg(command_file(&argv)?),
        // Opened with a folder, it starts a shell there.
        None => open.arg(workdir.unwrap_or(".")),
    };
    // `open` hands over to the application and returns at once.
    let status = open.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("open -a {app}: {status}")))
    }
}

/// Write the script that runs `argv` to a file only this user can read, for
/// a terminal application to run. The script removes the file when it runs.
#[cfg(target_os = "macos")]
fn command_file(argv: &[String]) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let dir = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("linuxscp")
        .join("terminal");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let path = dir.join(format!(
        "linuxscp-{}-{}.command",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    // One that an earlier process with this id never got to run.
    let _ = std::fs::remove_file(&path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&path)?;
    file.write_all(ssh::terminal::script(argv).as_bytes())?;
    Ok(path)
}

/// Launch a terminal emulator, optionally in a working directory or running
/// a command (full argv). Tries a configured terminal first, then common ones.
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)] // kept as the external-emulator fallback; Linux uses the embedded pane
fn spawn_terminal(
    configured: Option<&str>,
    workdir: Option<&str>,
    command: Option<Vec<String>>,
) -> std::io::Result<()> {
    // (binary, arg that precedes a command to execute)
    const CANDIDATES: &[(&str, &str)] = &[
        ("kgx", "-e"), // GNOME Console
        ("gnome-terminal", "--"),
        ("ptyxis", "--"),
        ("konsole", "-e"),
        ("xterm", "-e"),
        ("alacritty", "-e"),
        ("kitty", ""),
    ];

    let pick = |bin: &str| which(bin);

    let (bin, exec_flag) = configured
        .and_then(|c| pick(c).map(|_| (c.to_string(), "-e".to_string())))
        .or_else(|| {
            CANDIDATES
                .iter()
                .find(|(b, _)| pick(b).is_some())
                .map(|(b, f)| (b.to_string(), f.to_string()))
        })
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "no terminal emulator found")
        })?;

    let mut cmd = std::process::Command::new(&bin);
    if let Some(dir) = workdir {
        cmd.current_dir(dir);
    }
    if let Some(argv) = command {
        if !exec_flag.is_empty() {
            cmd.arg(&exec_flag);
        }
        cmd.args(argv);
    }
    cmd.spawn().map(|_| ())
}

/// The first file named `bin` on `PATH`.
pub(crate) fn which(bin: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|p| p.join(bin))
            .find(|p| p.is_file())
    })
}

fn themed_icon(name: &str) -> gio::ThemedIcon {
    gio::ThemedIcon::new(name)
}
