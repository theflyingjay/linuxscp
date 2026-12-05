//! Lightweight JSON settings persisted under the XDG config dir. We avoid
//! GSettings/gschema so the app runs from a plain `cargo run` with no
//! install step.
//!
//! The site manager stores an in-app tree of folders and saved connections
//! (WinSCP-style). Passwords and key passphrases are never written here;
//! they live in the OS keyring keyed by the site id (see [`crate::secrets`]).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::types::{AuthMethod, ConnectSpec, Elevation, Protocol};

/// A saved connection in the site manager.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Site {
    #[serde(default = "new_id")]
    pub id: String,
    pub name: String,
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub auth: AuthMethod,
    #[serde(default)]
    pub identity_file: Option<String>,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub elevation: Elevation,
    #[serde(default)]
    pub remote_dir: Option<String>,
    /// True if a secret (password/passphrase) is stored in the keyring.
    #[serde(default)]
    pub has_secret: bool,
}

impl Site {
    pub fn new(name: impl Into<String>, host: impl Into<String>) -> Self {
        Self {
            id: new_id(),
            name: name.into(),
            host: host.into(),
            port: None,
            user: None,
            auth: AuthMethod::Agent,
            identity_file: None,
            protocol: Protocol::Sftp,
            elevation: Elevation::None,
            remote_dir: None,
            has_secret: false,
        }
    }

    /// Human-readable "user@host:port" summary for list subtitles.
    pub fn summary(&self) -> String {
        let mut s = String::new();
        if let Some(user) = self.user.as_deref().filter(|u| !u.is_empty()) {
            s.push_str(user);
            s.push('@');
        }
        s.push_str(&self.host);
        if let Some(port) = self.port {
            s.push_str(&format!(":{port}"));
        }
        s
    }

    /// Case-insensitive match against the name, host, and user, for the
    /// site-manager search box. `query` must already be lowercase.
    pub fn matches(&self, query: &str) -> bool {
        query.is_empty()
            || self.name.to_lowercase().contains(query)
            || self.host.to_lowercase().contains(query)
            || self
                .user
                .as_deref()
                .is_some_and(|u| u.to_lowercase().contains(query))
    }

    /// Build a connection spec from this site. The secret (if any) is loaded
    /// separately by the caller and assigned to `spec.secret`.
    pub fn to_spec(&self) -> ConnectSpec {
        ConnectSpec {
            host: self.host.clone(),
            port: self.port,
            user: self.user.clone().filter(|u| !u.is_empty()),
            auth: self.auth,
            identity_file: self.identity_file.clone().filter(|p| !p.is_empty()),
            protocol: self.protocol,
            elevation: self.elevation,
            remote_dir: self.remote_dir.clone().filter(|d| !d.is_empty()),
            sftp_server_path: None,
            extra_ssh_args: Vec::new(),
            secret: None,
            display_name: self.name.clone(),
        }
    }
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// A folder in the site tree. Folders nest arbitrarily and hold sites.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Folder {
    #[serde(default = "new_id")]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub folders: Vec<Folder>,
    #[serde(default)]
    pub sites: Vec<Site>,
}

impl Default for Folder {
    fn default() -> Self {
        // A fresh, unique id so programmatically-created folders never
        // collide (an empty id would match the root and every sibling).
        Self {
            id: new_id(),
            name: String::new(),
            folders: Vec::new(),
            sites: Vec::new(),
        }
    }
}

impl Folder {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    /// Depth-first iterator over every site in this subtree.
    pub fn all_sites(&self) -> Vec<&Site> {
        let mut out: Vec<&Site> = self.sites.iter().collect();
        for folder in &self.folders {
            out.extend(folder.all_sites());
        }
        out
    }

    /// Total number of sites in this subtree.
    pub fn site_count(&self) -> usize {
        self.sites.len() + self.folders.iter().map(|f| f.site_count()).sum::<usize>()
    }

    /// Mutable ref to the folder identified by `id`, falling back to self
    /// when the id is empty or not found. Handy for "add under parent (or
    /// root)" without tripping the borrow checker at the call site.
    pub fn folder_or_root_mut(&mut self, id: &str) -> &mut Folder {
        if id.is_empty() || self.find_folder_mut(id).is_none() {
            return self;
        }
        self.find_folder_mut(id).unwrap()
    }

