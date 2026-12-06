//! Unified filesystem operations over the local disk and remote sessions.
//! Every function is async and safe to call from any tokio task.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;

use crate::remote::Remote;
use crate::sessions::{self, IdNames};
use crate::tr;
use crate::types::{Backend, FsEntry, SessionId};

fn remote_of(id: SessionId) -> anyhow::Result<Arc<Remote>> {
    Ok(sessions::get(id).context(tr!("session is closed"))?.remote)
}

/// The session's uid/gid → name maps, loading them from the remote
/// /etc/passwd and /etc/group on first use. Unreadable files simply leave
/// the maps empty and listings fall back to numeric ids.
async fn id_names(id: SessionId) -> Option<Arc<tokio::sync::OnceCell<IdNames>>> {
    let handle = sessions::get(id)?;
    let cell = handle.id_names.clone();
    let remote = handle.remote.clone();
    cell.get_or_init(|| async move {
        let read = |path: &'static str| {
            let remote = remote.clone();
            async move {
                remote
                    .read_file(path)
                    .await
                    .ok()
                    .map(|bytes| IdNames::parse_id_file(&String::from_utf8_lossy(&bytes)))
                    .unwrap_or_default()
            }
        };
        IdNames {
            users: read("/etc/passwd").await,
            groups: read("/etc/group").await,
        }
    })
    .await;
    Some(cell)
}

/// Join a child onto a directory path, for both local and remote paths.
pub fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Parent directory of a path ("/" is its own parent).
pub fn parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".into(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

pub fn file_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

pub async fn list_dir(backend: Backend, path: &str) -> anyhow::Result<Vec<FsEntry>> {
    match backend {
        Backend::Local => {
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || local::list_dir(&path)).await?
        }
        Backend::Remote(id) => {
            let remote = remote_of(id)?;
            let names_cell = id_names(id).await;
            let names = names_cell.as_ref().and_then(|cell| cell.get());
            remote.list(path, names).await
        }
    }
}

pub async fn home_dir(backend: Backend) -> anyhow::Result<String> {
    match backend {
        Backend::Local => Ok(dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("/"))
            .to_string_lossy()
            .into_owned()),
        Backend::Remote(id) => remote_of(id)?.realpath(".").await,
    }
}

pub async fn canonicalize(backend: Backend, path: &str) -> anyhow::Result<String> {
    match backend {
        Backend::Local => Ok(tokio::fs::canonicalize(path)
            .await?
            .to_string_lossy()
            .into_owned()),
        Backend::Remote(id) => remote_of(id)?.realpath(path).await,
    }
}

pub async fn stat(backend: Backend, path: &str) -> anyhow::Result<FsEntry> {
    match backend {
        Backend::Local => {
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || {
                let meta = std::fs::symlink_metadata(&path)?;
                Ok(local::entry_from_meta(&path, &meta))
            })
            .await?
        }
        Backend::Remote(id) => {
            let remote = remote_of(id)?;
            let names_cell = id_names(id).await;
            let names = names_cell.as_ref().and_then(|cell| cell.get());
            remote.lstat(path, names).await
        }
    }
}

pub async fn exists(backend: Backend, path: &str) -> bool {
    stat(backend, path).await.is_ok()
}

pub async fn mkdir(backend: Backend, path: &str) -> anyhow::Result<()> {
    match backend {
        Backend::Local => Ok(tokio::fs::create_dir(path).await?),
        Backend::Remote(id) => remote_of(id)?.mkdir(path).await,
    }
}

pub async fn mkdir_all(backend: Backend, path: &str) -> anyhow::Result<()> {
    match backend {
        Backend::Local => Ok(tokio::fs::create_dir_all(path).await?),
        Backend::Remote(id) => {
            let remote = remote_of(id)?;
            let mut current = String::new();
            for part in path.split('/').filter(|p| !p.is_empty()) {
                current.push('/');
                current.push_str(part);
                match remote.stat(&current, None).await {
                    Ok(_) => continue,
                    Err(_) => remote
                        .mkdir(&current)
                        .await
                        .with_context(|| tr!("creating {}", current))?,
                }
            }
            Ok(())
        }
    }
}

