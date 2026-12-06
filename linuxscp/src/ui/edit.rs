//! WinSCP-style double-click editing. Files open in the system's default
//! text editor (whatever handles text/plain — even for images, matching
//! WinSCP). Local files open in place; remote files are downloaded to a
//! private temp copy that is watched, and every save is uploaded straight
//! back to the server, so editing a remote config file is just
//! double-click → edit → save.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib};

use super::entry_object::format_size;
use linuxscp::runtime::runtime;
use linuxscp::tr;
use linuxscp::types::{
    Backend, Event, FsEntry, SessionId, TransferId, TransferRequest, TransferSnapshot,
    TransferState,
};
use linuxscp::{fsops, transfers};

/// Files bigger than this prompt before opening, WinSCP style: the whole
/// file has to come down (and go back up on every save), and text editors
/// get slow with huge buffers.
const WARN_SIZE: u64 = 10 * 1024 * 1024;

/// Quiet period after the last change event before uploading, so editors
/// that save in several steps (write a temp file, rename it into place)
/// trigger one upload rather than a burst.
const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

/// A remote file being edited, keyed by session + full remote path.
type Key = (SessionId, String);

/// Watch state for one remote file's local temp copy.
struct EditSession {
    /// The remote side the saves go back to.
    backend: Backend,
    /// Remote directory the file lives in (upload destination).
    remote_dir: String,
    /// The temp copy handed to the editor.
    local_path: PathBuf,
    /// Remote version this temp copy was downloaded from.
    remote_version: Cell<RemoteVersion>,
    /// The gio watch on the temp copy; cancelled explicitly when the
    /// session is torn down for a re-download.
    monitor: gio::FileMonitor,
    /// Pending debounce timer for change events.
    debounce: RefCell<Option<glib::SourceId>>,
    /// An upload is currently in flight.
    uploading: Cell<bool>,
    /// Saved again while uploading; re-upload when the current one ends.
    dirty: Cell<bool>,
}

/// A queue job started on behalf of the editor, resolved when the app's
/// event loop sees its terminal snapshot.
enum Pending {
    /// Download finishing → start watching and launch the editor.
    Download(PendingDownload),
    /// Upload finishing → release the in-flight flag, flush a dirty save.
    Upload(Key),
}

struct PendingDownload {
    key: Key,
    backend: Backend,
    remote_dir: String,
    local_path: PathBuf,
    remote_version: RemoteVersion,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RemoteVersion {
    size: u64,
    mtime: Option<i64>,
}

impl RemoteVersion {
    fn from_entry(entry: &FsEntry) -> Self {
        Self {
            size: entry.size,
            mtime: entry.mtime,
        }
    }
}

pub struct EditManager {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    events_tx: async_channel::Sender<Event>,
    sessions: RefCell<HashMap<Key, Rc<EditSession>>>,
    pending: RefCell<HashMap<TransferId, Pending>>,
}

impl EditManager {
    pub fn new(
        window: &adw::ApplicationWindow,
        toasts: &adw::ToastOverlay,
        events_tx: async_channel::Sender<Event>,
    ) -> Rc<Self> {
        // Stale copies from previous runs: the app is single-instance and
        // every live edit re-downloads on startup anyway, so clear them
        // rather than let temp copies of remote files pile up on disk.
        std::fs::remove_dir_all(cache_root()).ok();
        Rc::new(Self {
            window: window.clone(),
            toasts: toasts.clone(),
            events_tx,
            sessions: RefCell::new(HashMap::new()),
            pending: RefCell::new(HashMap::new()),
        })
    }

    /// Entry point for an activated (double-clicked) file.
    pub fn open(self: &Rc<Self>, backend: Backend, entry: FsEntry) {
        if entry.size > WARN_SIZE {
            let this = self.clone();
            confirm_large(&self.window, &entry, move |entry| {
                this.begin(backend, entry);
            });
        } else {
            self.begin(backend, entry);
        }
    }