    /// Find a folder by id anywhere in the subtree (including self).
    pub fn find_folder_mut(&mut self, id: &str) -> Option<&mut Folder> {
        if self.id == id {
            return Some(self);
        }
        for folder in &mut self.folders {
            if let Some(found) = folder.find_folder_mut(id) {
                return Some(found);
            }
        }
        None
    }

    /// Immutable [`Self::find_folder_mut`].
    pub fn find_folder(&self, id: &str) -> Option<&Folder> {
        if self.id == id {
            return Some(self);
        }
        self.folders.iter().find_map(|f| f.find_folder(id))
    }

    /// Remove a site by id from anywhere in the subtree; returns it.
    pub fn remove_site(&mut self, id: &str) -> Option<Site> {
        if let Some(pos) = self.sites.iter().position(|s| s.id == id) {
            return Some(self.sites.remove(pos));
        }
        for folder in &mut self.folders {
            if let Some(site) = folder.remove_site(id) {
                return Some(site);
            }
        }
        None
    }

    /// Update a site in place by id; returns true if found.
    pub fn update_site(&mut self, site: Site) -> bool {
        if let Some(existing) = self.sites.iter_mut().find(|s| s.id == site.id) {
            *existing = site;
            return true;
        }
        for folder in &mut self.folders {
            if folder.update_site(site.clone()) {
                return true;
            }
        }
        false
    }

    /// Id of the folder directly containing `child_id` (a site or subfolder).
    pub fn parent_id_of(&self, child_id: &str) -> Option<String> {
        if self.sites.iter().any(|s| s.id == child_id)
            || self.folders.iter().any(|f| f.id == child_id)
        {
            return Some(self.id.clone());
        }
        self.folders.iter().find_map(|f| f.parent_id_of(child_id))
    }

    /// Id of the site immediately after `site_id` in the same folder.
    pub fn next_site_id_of(&self, site_id: &str) -> Option<String> {
        if let Some(pos) = self.sites.iter().position(|site| site.id == site_id) {
            return self.sites.get(pos + 1).map(|site| site.id.clone());
        }
        self.folders
            .iter()
            .find_map(|folder| folder.next_site_id_of(site_id))
    }

    /// Copy of this subtree keeping only what matches `query` (lowercase):
    /// matching sites, plus folders that match by name (kept whole) or that
    /// contain a match somewhere below. An empty query returns everything.
    pub fn filtered(&self, query: &str) -> Folder {
        if query.is_empty() {
            return self.clone();
        }
        let mut out = Folder {
            id: self.id.clone(),
            name: self.name.clone(),
            folders: Vec::new(),
            sites: Vec::new(),
        };
        for sub in &self.folders {
            if sub.name.to_lowercase().contains(query) {
                out.folders.push(sub.clone());
                continue;
            }
            let pruned = sub.filtered(query);
            if !pruned.folders.is_empty() || !pruned.sites.is_empty() {
                out.folders.push(pruned);
            }
        }
        for site in &self.sites {
            if site.matches(query) {
                out.sites.push(site.clone());
            }
        }
        out
    }

    /// Move a site into the folder `dest_id` (the root when empty or
    /// unknown), inserting it immediately before `before_id` when that site
    /// is found there (drag-and-drop reordering), otherwise appended to the
    /// end. Returns true when the site actually moved.
    pub fn move_site_to(&mut self, site_id: &str, dest_id: &str, before_id: Option<&str>) -> bool {
        self.move_site_to_impl(site_id, dest_id, before_id, false)
    }

    /// Move a site to the end of `dest_id`, even when it is already there.
    pub fn move_site_to_end(&mut self, site_id: &str, dest_id: &str) -> bool {
        self.move_site_to_impl(site_id, dest_id, None, true)
    }

    fn move_site_to_impl(
        &mut self,
        site_id: &str,
        dest_id: &str,
        before_id: Option<&str>,
        allow_same_parent_end: bool,
    ) -> bool {
        if before_id == Some(site_id) {
            return false; // dropped onto itself
        }
        let dest = self.folder_or_root_mut(dest_id).id.clone();
        if before_id.is_none()
            && !allow_same_parent_end
            && self.parent_id_of(site_id) == Some(dest.clone())
        {
            return false;
        }
        let Some(site) = self.remove_site(site_id) else {
            return false;
        };
        let dest_folder = self.folder_or_root_mut(&dest);
        let pos = before_id
            .and_then(|id| dest_folder.sites.iter().position(|s| s.id == id))
            .unwrap_or(dest_folder.sites.len());
        dest_folder.sites.insert(pos, site);
        true
    }