pub async fn rename(backend: Backend, from: &str, to: &str) -> anyhow::Result<()> {
    match backend {
        Backend::Local => Ok(tokio::fs::rename(from, to).await?),
        Backend::Remote(id) => remote_of(id)?.rename(from, to).await,
    }
}

pub async fn chmod(backend: Backend, path: &str, mode: u32) -> anyhow::Result<()> {
    match backend {
        Backend::Local => {
            use std::os::unix::fs::PermissionsExt;
            Ok(tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).await?)
        }
        Backend::Remote(id) => remote_of(id)?.chmod(path, mode).await,
    }
}

pub async fn chown(
    backend: Backend,
    path: &str,
    uid: Option<u32>,
    gid: Option<u32>,
) -> anyhow::Result<()> {
    if uid.is_none() && gid.is_none() {
        return Ok(());
    }
    match backend {
        Backend::Local => {
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || std::os::unix::fs::chown(path, uid, gid)).await??;
            Ok(())
        }
        Backend::Remote(id) => remote_of(id)?.chown(path, uid, gid).await,
    }
}

/// Resolve user/group names to numeric ids on the given backend. Accepts
/// plain numeric ids too. `None` inputs stay `None`.
pub async fn resolve_ids(
    backend: Backend,
    user: Option<String>,
    group: Option<String>,
) -> anyhow::Result<(Option<u32>, Option<u32>)> {
    let parse = |name: &str| name.parse::<u32>().ok();

    let uid = match &user {
        None => None,
        Some(name) => Some(match parse(name) {
            Some(id) => id,
            None => lookup_id(backend, name, true)
                .await
                .with_context(|| tr!("unknown user \u{201c}{}\u{201d}", name))?,
        }),
    };
    let gid = match &group {
        None => None,
        Some(name) => Some(match parse(name) {
            Some(id) => id,
            None => lookup_id(backend, name, false)
                .await
                .with_context(|| tr!("unknown group \u{201c}{}\u{201d}", name))?,
        }),
    };
    Ok((uid, gid))
}

async fn lookup_id(backend: Backend, name: &str, is_user: bool) -> anyhow::Result<u32> {
    match backend {
        Backend::Local => {
            let file = if is_user { "/etc/passwd" } else { "/etc/group" };
            local::id_for(name, file).context(tr!("not found"))
        }
        Backend::Remote(id) => {
            let names_cell = id_names(id).await.context(tr!("session is closed"))?;
            let names = names_cell.get().context(tr!("id maps unavailable"))?;
            let resolved = if is_user {
                names.uid_of(name)
            } else {
                names.gid_of(name)
            };
            resolved.context(tr!("not found"))
        }
    }
}

/// Attribute changes applied by the Properties dialog.
#[derive(Debug, Clone, Copy, Default)]
pub struct AttrChanges {
    /// Permission bits to set (12 bits: rwx ×3 + setuid/setgid/sticky).
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    /// Give directories execute wherever they get read (WinSCP's
    /// "Add X to directories").
    pub add_x_dirs: bool,
}

impl AttrChanges {
    pub fn is_empty(&self) -> bool {
        self.mode.is_none() && self.uid.is_none() && self.gid.is_none()
    }

    fn mode_for(&self, is_dir: bool) -> Option<u32> {
        self.mode.map(|mode| {
            if is_dir && self.add_x_dirs {
                mode | ((mode & 0o444) >> 2)
            } else {
                mode
            }
        })
    }
}

/// Live progress + cancellation for long-running mutations (recursive
/// deletes and attribute changes) so the UI can watch them complete.
/// `total` is 0 until the work list is known; `done` climbs as items finish.
#[derive(Debug, Default)]
pub struct OpProgress {
    pub total: std::sync::atomic::AtomicU64,
    pub done: std::sync::atomic::AtomicU64,
    pub cancelled: std::sync::atomic::AtomicBool,
}