    fn begin(self: &Rc<Self>, backend: Backend, entry: FsEntry) {
        match backend {
            // Local saves already land in place; no copy, no watching.
            Backend::Local => self.launch_editor(Path::new(&entry.path)),
            Backend::Remote(id) => self.open_remote(id, entry),
        }
    }

    fn open_remote(self: &Rc<Self>, id: SessionId, entry: FsEntry) {
        let key: Key = (id, entry.path.clone());
        // Already being edited: reopen the existing copy so unsaved changes
        // sitting in the editor aren't clobbered by a fresh download.
        let remote_version = RemoteVersion::from_entry(&entry);
        let existing = { self.sessions.borrow().get(&key).cloned() };
        if let Some(session) = existing {
            if session.remote_version.get() == remote_version {
                self.launch_editor(&session.local_path);
                return;
            }
            if session.uploading.get() || session.dirty.get() || session.debounce.borrow().is_some()
            {
                self.toast(&tr!(
                    "That file is still being saved; try again when the upload finishes."
                ));
                self.launch_editor(&session.local_path);
                return;
            }
            session.monitor.cancel();
            if let Some(timer) = session.debounce.borrow_mut().take() {
                timer.remove();
            }
            self.sessions.borrow_mut().remove(&key);
        }
        // Download already on its way; the editor opens when it lands.
        let downloading = self
            .pending
            .borrow()
            .values()
            .any(|p| matches!(p, Pending::Download(dl) if dl.key == key));
        if downloading {
            return;
        }

        let remote_dir = fsops::parent(&entry.path);
        let local_dir = session_dir(id, &remote_dir);
        if let Err(err) = std::fs::create_dir_all(&local_dir) {
            self.toast(&tr!("Could not create a temp folder: {}", err));
            return;
        }
        let local_path = local_dir.join(&entry.name);
        let job = transfers::start(
            TransferRequest {
                src_backend: Backend::Remote(id),
                dst_backend: Backend::Local,
                items: vec![entry],
                dst_dir: local_dir.to_string_lossy().into_owned(),
                move_src: false,
                // A leftover copy of the same file is not worth a prompt.
                overwrite: true,
                overwrite_in_place: true,
            },
            self.events_tx.clone(),
        );
        self.pending.borrow_mut().insert(
            job,
            Pending::Download(PendingDownload {
                key,
                backend: Backend::Remote(id),
                remote_dir,
                local_path,
                remote_version,
            }),
        );
    }

    /// Whether `id` is a queue job this manager started: the download behind
    /// opening a file, or the upload of a save. Holds until the job has
    /// ended and [`Self::on_job_terminal`] has dealt with it.
    pub fn owns_job(&self, id: TransferId) -> bool {
        self.pending.borrow().contains_key(&id)
    }

    /// Called by the app's event loop for every transfer snapshot; reacts
    /// once per tracked job, when it reaches a terminal state.
    pub fn on_job_terminal(self: &Rc<Self>, snapshot: &TransferSnapshot) {
        if !snapshot.state.is_terminal() {
            return;
        }
        let Some(pending) = self.pending.borrow_mut().remove(&snapshot.id) else {
            return;
        };
        match pending {
            Pending::Download(dl) => {
                // Failures/cancellations already show on the queue row.
                if snapshot.state == TransferState::Done {
                    self.watch_and_open(dl);
                }
            }
            Pending::Upload(key) => {
                let session = self.sessions.borrow().get(&key).cloned();
                if let Some(session) = session {
                    let this = self.clone();
                    let remote_path = key.1.clone();
                    let backend = session.backend;
                    glib::spawn_future_local(async move {
                        // Learn the version we just produced so the next
                        // reopen doesn't mistake our own save for a remote
                        // change.
                        let stat = runtime()
                            .spawn(async move { fsops::stat(backend, &remote_path).await })
                            .await;
                        if let Ok(Ok(entry)) = stat {
                            session
                                .remote_version
                                .set(RemoteVersion::from_entry(&entry));
                        }
                        // Stay "uploading" until here: a save landing during
                        // the stat is parked in `dirty` and flushed once below,
                        // rather than racing a second in-place upload.
                        session.uploading.set(false);
                        if session.dirty.take() {
                            this.start_upload(key);
                        }
                    });
                }
            }
        }
    }