    /// Move a folder (subtree and all, sites included) into the folder
    /// `dest_id` (the root when empty or unknown), inserting it before
    /// `before_id` when that sibling is found there. Rejects moves into the
    /// folder itself or anywhere below it. Returns true when it moved.
    pub fn move_folder_to(
        &mut self,
        folder_id: &str,
        dest_id: &str,
        before_id: Option<&str>,
    ) -> bool {
        if folder_id == self.id {
            return false; // the root itself never moves
        }
        if before_id == Some(folder_id) {
            return false; // dropped onto itself
        }
        let dest = self.folder_or_root_mut(dest_id).id.clone();
        // No-ops and cycles: onto itself, into its own subtree, or into the
        // folder it is already in.
        let Some(moving) = self.find_folder(folder_id) else {
            return false;
        };
        if moving.find_folder(&dest).is_some() {
            return false;
        }
        if before_id.is_none() && self.parent_id_of(folder_id) == Some(dest.clone()) {
            return false;
        }
        let Some(folder) = self.remove_folder(folder_id) else {
            return false;
        };
        let dest_folder = self.folder_or_root_mut(&dest);
        let pos = before_id
            .and_then(|id| dest_folder.folders.iter().position(|f| f.id == id))
            .unwrap_or(dest_folder.folders.len());
        dest_folder.folders.insert(pos, folder);
        true
    }

    /// Remove a (non-root) folder by id from the subtree; returns it.
    pub fn remove_folder(&mut self, id: &str) -> Option<Folder> {
        if let Some(pos) = self.folders.iter().position(|f| f.id == id) {
            return Some(self.folders.remove(pos));
        }
        for folder in &mut self.folders {
            if let Some(removed) = folder.remove_folder(id) {
                return Some(removed);
            }
        }
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub show_hidden: bool,
    /// Root of the site-manager tree; its own name is unused.
    #[serde(default)]
    pub sites: Folder,
    /// Legacy flat bookmarks, migrated into `sites` on load.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bookmarks: Vec<LegacyBookmark>,
    /// Preferred terminal command; `None` = auto-detect.
    #[serde(default)]
    pub terminal: Option<String>,
    #[serde(default)]
    pub left_width: Option<i32>,
    /// Height the transfer queue was last dragged to, in pixels.
    #[serde(default)]
    pub queue_height: Option<i32>,
    /// Play a sound when a transfer completes.
    #[serde(default = "enabled")]
    pub notify_sound: bool,
    /// Send a desktop notification when a transfer completes.
    #[serde(default = "enabled")]
    pub notify_desktop: bool,
    /// Show the saved site's name on the tab instead of its host.
    #[serde(default)]
    pub tab_shows_name: bool,
    /// Interface language as a gettext locale name (`zh_CN`, `en`, …).
    /// `None` follows the system locale.
    #[serde(default)]
    pub language: Option<String>,
    /// Folder local panes open in; `None` means the home folder. Read it
    /// through [`Settings::start_dir`].
    #[serde(default)]
    pub local_start_dir: Option<String>,
    /// Bookmarked local folders, in the order they were added. Read them
    /// through [`Settings::bookmarked_dirs`]. (`bookmarks` is taken: it is
    /// the legacy site list above.)
    #[serde(default)]
    pub local_bookmarks: Vec<String>,
    /// Who to become on a host picked from the `~/.ssh/config` list. A
    /// saved site keeps that choice with it; these hosts have no site, so
    /// one preference speaks for all of them. Yourself until it is
    /// changed, which is how these hosts were connected to before there
    /// was a choice. Applied by [`Settings::host_spec`].
    #[serde(default)]
    pub host_elevation: Elevation,
}

fn enabled() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            show_hidden: false,
            sites: Folder::default(),
            bookmarks: Vec::new(),
            terminal: None,
            left_width: None,
            queue_height: None,
            notify_sound: true,
            notify_desktop: true,
            tab_shows_name: false,
            language: None,
            local_start_dir: None,
            local_bookmarks: Vec::new(),
            host_elevation: Elevation::None,
        }
    }
}