impl OpProgress {
    fn checkpoint(&self) -> anyhow::Result<()> {
        if self.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            anyhow::bail!(tr!("cancelled"));
        }
        Ok(())
    }

    fn add_total(&self, n: u64) {
        self.total
            .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }

    fn bump(&self) {
        self.done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Apply owner/group/permission changes to `roots`, and — when `recursive`
/// — to everything below the selected directories. Symlinks are left
/// untouched (and never followed). Returns how many items were changed.
/// `progress` (optional) reports the discovered total and per-item
/// completion, and can cancel between items.
pub async fn apply_attrs(
    backend: Backend,
    roots: &[FsEntry],
    changes: &AttrChanges,
    recursive: bool,
    progress: Option<&OpProgress>,
) -> anyhow::Result<u64> {
    if changes.is_empty() {
        return Ok(0);
    }
    let noop = OpProgress::default();
    let progress = progress.unwrap_or(&noop);

    // Collect the full work list up front: applying a restrictive mode to a
    // directory first could make its children unlistable.
    let mut work: Vec<(String, bool)> = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    for entry in roots {
        if entry.is_symlink {
            continue;
        }
        work.push((entry.path.clone(), entry.is_dir));
        if entry.is_dir && recursive {
            dirs.push(entry.path.clone());
        }
    }
    while let Some(dir) = dirs.pop() {
        progress.checkpoint()?;
        let children = list_dir(backend, &dir)
            .await
            .with_context(|| tr!("listing {}", dir))?;
        for child in children {
            if child.is_symlink {
                continue;
            }
            if child.is_dir {
                dirs.push(child.path.clone());
            }
            work.push((child.path, child.is_dir));
        }
    }
    progress.add_total(work.len() as u64);

    let mut changed = 0u64;
    for (path, is_dir) in work {
        progress.checkpoint()?;
        if let Some(mode) = changes.mode_for(is_dir) {
            chmod(backend, &path, mode)
                .await
                .with_context(|| tr!("changing permissions of {}", path))?;
        }
        chown(backend, &path, changes.uid, changes.gid)
            .await
            .with_context(|| tr!("changing owner of {}", path))?;
        changed += 1;
        progress.bump();
    }
    Ok(changed)
}

pub async fn read_link(backend: Backend, path: &str) -> anyhow::Result<String> {
    match backend {
        Backend::Local => Ok(tokio::fs::read_link(path)
            .await?
            .to_string_lossy()
            .into_owned()),
        Backend::Remote(id) => remote_of(id)?.read_link(path).await,
    }
}

/// Create a symbolic link at `link` pointing to `target`.
pub async fn symlink(backend: Backend, link: &str, target: &str) -> anyhow::Result<()> {
    match backend {
        Backend::Local => Ok(tokio::fs::symlink(target, link).await?),
        Backend::Remote(id) => remote_of(id)?.symlink(link, target).await,
    }
}

/// Totals for a set of entries: every contained file and directory,
/// recursively, without following directory symlinks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskUsage {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
}

pub async fn disk_usage(backend: Backend, roots: &[FsEntry]) -> anyhow::Result<DiskUsage> {
    let mut usage = DiskUsage::default();
    let mut stack: Vec<String> = Vec::new();
    for entry in roots {
        if entry.is_dir && !entry.is_symlink {
            usage.dirs += 1;
            stack.push(entry.path.clone());
        } else {
            usage.files += 1;
            usage.bytes += entry.size;
        }
    }
    while let Some(dir) = stack.pop() {
        let children = match list_dir(backend, &dir).await {
            Ok(children) => children,
            // Unreadable subdirectory: skip it rather than fail the total.
            Err(_) => continue,
        };
        for child in children {
            if child.is_dir && !child.is_symlink {
                usage.dirs += 1;
                stack.push(child.path);
            } else {
                usage.files += 1;
                usage.bytes += child.size;
            }
        }
    }
    Ok(usage)
}

/// Recursively delete a file or directory.
pub async fn delete(backend: Backend, entry: &FsEntry) -> anyhow::Result<()> {
    delete_tracked(backend, entry, None).await
}

/// Recursively delete, reporting each removed node through `progress` (which
/// can also cancel between nodes). Every file and directory counts as one.
pub async fn delete_tracked(
    backend: Backend,
    entry: &FsEntry,
    progress: Option<&OpProgress>,
) -> anyhow::Result<()> {
    let noop = OpProgress::default();
    let progress = progress.unwrap_or(&noop);
    let is_dir = entry.is_dir && !entry.is_symlink;
    match backend {
        Backend::Local => delete_local(&entry.path, is_dir, progress).await,
        Backend::Remote(id) => {
            let remote = remote_of(id)?;
            delete_remote(&remote, &entry.path, is_dir, progress).await
        }
    }
}