    /// The temp copy is on disk: watch it for saves and hand it to the
    /// editor.
    fn watch_and_open(self: &Rc<Self>, dl: PendingDownload) {
        let monitor = match gio::File::for_path(&dl.local_path)
            .monitor_file(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        {
            Ok(monitor) => monitor,
            Err(err) => {
                self.toast(&tr!("Could not watch the temp copy: {}", err));
                return;
            }
        };

        let session = Rc::new(EditSession {
            backend: dl.backend,
            remote_dir: dl.remote_dir,
            local_path: dl.local_path.clone(),
            remote_version: Cell::new(dl.remote_version),
            monitor: monitor.clone(),
            debounce: RefCell::new(None),
            uploading: Cell::new(false),
            dirty: Cell::new(false),
        });

        {
            let this = self.clone();
            let key = dl.key.clone();
            let session = Rc::downgrade(&session);
            monitor.connect_changed(move |_, _, _, event| {
                use gio::FileMonitorEvent as E;
                // Editors save as plain writes (Changed/ChangesDoneHint) or
                // atomically by renaming a temp file over ours (Created /
                // Renamed / MovedIn with WATCH_MOVES). Ignore the Deleted
                // half of an atomic save and attribute-only changes.
                if !matches!(
                    event,
                    E::Changed | E::ChangesDoneHint | E::Created | E::Renamed | E::MovedIn
                ) {
                    return;
                }
                let Some(session) = session.upgrade() else {
                    return;
                };
                // Restart the debounce window on every event in the burst.
                if let Some(old) = session.debounce.borrow_mut().take() {
                    old.remove();
                }
                let this = this.clone();
                let key = key.clone();
                let session_for_timer = session.clone();
                let source = glib::timeout_add_local_once(SAVE_DEBOUNCE, move || {
                    // The timer has fired; it must not be removed again.
                    session_for_timer.debounce.borrow_mut().take();
                    if session_for_timer.uploading.get() {
                        session_for_timer.dirty.set(true);
                    } else {
                        this.start_upload(key);
                    }
                });
                *session.debounce.borrow_mut() = Some(source);
            });
        }

        self.sessions.borrow_mut().insert(dl.key, session);
        self.launch_editor(&dl.local_path);
    }

    /// Send the saved temp copy back to the server as a regular queue job
    /// (green up-arrow, progress, error reporting for free).
    fn start_upload(self: &Rc<Self>, key: Key) {
        let Some(session) = self.sessions.borrow().get(&key).cloned() else {
            return;
        };
        session.uploading.set(true);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let local = session.local_path.to_string_lossy().into_owned();
            let stat = runtime()
                .spawn(async move { fsops::stat(Backend::Local, &local).await })
                .await;
            match stat {
                Ok(Ok(entry)) => {
                    let job = transfers::start(
                        TransferRequest {
                            src_backend: Backend::Local,
                            dst_backend: session.backend,
                            items: vec![entry],
                            dst_dir: session.remote_dir.clone(),
                            move_src: false,
                            // Keep the remote inode for editor saves. This trades
                            // atomic staging for preserving editor watches,
                            // ownership, and hard links; an interrupted upload
                            // can therefore leave a truncated remote file.
                            overwrite: true,
                            overwrite_in_place: true,
                        },
                        this.events_tx.clone(),
                    );
                    this.pending.borrow_mut().insert(job, Pending::Upload(key));
                }
                Ok(Err(err)) => {
                    session.uploading.set(false);
                    this.toast(&tr!(
                        "Could not read the saved file: {}",
                        format!("{err:#}")
                    ));
                }
                Err(err) => {
                    session.uploading.set(false);
                    this.toast(&err.to_string());
                }
            }
        });
    }