/// True for a saved local folder that can be used as given.
///
/// `settings.json` is user-editable, so only an absolute path counts: a
/// relative one would be resolved against wherever the app happened to be
/// started. Nor can a path hold a NUL byte.
fn is_usable_dir(dir: &str) -> bool {
    std::path::Path::new(dir).is_absolute() && !dir.contains('\0')
}

/// Old bookmark format (pre-site-manager). Kept only for migration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyBookmark {
    pub label: String,
    pub host: String,
    #[serde(default)]
    pub elevation: Elevation,
    #[serde(default)]
    pub remote_dir: Option<String>,
}

fn config_path() -> PathBuf {
    let dir = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("linuxscp");
    let _ = std::fs::create_dir_all(&dir);
    dir.join("settings.json")
}

impl Settings {
    pub fn load() -> Self {
        let mut settings: Settings = std::fs::read_to_string(config_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        settings.migrate_bookmarks();
        settings
    }

    /// Fold any legacy flat bookmarks into the site tree root, once.
    fn migrate_bookmarks(&mut self) {
        if self.fold_legacy_bookmarks() {
            self.save();
        }
    }

    /// The in-memory half of [`Self::migrate_bookmarks`]. Returns true if
    /// there was anything to fold.
    fn fold_legacy_bookmarks(&mut self) -> bool {
        if self.bookmarks.is_empty() {
            return false;
        }
        for bookmark in std::mem::take(&mut self.bookmarks) {
            let mut site = Site::new(bookmark.label, bookmark.host);
            site.elevation = bookmark.elevation;
            site.remote_dir = bookmark.remote_dir;
            self.sites.sites.push(site);
        }
        true
    }

    pub fn save(&self) {
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(config_path(), json);
        }
    }

    /// The folder local panes open in, if one is set and usable as given
    /// (an absolute path). `None` means the home folder.
    pub fn start_dir(&self) -> Option<&str> {
        self.local_start_dir
            .as_deref()
            .filter(|dir| is_usable_dir(dir))
    }

    /// The bookmarked local folders, in the order they were added, leaving
    /// out any that are not usable as given (absolute paths).
    pub fn bookmarked_dirs(&self) -> impl Iterator<Item = &str> {
        self.local_bookmarks
            .iter()
            .map(String::as_str)
            .filter(|dir| is_usable_dir(dir))
    }

    /// Bookmark a local folder. Returns false, changing nothing, if it is
    /// already bookmarked or is not usable as given.
    pub fn add_local_bookmark(&mut self, dir: &str) -> bool {
        if !is_usable_dir(dir) || self.local_bookmarks.iter().any(|saved| saved == dir) {
            return false;
        }
        self.local_bookmarks.push(dir.to_owned());
        true
    }

    /// Remove a bookmarked local folder. Returns false if it was not one.
    pub fn remove_local_bookmark(&mut self, dir: &str) -> bool {
        let before = self.local_bookmarks.len();
        self.local_bookmarks.retain(|saved| saved != dir);
        self.local_bookmarks.len() != before
    }