async fn delete_local(path: &str, is_dir: bool, progress: &OpProgress) -> anyhow::Result<()> {
    if !is_dir {
        progress.checkpoint()?;
        tokio::fs::remove_file(path)
            .await
            .with_context(|| tr!("deleting {}", path))?;
        progress.bump();
        return Ok(());
    }
    // Manual DFS (instead of remove_dir_all) so progress counts and
    // cancellation work on huge trees.
    let mut stack: Vec<(String, bool)> = vec![(path.to_owned(), false)];
    while let Some((dir, children_done)) = stack.pop() {
        progress.checkpoint()?;
        if children_done {
            tokio::fs::remove_dir(&dir)
                .await
                .with_context(|| tr!("removing directory {}", dir))?;
            progress.bump();
            continue;
        }
        stack.push((dir.clone(), true));
        let mut read = tokio::fs::read_dir(&dir)
            .await
            .with_context(|| tr!("reading {}", dir))?;
        while let Some(child) = read.next_entry().await? {
            let child_path = child.path().to_string_lossy().into_owned();
            let meta = child.metadata().await?;
            if meta.is_dir() && !meta.is_symlink() {
                stack.push((child_path, false));
            } else {
                progress.checkpoint()?;
                tokio::fs::remove_file(&child_path)
                    .await
                    .with_context(|| tr!("deleting {}", child_path))?;
                progress.bump();
            }
        }
    }
    Ok(())
}

async fn delete_remote(
    remote: &Remote,
    path: &str,
    is_dir: bool,
    progress: &OpProgress,
) -> anyhow::Result<()> {
    if !is_dir {
        progress.checkpoint()?;
        remote
            .remove_file(path)
            .await
            .with_context(|| tr!("deleting {}", path))?;
        progress.bump();
        return Ok(());
    }
    // Iterative DFS to avoid async recursion boxing.
    let mut stack: Vec<(String, bool)> = vec![(path.to_owned(), false)];
    while let Some((dir, children_done)) = stack.pop() {
        progress.checkpoint()?;
        if children_done {
            remote
                .remove_dir(&dir)
                .await
                .with_context(|| tr!("removing directory {}", dir))?;
            progress.bump();
            continue;
        }
        stack.push((dir.clone(), true));
        // Links are not followed here: one that points at a directory is
        // removed as the link it is.
        let entries = remote.read_dir(&dir, None).await?;
        for entry in entries {
            let child = entry.path;
            if entry.is_dir {
                stack.push((child, false));
            } else {
                progress.checkpoint()?;
                remote
                    .remove_file(&child)
                    .await
                    .with_context(|| tr!("deleting {}", child))?;
                progress.bump();
            }
        }
    }
    Ok(())
}

pub mod local {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::sync::{Mutex, OnceLock};

    pub fn list_dir(path: &str) -> anyhow::Result<Vec<FsEntry>> {
        let read = std::fs::read_dir(path).with_context(|| tr!("reading {}", path))?;
        let mut out = Vec::new();
        for entry in read.flatten() {
            let child = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            out.push(entry_from_meta(&child.to_string_lossy(), &meta));
        }
        Ok(out)
    }

    /// Builds `FsEntry`s for arbitrary local paths (e.g. files dropped in
    /// from an external file manager). Paths that no longer resolve are
    /// skipped and reported back alongside the error that caused it.
    pub fn entries_from_paths(
        paths: &[std::path::PathBuf],
    ) -> (Vec<FsEntry>, Vec<(String, std::io::Error)>) {
        let mut entries = Vec::new();
        let mut errors = Vec::new();
        for path in paths {
            let path_str = path.to_string_lossy().into_owned();
            match std::fs::symlink_metadata(path) {
                Ok(meta) => entries.push(entry_from_meta(&path_str, &meta)),
                Err(err) => errors.push((path_str, err)),
            }
        }
        (entries, errors)
    }