    /// macOS: `open -t` is the system's way of saying "in the default text
    /// editor, whatever kind of file this is", which is what the other
    /// systems are asked for too.
    #[cfg(target_os = "macos")]
    fn launch_editor(&self, path: &Path) {
        let opened = std::process::Command::new("/usr/bin/open")
            .arg("-t")
            .arg(path)
            .status();
        match opened {
            Ok(status) if status.success() => {}
            Ok(status) => self.toast(&tr!("Could not open the editor: {}", status)),
            Err(err) => self.toast(&tr!("Could not open the editor: {}", err)),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn launch_editor(&self, path: &Path) {
        let file = gio::File::for_path(path);
        if linuxscp::sandbox::is_flatpak() {
            self.launch_through_the_desktop(&file);
            return;
        }
        // Always the text editor — WinSCP opens everything (even images)
        // in the editor on double-click.
        let Some(app) = gio::AppInfo::default_for_type("text/plain", false) else {
            self.toast(&tr!("No default text editor is configured"));
            return;
        };
        let context = gtk::prelude::WidgetExt::display(&self.window).app_launch_context();
        if let Err(err) = app.launch(&[file], Some(&context)) {
            self.toast(&tr!("Could not open the editor: {}", err));
        }
    }

    /// Open `file` from inside a Flatpak, where the applications of the
    /// desktop can be neither seen nor started. The desktop is asked to
    /// open the file, with whatever it has set for that kind of file (or
    /// after asking), and to let that application write to it: the saves
    /// are what gets uploaded.
    #[cfg(not(target_os = "macos"))]
    fn launch_through_the_desktop(&self, file: &gio::File) {
        let launcher = gtk::FileLauncher::new(Some(file));
        // A property of GTK 4.14 and later, which every Flatpak runtime
        // this is built for has. Set by name, so that the build outside
        // the sandbox goes on needing no more than GTK 4.12.
        if launcher.find_property("writable").is_some() {
            launcher.set_property("writable", true);
        }
        let toasts = self.toasts.clone();
        launcher.launch(Some(&self.window), gio::Cancellable::NONE, move |result| {
            match result {
                Ok(()) => {}
                // Closing the "open with" dialog is an answer, not an error.
                Err(err) if err.matches(gtk::DialogError::Dismissed) => {}
                Err(err) => {
                    toasts.add_toast(adw::Toast::new(&tr!("Could not open the editor: {}", err)));
                }
            }
        });
    }

    fn toast(&self, message: &str) {
        self.toasts.add_toast(adw::Toast::new(message));
    }
}

/// WinSCP-style size warning before opening a big file.
fn confirm_large(
    parent: &impl IsA<gtk::Widget>,
    entry: &FsEntry,
    on_confirm: impl Fn(FsEntry) + 'static,
) {
    let dialog = adw::AlertDialog::builder()
        .heading(tr!("Open Large File?"))
        .body(tr!(
            "\u{201c}{}\u{201d} is {}. Large files can be slow to open and edit.",
            entry.name,
            format_size(entry.size),
        ))
        .close_response("cancel")
        .default_response("cancel")
        .build();
    dialog.add_response("cancel", &tr!("Cancel"));
    dialog.add_response("open", &tr!("Open Anyway"));
    dialog.set_response_appearance("open", adw::ResponseAppearance::Suggested);
    let entry = entry.clone();
    dialog.connect_response(None, move |dialog, response| {
        if response == "open" {
            on_confirm(entry.clone());
        }
        dialog.close();
    });
    dialog.present(Some(parent));
}

/// Root of all temp copies: `~/.cache/linuxscp/edit`.
fn cache_root() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("linuxscp")
        .join("edit")
}

/// Directory for one remote directory's temp copies. The real file name is
/// kept (editors show it and pick syntax highlighting from it); the remote
/// directory is hashed so same-named files from different folders coexist.
fn session_dir(id: SessionId, remote_dir: &str) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    remote_dir.hash(&mut hasher);
    cache_root()
        .join(id.to_string())
        .join(format!("{:016x}", hasher.finish()))
}