    /// A connection spec for the `~/.ssh/config` host `alias`. Everything
    /// about the login is left to ssh and its config, except who to become
    /// once in: that is [`Self::host_elevation`].
    pub fn host_spec(&self, alias: &str) -> ConnectSpec {
        let mut spec = ConnectSpec::new(alias);
        spec.elevation = self.host_elevation;
        spec
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_tree_operations() {
        let mut root = Folder::default();
        let mut prod = Folder {
            name: "Production".into(),
            ..Default::default()
        };
        let prod_id = prod.id.clone();
        prod.sites.push(Site::new("web", "web.example.com"));
        root.folders.push(prod);
        root.sites.push(Site::new("laptop", "laptop.local"));

        assert_eq!(root.site_count(), 2);
        assert_eq!(root.all_sites().len(), 2);

        // Add a site into the nested folder.
        let target = root.find_folder_mut(&prod_id).unwrap();
        target.sites.push(Site::new("db", "db.example.com"));
        assert_eq!(root.site_count(), 3);

        // Remove a nested site.
        let web_id = root.folders[0].sites[0].id.clone();
        let removed = root.remove_site(&web_id).unwrap();
        assert_eq!(removed.name, "web");
        assert_eq!(root.site_count(), 2);

        // Remove the folder (and its remaining site).
        root.remove_folder(&prod_id).unwrap();
        assert_eq!(root.site_count(), 1);
    }

    #[test]
    fn move_site_between_folders() {
        let mut root = Folder::default();
        let prod = Folder::new("Production");
        let prod_id = prod.id.clone();
        root.folders.push(prod);
        root.sites.push(Site::new("web", "web.example.com"));
        let site_id = root.sites[0].id.clone();

        // Root -> folder.
        assert!(root.move_site_to(&site_id, &prod_id, None));
        assert!(root.sites.is_empty());
        assert_eq!(root.folders[0].sites.len(), 1);

        // Already there: no-op.
        assert!(!root.move_site_to(&site_id, &prod_id, None));

        // Folder -> root ("" and the root id both mean root).
        assert!(root.move_site_to(&site_id, "", None));
        assert_eq!(root.sites.len(), 1);
        assert!(root.folders[0].sites.is_empty());

        // Unknown site id: no-op.
        assert!(!root.move_site_to("missing", &prod_id, None));
    }

    #[test]
    fn move_site_reorders_before_target() {
        let mut root = Folder::default();
        root.sites.push(Site::new("a", "a.example.com"));
        root.sites.push(Site::new("b", "b.example.com"));
        root.sites.push(Site::new("c", "c.example.com"));
        let a_id = root.sites[0].id.clone();
        let c_id = root.sites[2].id.clone();

        // Drag "c" before "a": order becomes c, a, b.
        assert!(root.move_site_to(&c_id, "", Some(&a_id)));
        let names: Vec<_> = root.sites.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["c", "a", "b"]);

        // Drag "a" below "b": the last item needs an explicit append.
        let a_id = root.sites[1].id.clone();
        let b_id = root.sites[2].id.clone();
        assert!(root.move_site_to_end(&a_id, ""));
        let names: Vec<_> = root.sites.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["c", "b", "a"]);
        assert_eq!(root.next_site_id_of(&b_id), Some(a_id));