    /// How copying a local `entry` into the local directory `dst_dir`
    /// would fold back onto its own source. Both cases have to be caught
    /// before the transfer starts: the copy loop truncates a destination
    /// before it reads the source (so a file below the `.filepart`
    /// threshold copied onto itself is emptied), and a directory copied
    /// into itself keeps finding the copies it has just made.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SelfCopy {
        /// The copy would land on the very file or directory being copied.
        OntoItself,
        /// A directory copied into itself or one of its descendants.
        IntoItself,
    }

    /// Detect a [`SelfCopy`] for `entry` dropped into `dst_dir`. Paths are
    /// canonicalized where they exist, so the same place reached through a
    /// symlink is still recognized.
    pub fn self_copy(entry: &FsEntry, dst_dir: &str) -> Option<SelfCopy> {
        fn canonical(path: &Path) -> PathBuf {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        }
        let dst = canonical(Path::new(dst_dir));
        let src = canonical(Path::new(&entry.path));
        if canonical(&dst.join(&entry.name)) == src {
            return Some(SelfCopy::OntoItself);
        }
        if entry.is_dir && dst.starts_with(&src) {
            return Some(SelfCopy::IntoItself);
        }
        None
    }

    pub fn entry_from_meta(path: &str, meta: &std::fs::Metadata) -> FsEntry {
        let is_symlink = meta.is_symlink();
        // For symlinks show the target's kind so double-click works.
        let target_meta = if is_symlink {
            std::fs::metadata(path).ok()
        } else {
            None
        };
        let effective = target_meta.as_ref().unwrap_or(meta);
        FsEntry {
            name: file_name(path).to_owned(),
            path: path.to_owned(),
            is_dir: effective.is_dir(),
            is_symlink,
            size: effective.len(),
            mtime: Some(meta.mtime()),
            mode: Some(meta.mode() & 0o7777),
            owner: Some(user_name(meta.uid())),
            group: Some(group_name(meta.gid())),
            link_target: is_symlink
                .then(|| std::fs::read_link(path).ok())
                .flatten()
                .map(|p| p.to_string_lossy().into_owned()),
        }
    }

    fn user_name(uid: u32) -> String {
        lookup(uid, "/etc/passwd")
    }

    fn group_name(gid: u32) -> String {
        lookup(gid, "/etc/group")
    }

    /// id → name via the given passwd/group-format file, loaded once per
    /// process; unknown ids fall back to the number.
    fn lookup(id: u32, file: &str) -> String {
        with_id_map(file, |map| map.get(&id).cloned()).unwrap_or_else(|| id.to_string())
    }

    /// name → id via the same cached passwd/group maps.
    pub fn id_for(name: &str, file: &str) -> Option<u32> {
        with_id_map(file, |map| {
            map.iter()
                .find(|(_, entry)| entry.as_str() == name)
                .map(|(id, _)| *id)
        })
    }

    fn with_id_map<T>(file: &str, f: impl FnOnce(&HashMap<u32, String>) -> T) -> T {
        static CACHE: OnceLock<Mutex<HashMap<String, HashMap<u32, String>>>> = OnceLock::new();
        let cache = CACHE.get_or_init(Default::default);
        let mut cache = cache.lock().unwrap();
        let map = cache.entry(file.to_owned()).or_insert_with(|| {
            #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
            let mut map = std::fs::read_to_string(file)
                .map(|content| IdNames::parse_id_file(&content))
                .unwrap_or_default();
            #[cfg(target_os = "macos")]
            add_directory_names(file, &mut map);
            map
        });
        f(map)
    }

    /// macOS keeps the people who use the Mac, and their groups, in its
    /// directory service. Its `/etc/passwd` and `/etc/group` list only the
    /// system's own accounts. This adds the rest to what the files gave.
    #[cfg(target_os = "macos")]
    fn add_directory_names(file: &str, map: &mut HashMap<u32, String>) {
        let (records, id) = match file {
            "/etc/passwd" => ("/Users", "UniqueID"),
            "/etc/group" => ("/Groups", "PrimaryGroupID"),
            _ => return,
        };
        let Ok(output) = std::process::Command::new("/usr/bin/dscl")
            .args([".", "-list", records, id])
            .output()
        else {
            return;
        };
        for (id, name) in parse_directory_list(&String::from_utf8_lossy(&output.stdout)) {
            map.entry(id).or_insert(name);
        }
    }

    /// What `dscl . -list /Users UniqueID` prints: a name and its number
    /// on each line.
    #[cfg(any(target_os = "macos", test))]
    pub(super) fn parse_directory_list(listing: &str) -> Vec<(u32, String)> {
        listing
            .lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                let name = words.next()?;
                let id = words.next_back()?.parse().ok()?;
                Some((id, name.to_owned()))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_listings_give_names_for_numbers() {
        let listing = "_www                    70\nnobody                  -2\nroot                    0\n\
                       runner                  501\nno-number\n";
        assert_eq!(
            local::parse_directory_list(listing),
            [
                (70, "_www".to_string()),
                // "nobody" is -2 there, which is not an id a file can have.
                (0, "root".to_string()),
                (501, "runner".to_string()),
            ]
        );
    }

    #[test]
    fn path_helpers() {
        assert_eq!(join("/a/b", "c"), "/a/b/c");
        assert_eq!(join("/", "c"), "/c");
        assert_eq!(parent("/a/b/c"), "/a/b");
        assert_eq!(parent("/a"), "/");
        assert_eq!(parent("/"), "/");
        assert_eq!(file_name("/a/b/c.txt"), "c.txt");
        assert_eq!(file_name("/"), "");
    }

    #[test]
    fn local_listing_works() {
        let dir = std::env::temp_dir().join("linuxscp-test-local");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("file.txt"), b"hello").unwrap();
        let entries = local::list_dir(&dir.to_string_lossy()).unwrap();
        let file = entries.iter().find(|e| e.name == "file.txt").unwrap();
        assert!(!file.is_dir);
        assert_eq!(file.size, 5);
        assert!(entries.iter().any(|e| e.name == "sub" && e.is_dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn entries_from_paths_reports_files_and_missing_paths() {
        let dir = std::env::temp_dir().join("linuxscp-test-entries-from-paths");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("dropped.txt");
        std::fs::write(&file, b"hello world").unwrap();
        let missing = dir.join("does-not-exist.txt");

        let (entries, errors) =
            local::entries_from_paths(&[file.clone(), dir.clone(), missing.clone()]);

        assert_eq!(
            entries.len(),
            2,
            "the file and the directory should resolve"
        );
        let found_file = entries.iter().find(|e| e.name == "dropped.txt").unwrap();
        assert!(!found_file.is_dir);
        assert_eq!(found_file.size, 11);
        let found_dir = entries
            .iter()
            .find(|e| e.path == dir.to_string_lossy())
            .unwrap();
        assert!(found_dir.is_dir);

        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, missing.to_string_lossy());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn self_copy_detects_drops_onto_and_into_the_source() {
        use super::local::SelfCopy;

        let base = std::env::temp_dir().join("linuxscp-test-self-copy");
        std::fs::remove_dir_all(&base).ok();
        let dir = base.join("dir");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(base.join("dir2")).unwrap();
        std::fs::write(dir.join("f.txt"), b"data").unwrap();
        std::os::unix::fs::symlink(&dir, base.join("link")).unwrap();
        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();

        let (entries, _) = local::entries_from_paths(&[dir.join("f.txt"), dir.clone()]);
        let (file, folder) = (&entries[0], &entries[1]);

        // A file dropped into the directory it already lives in.
        assert_eq!(local::self_copy(file, &s(&dir)), Some(SelfCopy::OntoItself));
        // ...also when that directory is reached through a symlink.
        assert_eq!(
            local::self_copy(file, &s(&base.join("link"))),
            Some(SelfCopy::OntoItself)
        );
        // A directory dropped into its own parent lands on itself; into
        // itself or a descendant it would recurse.
        assert_eq!(
            local::self_copy(folder, &s(&base)),
            Some(SelfCopy::OntoItself)
        );
        assert_eq!(
            local::self_copy(folder, &s(&dir)),
            Some(SelfCopy::IntoItself)
        );
        assert_eq!(
            local::self_copy(folder, &s(&dir.join("sub"))),
            Some(SelfCopy::IntoItself)
        );
        // Unrelated destinations, including a sibling sharing a name
        // prefix, are fine.
        assert_eq!(local::self_copy(file, &s(&base.join("dir2"))), None);
        assert_eq!(local::self_copy(folder, &s(&base.join("dir2"))), None);

        std::fs::remove_dir_all(&base).ok();
    }
}