        // Dropping onto itself is a no-op.
        assert!(!root.move_site_to(&c_id, "", Some(&c_id)));
    }

    #[test]
    fn move_folder_carries_subtree_and_rejects_cycles() {
        let mut root = Folder::default();
        let mut prod = Folder::new("Production");
        let prod_id = prod.id.clone();
        let mut backups = Folder::new("Backups");
        let backups_id = backups.id.clone();
        backups.sites.push(Site::new("vault", "vault.internal"));
        prod.folders.push(backups);
        root.folders.push(prod);
        let home = Folder::new("Homelab");
        let home_id = home.id.clone();
        root.folders.push(home);

        // Move Backups (with its site) from Production into Homelab.
        assert!(root.move_folder_to(&backups_id, &home_id, None));
        assert!(root.find_folder(&prod_id).unwrap().folders.is_empty());
        let moved = &root.find_folder(&home_id).unwrap().folders[0];
        assert_eq!(moved.name, "Backups");
        assert_eq!(moved.sites.len(), 1, "sites must travel with the folder");

        // Cycles: into itself, or into its own subtree.
        assert!(!root.move_folder_to(&home_id, &home_id, None));
        assert!(!root.move_folder_to(&home_id, &backups_id, None));

        // Already in the destination: no-op.
        assert!(!root.move_folder_to(&backups_id, &home_id, None));

        // Folder -> root, and the root itself never moves.
        assert!(root.move_folder_to(&backups_id, "", None));
        assert!(root.folders.iter().any(|f| f.id == backups_id));
        let root_id = root.id.clone();
        assert!(!root.move_folder_to(&root_id, &home_id, None));

        let first_id = root.folders[0].id.clone();
        assert!(root.move_folder_to(&home_id, "", Some(&first_id)));
        let names: Vec<_> = root
            .folders
            .iter()
            .map(|folder| folder.name.as_str())
            .collect();
        assert_eq!(names, vec!["Homelab", "Production", "Backups"]);
    }

    #[test]
    fn search_filters_sites_and_folders() {
        let mut root = Folder::default();
        let mut prod = Folder::new("Production");
        prod.sites.push(Site::new("web", "web.example.com"));
        prod.sites.push(Site::new("db", "db.internal"));
        let mut nested = Folder::new("Backups");
        nested.sites.push(Site::new("vault", "vault.internal"));
        prod.folders.push(nested);
        root.folders.push(prod);
        let mut laptop = Site::new("laptop", "laptop.local");
        laptop.user = Some("Jacob".into());
        root.sites.push(laptop);

        // Empty query returns everything.
        assert_eq!(root.filtered("").site_count(), 4);

        // Site match by name keeps only the matching branch.
        let hit = root.filtered("web");
        assert_eq!(hit.site_count(), 1);
        assert_eq!(hit.folders[0].sites[0].name, "web");

        // Match by host and by user (case-insensitive).
        assert_eq!(root.filtered("internal").site_count(), 2);
        assert_eq!(root.filtered("jacob").site_count(), 1);

        // Folder-name match keeps the whole subtree.
        let by_folder = root.filtered("backup");
        assert_eq!(by_folder.site_count(), 1);
        assert_eq!(by_folder.folders[0].folders[0].name, "Backups");

        // No match prunes everything.
        let none = root.filtered("nomatch");
        assert_eq!(none.site_count(), 0);
        assert!(none.folders.is_empty());
    }

    #[test]
    fn site_summary_and_spec() {
        let mut site = Site::new("prod", "example.com");
        site.user = Some("deploy".into());
        site.port = Some(2222);
        assert_eq!(site.summary(), "deploy@example.com:2222");
        let spec = site.to_spec();
        assert_eq!(spec.user.as_deref(), Some("deploy"));
        assert_eq!(spec.port, Some(2222));
    }

    #[test]
    fn settings_saved_before_local_folders_existed_still_load() {
        let settings: Settings = serde_json::from_str(
            r#"{
                "show_hidden": true,
                "sites": { "id": "root", "name": "", "folders": [], "sites": [] },
                "terminal": null,
                "left_width": 640,
                "queue_height": 200,
                "notify_sound": false,
                "notify_desktop": true,
                "tab_shows_name": true
            }"#,
        )
        .unwrap();
        assert!(settings.show_hidden);
        assert_eq!(settings.left_width, Some(640));
        assert_eq!(settings.start_dir(), None);
        assert_eq!(settings.bookmarked_dirs().count(), 0);
    }

    #[test]
    fn local_folders_survive_a_save_and_load() {
        let mut settings = Settings {
            local_start_dir: Some("/srv/projects".into()),
            ..Default::default()
        };
        assert!(settings.add_local_bookmark("/srv/projects"));
        assert!(settings.add_local_bookmark("/srv/downloads"));

        let json = serde_json::to_string_pretty(&settings).unwrap();
        let loaded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.start_dir(), Some("/srv/projects"));
        assert_eq!(
            loaded.bookmarked_dirs().collect::<Vec<_>>(),
            vec!["/srv/projects", "/srv/downloads"]
        );
    }

    #[test]
    fn only_an_absolute_start_folder_counts() {
        let with = |dir: &str| Settings {
            local_start_dir: Some(dir.into()),
            ..Default::default()
        };
        assert_eq!(with("/srv/projects").start_dir(), Some("/srv/projects"));
        assert_eq!(with("/").start_dir(), Some("/"));
        // The saved value comes from a user-editable file: these would be
        // resolved against wherever the app happened to be started.
        assert_eq!(with("").start_dir(), None);
        assert_eq!(with("projects").start_dir(), None);
        assert_eq!(with("../projects").start_dir(), None);
        assert_eq!(with("~/projects").start_dir(), None);
        assert_eq!(with("/srv/pro\0jects").start_dir(), None);
        assert_eq!(Settings::default().start_dir(), None);
    }

    #[test]
    fn local_bookmarks_add_once_and_remove() {
        let mut settings = Settings::default();
        assert!(settings.add_local_bookmark("/srv/a"));
        assert!(settings.add_local_bookmark("/srv/b"));
        // Already there: no duplicate, and the order is kept.
        assert!(!settings.add_local_bookmark("/srv/a"));
        assert_eq!(
            settings.bookmarked_dirs().collect::<Vec<_>>(),
            vec!["/srv/a", "/srv/b"]
        );
        // Not usable as given: refused.
        assert!(!settings.add_local_bookmark("relative/dir"));
        assert!(!settings.add_local_bookmark(""));

        assert!(settings.remove_local_bookmark("/srv/a"));
        assert!(!settings.remove_local_bookmark("/srv/a"));
        assert_eq!(
            settings.bookmarked_dirs().collect::<Vec<_>>(),
            vec!["/srv/b"]
        );
    }

    #[test]
    fn unusable_bookmarks_in_the_file_are_not_offered_but_can_be_removed() {
        let mut settings: Settings =
            serde_json::from_str(r#"{ "local_bookmarks": ["/srv/a", "relative/dir", ""] }"#)
                .unwrap();
        assert_eq!(
            settings.bookmarked_dirs().collect::<Vec<_>>(),
            vec!["/srv/a"]
        );
        assert!(settings.remove_local_bookmark("relative/dir"));
        assert_eq!(settings.local_bookmarks, vec!["/srv/a", ""]);
    }

    #[test]
    fn legacy_site_bookmarks_still_become_sites() {
        // `bookmarks` is the pre-site-manager list of servers. It must keep
        // migrating into the site tree, and stay apart from the local
        // folder bookmarks stored next to it.
        let mut settings: Settings = serde_json::from_str(
            r#"{
                "bookmarks": [
                    { "label": "web", "host": "web.example.com", "remote_dir": "/var/www" }
                ],
                "local_bookmarks": ["/srv/projects"]
            }"#,
        )
        .unwrap();

        assert!(settings.fold_legacy_bookmarks());
        assert!(settings.bookmarks.is_empty());
        assert_eq!(settings.sites.sites.len(), 1);
        assert_eq!(settings.sites.sites[0].name, "web");
        assert_eq!(settings.sites.sites[0].host, "web.example.com");
        assert_eq!(
            settings.sites.sites[0].remote_dir.as_deref(),
            Some("/var/www")
        );
        assert_eq!(
            settings.bookmarked_dirs().collect::<Vec<_>>(),
            vec!["/srv/projects"]
        );
        // Nothing left to fold the second time.
        assert!(!settings.fold_legacy_bookmarks());
    }

    /// A host from ~/.ssh/config is connected to as yourself until
    /// Preferences says otherwise, also with settings saved before there
    /// was such a preference: nothing changes for them. A choice that was
    /// saved is kept, survives being saved and loaded, and is no business
    /// of saved sites.
    #[test]
    fn config_hosts_connect_as_yourself_until_told_otherwise() {
        assert_eq!(Settings::default().host_elevation, Elevation::None);
        let older: Settings = serde_json::from_str(r#"{ "show_hidden": true }"#).unwrap();
        assert_eq!(older.host_elevation, Elevation::None);
        // With nothing chosen, the login is left to ssh as it always was.
        assert_eq!(older.host_spec("web"), ConnectSpec::new("web"));

        // Settings that say root via sudo go on saying so.
        let chose_sudo: Settings = serde_json::from_str(r#"{ "host_elevation": "sudo" }"#).unwrap();
        assert_eq!(chose_sudo.host_elevation, Elevation::Sudo);

        // Who to become is all that is added to what ssh is left to do.
        let spec = chose_sudo.host_spec("web");
        assert_eq!(spec.elevation, Elevation::Sudo);
        let as_yourself = ConnectSpec {
            elevation: Elevation::None,
            ..spec
        };
        assert_eq!(as_yourself, ConnectSpec::new("web"));

        for choice in Elevation::ALL {
            let settings = Settings {
                host_elevation: choice,
                ..Default::default()
            };
            let saved = serde_json::to_string(&settings).unwrap();
            let loaded: Settings = serde_json::from_str(&saved).unwrap();
            assert_eq!(loaded.host_elevation, choice);
            assert_eq!(loaded.host_spec("web").elevation, choice);
        }

        // A new site still connects as yourself.
        assert_eq!(Site::new("web", "web").elevation, Elevation::None);
        assert_eq!(Site::new("web", "web").to_spec().elevation, Elevation::None);
    }

    /// A site saved before there was a choice of file protocol loads as an
    /// SFTP site, and the choice survives being saved and loaded.
    #[test]
    fn sites_without_a_protocol_are_sftp() {
        let saved = serde_json::to_value(Site::new("prod", "example.com")).unwrap();
        assert_eq!(saved["protocol"], "sftp");
        let mut older = saved.clone();
        older.as_object_mut().unwrap().remove("protocol");
        let site: Site = serde_json::from_value(older).unwrap();
        assert_eq!(site.protocol, Protocol::Sftp);
        assert_eq!(site.to_spec().protocol, Protocol::Sftp);

        let mut site = site;
        site.protocol = Protocol::Scp;
        let saved = serde_json::to_value(&site).unwrap();
        assert_eq!(saved["protocol"], "scp");
        let site: Site = serde_json::from_value(saved).unwrap();
        assert_eq!(site.to_spec().protocol, Protocol::Scp);
    }
}
