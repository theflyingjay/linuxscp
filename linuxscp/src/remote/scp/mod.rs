//! SCP as WinSCP uses the name: files are managed by running commands in a
//! remote shell (`ls`, `mv`, `rm`, ...) and their contents are moved by the
//! server's `scp` program. It asks nothing of the server but a POSIX shell
//! and those programs, which makes it the way in where there is no SFTP.
//!
//! The shells are sessions on one ssh connection (see [`channel`]); the
//! listings they print are read in [`ls`]; what `scp` speaks is in [`wire`].

mod channel;
mod ls;
mod wire;

pub use wire::File;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use tokio_util::sync::CancellationToken;

use self::channel::{Output, Pool, Transport};
use super::{Capabilities, Remote};
use crate::fsops;
use crate::sessions::IdNames;
use crate::ssh::connect::{Connection, shell_quote as quote};
use crate::ssh::mux::Master;
use crate::tr;
use crate::types::{ConnectSpec, Event, FsEntry, SessionId};

/// Exit status of a command that would not put something where there is
/// something already.
const EXISTS: i32 = 81;

/// Symbolic links looked into by one command when a directory is listed.
const LINKS_PER_COMMAND: usize = 256;

pub struct ScpRemote {
    pool: Pool,
    /// How to have the server's `ls` print listings this side can read.
    ls: ls::Format,
}

/// Log in to `spec`'s host over one connection for all of the session's
/// shells, and get the first of them going.
pub(crate) async fn connect(
    id: SessionId,
    spec: ConnectSpec,
    events: async_channel::Sender<Event>,
) -> anyhow::Result<Connection> {
    let mut master = Master::start(&spec, &events).await?;
    let cancel = CancellationToken::new();
    let pool = Pool::new(
        Transport::Mux {
            socket: master.socket().to_owned(),
        },
        spec.clone(),
        events.clone(),
        cancel.clone(),
    );
    match open(pool, &spec).await {
        Ok((remote, initial_dir)) => {
            master.watch(id, events, cancel.clone());
            Ok(Connection {
                remote: Arc::new(Remote::Scp(remote)),
                initial_dir,
                cancel,
            })
        }
        // Dropping the master ends the login. If it had ended by itself,
        // why it did is the thing to report.
        Err(err) => Err(match master.last_words().await {
            Some(words) => err.context(words),
            None => err,
        }),
    }
}

async fn open(pool: Pool, spec: &ConnectSpec) -> anyhow::Result<(ScpRemote, String)> {
    let remote = ScpRemote::probe(pool).await?;
    let initial_dir = match &spec.remote_dir {
        Some(dir) => remote.realpath(dir).await.unwrap_or_else(|_| dir.clone()),
        None => remote
            .realpath(".")
            .await
            .context(tr!("resolving remote home directory"))?,
    };
    Ok((remote, initial_dir))
}

impl ScpRemote {
    /// Start the session's first shell and find out what the server has
    /// for it to work with: `scp`, and an `ls` whose listings can be read.
    async fn probe(pool: Pool) -> anyhow::Result<Self> {
        // Every way of asking for a listing is tried on `/`, each under a
        // line that says which one it was.
        let mut script = String::from("command -v scp >/dev/null 2>&1 && echo scp");
        for format in ls::Format::CANDIDATES {
            let options = format.options();
            script += &format!("; echo 'ls {options}'; ls -land {options} -- / 2>/dev/null");
        }
        let output = {
            let mut shell = pool.acquire().await?;
            shell.run(&script).await?
        };
        let text = String::from_utf8_lossy(&output.text);

        if !text.lines().any(|line| line == "scp") {
            anyhow::bail!(wire::no_scp());
        }
        let now = now();
        let mut asked = None;
        let mut understood = Vec::new();
        for line in text.lines() {
            let heading = ls::Format::CANDIDATES
                .into_iter()
                .find(|format| line.strip_prefix("ls ") == Some(format.options()));
            if heading.is_some() {
                asked = heading;
            } else if let Some(format) = asked {
                if format.parse(line.as_bytes(), now).is_some() {
                    understood.push(format);
                }
            }
        }
        // The candidates are in order of preference.
        let ls = ls::Format::CANDIDATES
            .into_iter()
            .find(|format| understood.contains(format))
            .context(tr!("could not make sense of what the server's ls prints"))?;
        Ok(Self { pool, ls })
    }

    pub(super) fn capabilities(&self) -> Capabilities {
        // scp sends a file from its first byte to its last or not at all,
        // and is told how many bytes that is before the first.
        Capabilities {
            resume: false,
            fixed_size: true,
        }
    }

    pub(super) async fn read_dir(
        &self,
        path: &str,
        names: Option<&IdNames>,
    ) -> anyhow::Result<Vec<FsEntry>> {
        // With the slash, a directory reached through a symbolic link is
        // listed, and not the link.
        let dir = if path.ends_with('/') {
            path.to_owned()
        } else {
            format!("{path}/")
        };
        let output = self
            .exec(&format!("ls -lan {} -- {}", self.ls.options(), quote(&dir)))
            .await?;
        let now = now();
        let mut listed = false;
        let mut entries = Vec::new();
        for line in output.text.split(|&b| b == b'\n') {
            let Some(line) = self.ls.parse(line, now) else {
                continue;
            };
            match line.name.as_str() {
                // In every listing there is. The exit status does not say
                // as much: ls also fails when a single entry escapes it.
                "." => listed = true,
                ".." => {}
                name => entries.push(entry(name.to_owned(), fsops::join(path, name), line, names)),
            }
        }
        if !listed && output.status != 0 {
            return Err(failure(&output));
        }
        Ok(entries)
    }

    pub(super) async fn list(
        &self,
        path: &str,
        names: Option<&IdNames>,
    ) -> anyhow::Result<Vec<FsEntry>> {
        let mut entries = self.read_dir(path, names).await?;
        // Which links lead to directories, asked a batch at a time. A name
        // with a line break cannot be put in a command and stays a link to
        // a file, rather than cost the directory its listing.
        let links: Vec<usize> = (0..entries.len())
            .filter(|&index| entries[index].is_symlink && !entries[index].path.contains('\n'))
            .collect();
        for batch in links.chunks(LINKS_PER_COMMAND) {
            let paths: Vec<String> = batch.iter().map(|&i| quote(&entries[i].path)).collect();
            let output = self
                .run(&format!(
                    "for f in {}; do if [ -d \"$f\" ]; then echo d; else echo -; fi; done",
                    paths.join(" ")
                ))
                .await?;
            for (&index, answer) in batch.iter().zip(output.split(|&b| b == b'\n')) {
                entries[index].is_dir = answer == b"d";
            }
        }
        Ok(entries)
    }

    pub(super) async fn lstat(
        &self,
        path: &str,
        names: Option<&IdNames>,
    ) -> anyhow::Result<FsEntry> {
        self.describe(path, "", names).await
    }

    pub(super) async fn stat(
        &self,
        path: &str,
        names: Option<&IdNames>,
    ) -> anyhow::Result<FsEntry> {
        self.describe(path, "L", names).await
    }

    /// The listing line of `path` itself; `follow` is `L` to have it be
    /// that of what a symbolic link leads to.
    async fn describe(
        &self,
        path: &str,
        follow: &str,
        names: Option<&IdNames>,
    ) -> anyhow::Result<FsEntry> {
        let output = self
            .run(&format!(
                "ls -land{follow} {} -- {}",
                self.ls.options(),
                quote(path)
            ))
            .await?;
        let now = now();
        let line = output
            .split(|&b| b == b'\n')
            .find_map(|line| self.ls.parse(line, now))
            .context(tr!("could not make sense of what the server's ls prints"))?;
        Ok(entry(
            fsops::file_name(path).to_owned(),
            path.to_owned(),
            line,
            names,
        ))
    }

    pub(super) async fn realpath(&self, path: &str) -> anyhow::Result<String> {
        let output = self
            .run(&format!("cd -- {} && pwd -P", quote(path)))
            .await?;
        let dir = String::from_utf8_lossy(&output);
        Ok(dir.strip_suffix('\n').unwrap_or(&dir).to_owned())
    }

    pub(super) async fn mkdir(&self, path: &str) -> anyhow::Result<()> {
        self.run(&format!("mkdir -- {}", quote(path))).await?;
        Ok(())
    }

    pub(super) async fn rename(&self, from: &str, to: &str) -> anyhow::Result<()> {
        // mv replaces a file that is in the way and moves into a directory
        // that is. An SFTP rename does neither, and callers count on it.
        // Where the two paths are on different file systems, mv copies,
        // and gets the time that takes.
        let command = unless_exists(to, &format!("mv -- {} {}", quote(from), quote(to)));
        let mut shell = self.pool.acquire().await?;
        created(shell.run_patiently(&command).await?, to)
    }

    pub(super) async fn remove_file(&self, path: &str) -> anyhow::Result<()> {
        self.run(&format!("rm -f -- {}", quote(path))).await?;
        Ok(())
    }

    pub(super) async fn remove_dir(&self, path: &str) -> anyhow::Result<()> {
        self.run(&format!("rmdir -- {}", quote(path))).await?;
        Ok(())
    }

    pub(super) async fn chmod(&self, path: &str, mode: u32) -> anyhow::Result<()> {
        // Five digits: given fewer, GNU chmod leaves a directory's setuid
        // and setgid bits as they are instead of setting the mode asked for.
        self.run(&format!("chmod -- {:05o} {}", mode & 0o7777, quote(path)))
            .await?;
        Ok(())
    }

    pub(super) async fn chown(
        &self,
        path: &str,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> anyhow::Result<()> {
        let path = quote(path);
        let command = match (uid, gid) {
            (Some(uid), Some(gid)) => format!("chown -- {uid}:{gid} {path}"),
            (Some(uid), None) => format!("chown -- {uid} {path}"),
            (None, Some(gid)) => format!("chgrp -- {gid} {path}"),
            (None, None) => return Ok(()),
        };
        self.run(&command).await?;
        Ok(())
    }

    pub(super) async fn symlink(&self, link: &str, target: &str) -> anyhow::Result<()> {
        // Where `link` is a directory, ln would make the link inside it.
        let command = unless_exists(link, &format!("ln -s -- {} {}", quote(target), quote(link)));
        created(self.exec(&command).await?, link)
    }

    pub(super) async fn read_link(&self, path: &str) -> anyhow::Result<String> {
        self.lstat(path, None)
            .await?
            .link_target
            .with_context(|| tr!("{} is not a symbolic link", path))
    }

    pub(super) async fn read_file(&self, path: &str) -> anyhow::Result<Vec<u8>> {
        self.run(&format!("cat -- {}", quote(path))).await
    }

    pub(super) async fn open_read(&self, path: &str, offset: u64) -> anyhow::Result<File> {
        anyhow::ensure!(offset == 0, "scp cannot start in the middle of a file");
        Ok(File::download(self.pool.acquire().await?, path).await?)
    }

    pub(super) async fn open_write(
        &self,
        path: &str,
        offset: u64,
        size: u64,
    ) -> anyhow::Result<File> {
        anyhow::ensure!(offset == 0, "scp cannot start in the middle of a file");
        Ok(File::upload(self.pool.acquire().await?, path, size).await?)
    }

    /// Both ends of a copy from one path on this server to another, whose
    /// two shells are taken together (see [`Pool::acquire_pair`]). The
    /// size the one scp announces is the size the other is told.
    pub(super) async fn open_copy(&self, from: &str, to: &str) -> anyhow::Result<(File, File)> {
        let (first, second) = self.pool.acquire_pair().await?;
        let mut reader = File::download(first, from)
            .await
            .with_context(|| super::opening(from))?;
        let size = reader.size().await.unwrap_or_default();
        let writer = File::upload(second, to, size)
            .await
            .with_context(|| super::creating(to))?;
        Ok((reader, writer))
    }

    /// Run a command in one of the session's shells.
    async fn exec(&self, command: &str) -> anyhow::Result<Output> {
        let mut shell = self.pool.acquire().await?;
        Ok(shell.run(command).await?)
    }

    /// Run a command that has to succeed, for what it prints.
    async fn run(&self, command: &str) -> anyhow::Result<Vec<u8>> {
        let output = self.exec(command).await?;
        if output.status != 0 {
            return Err(failure(&output));
        }
        Ok(output.text)
    }
}

/// `command`, which creates `path`, not to be run if something is there.
fn unless_exists(path: &str, command: &str) -> String {
    let there = quote(path);
    format!("if [ -e {there} ] || [ -L {there} ]; then exit {EXISTS}; fi; {command}")
}

/// How a command wrapped in [`unless_exists`] went.
fn created(output: Output, path: &str) -> anyhow::Result<()> {
    match output.status {
        0 => Ok(()),
        EXISTS => Err(anyhow::anyhow!(tr!("{} already exists", path))),
        _ => Err(failure(&output)),
    }
}

/// What a command that failed had to say for itself.
fn failure(output: &Output) -> anyhow::Error {
    let text = String::from_utf8_lossy(&output.text);
    match text.lines().map(str::trim).find(|line| !line.is_empty()) {
        Some(line) => anyhow::anyhow!("{line}"),
        None => anyhow::anyhow!(tr!(
            "the command failed on the server (exit status {})",
            output.status
        )),
    }
}

fn entry(name: String, path: String, line: ls::Line, names: Option<&IdNames>) -> FsEntry {
    // `ls -n` prints ids. Where the server's name for one is known, show
    // that, as for SFTP.
    let named = |id: String, names: Option<&HashMap<u32, String>>| {
        let name = names.and_then(|names| names.get(&id.parse().ok()?));
        name.cloned().unwrap_or(id)
    };
    FsEntry {
        name,
        path,
        is_dir: line.kind == b'd',
        is_symlink: line.kind == b'l',
        size: line.size,
        mtime: Some(line.mtime),
        mode: Some(line.mode),
        owner: Some(named(line.owner, names.map(|names| &names.users))),
        group: Some(named(line.group, names.map(|names| &names.groups))),
        link_target: line.target,
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use super::channel::tests::have_scp;
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A remote whose shells run on this machine: its own sh, ls and scp
    /// in place of a server's. `None` where there is no scp to stand in.
    async fn local() -> Option<ScpRemote> {
        if !have_scp() {
            return None;
        }
        Some(
            ScpRemote::probe(Pool::local(6))
                .await
                .expect("probing this machine"),
        )
    }

    fn scratch(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("linuxscp-scp-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        // The path the shells will report, should the temp dir be a link.
        let dir = std::fs::canonicalize(dir).unwrap();
        dir.to_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn listings_of_the_local_machine() {
        let Some(remote) = local().await else { return };
        let dir = scratch("list");
        std::fs::write(format!("{dir}/plain.txt"), b"12345").unwrap();
        std::fs::write(format!("{dir}/ two  spaces "), b"").unwrap();
        std::fs::write(format!("{dir}/it's \"quoted\" $HOME"), b"").unwrap();
        std::fs::write(format!("{dir}/-rf"), b"").unwrap();
        std::fs::create_dir(format!("{dir}/sub dir")).unwrap();
        std::fs::set_permissions(
            format!("{dir}/plain.txt"),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        std::os::unix::fs::symlink("sub dir", format!("{dir}/to dir")).unwrap();
        std::os::unix::fs::symlink("plain.txt", format!("{dir}/to file")).unwrap();
        std::os::unix::fs::symlink("nowhere", format!("{dir}/dangling")).unwrap();

        let mut listed = remote.list(&dir, None).await.unwrap();
        listed.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<&str> = listed.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                " two  spaces ",
                "-rf",
                "dangling",
                "it's \"quoted\" $HOME",
                "plain.txt",
                "sub dir",
                "to dir",
                "to file",
            ]
        );
        let entry = |name: &str| listed.iter().find(|e| e.name == name).unwrap();

        let plain = entry("plain.txt");
        let meta = std::fs::metadata(format!("{dir}/plain.txt")).unwrap();
        assert_eq!(plain.path, format!("{dir}/plain.txt"));
        assert_eq!((plain.size, plain.mode), (5, Some(0o640)));
        // A GNU `ls` can be asked for the time to the second. A BSD one,
        // as on macOS, gives it to the minute.
        let mtime = plain.mtime.expect("a listing has modification times");
        if cfg!(target_os = "macos") {
            assert!((0..60).contains(&(meta.mtime() - mtime)), "{mtime}");
        } else {
            assert_eq!(mtime, meta.mtime());
        }
        assert!(!plain.is_dir && !plain.is_symlink);
        // Without the server's names for them, ids are shown as they are.
        assert_eq!(plain.owner, Some(meta.uid().to_string()));
        assert_eq!(plain.group, Some(meta.gid().to_string()));

        assert!(entry("sub dir").is_dir && !entry("sub dir").is_symlink);
        // Links say where they point, and whether a pane could go there.
        let to_dir = entry("to dir");
        assert!(to_dir.is_symlink && to_dir.is_dir);
        assert_eq!(to_dir.link_target.as_deref(), Some("sub dir"));
        let to_file = entry("to file");
        assert!(to_file.is_symlink && !to_file.is_dir);
        assert!(entry("dangling").is_symlink && !entry("dangling").is_dir);

        // The cheaper listing leaves links as links.
        let raw = remote.read_dir(&dir, None).await.unwrap();
        let to_dir = raw.iter().find(|e| e.name == "to dir").unwrap();
        assert!(to_dir.is_symlink && !to_dir.is_dir);
        assert_eq!(raw.len(), listed.len());

        // Names for ids, when the session has them.
        let names = IdNames {
            users: HashMap::from([(meta.uid(), "someone".to_string())]),
            groups: HashMap::from([(meta.gid(), "some-group".to_string())]),
        };
        let named = remote.list(&dir, Some(&names)).await.unwrap();
        let plain = named.iter().find(|e| e.name == "plain.txt").unwrap();
        assert_eq!(plain.owner.as_deref(), Some("someone"));
        assert_eq!(plain.group.as_deref(), Some("some-group"));

        // A directory is listed through a link to it, and an empty one is
        // a listing all the same.
        assert!(
            remote
                .list(&format!("{dir}/to dir"), None)
                .await
                .unwrap()
                .is_empty()
        );
        // What cannot be listed says why, in the server's words.
        let err = remote
            .list(&format!("{dir}/plain.txt"), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Not a directory"), "{err}");
        let err = remote
            .list(&format!("{dir}/missing"), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No such file"), "{err}");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn file_management_on_the_local_machine() {
        let Some(remote) = local().await else { return };
        let dir = scratch("ops");
        let path = |name: &str| format!("{dir}/{name}");

        remote.mkdir(&path("a dir")).await.unwrap();
        assert!(std::path::Path::new(&path("a dir")).is_dir());
        assert!(remote.mkdir(&path("a dir")).await.is_err());
        std::fs::write(path("a dir/file"), b"contents\n").unwrap();

        // stat follows a link, lstat does not.
        remote.symlink(&path("link"), "a dir").await.unwrap();
        assert_eq!(
            std::fs::read_link(path("link")).unwrap().to_str(),
            Some("a dir")
        );
        let link = remote.lstat(&path("link"), None).await.unwrap();
        assert!(link.is_symlink && !link.is_dir);
        assert_eq!(
            (link.name.as_str(), link.path.as_str()),
            ("link", path("link").as_str())
        );
        assert!(remote.stat(&path("link"), None).await.unwrap().is_dir);
        assert_eq!(remote.read_link(&path("link")).await.unwrap(), "a dir");
        assert!(remote.read_link(&path("a dir")).await.is_err());
        assert!(remote.lstat(&path("missing"), None).await.is_err());
        // A link is not made over, or inside, what is there already.
        assert!(remote.symlink(&path("link"), "elsewhere").await.is_err());
        assert!(remote.symlink(&path("a dir"), "elsewhere").await.is_err());
        assert!(!std::path::Path::new(&path("a dir/elsewhere")).exists());

        // The directory a path leads to, links resolved.
        assert_eq!(remote.realpath(&path("link")).await.unwrap(), path("a dir"));
        let here = std::env::current_dir().unwrap();
        assert_eq!(remote.realpath(".").await.unwrap(), here.to_str().unwrap());
        assert!(remote.realpath(&path("a dir/file")).await.is_err());

        assert_eq!(
            remote.read_file(&path("a dir/file")).await.unwrap(),
            b"contents\n"
        );
        assert!(remote.read_file(&path("missing")).await.is_err());

        // A rename moves, and leaves alone whatever is in its way.
        remote
            .rename(&path("a dir/file"), &path("moved"))
            .await
            .unwrap();
        assert!(std::path::Path::new(&path("moved")).is_file());
        std::fs::write(path("other"), b"other").unwrap();
        let err = remote
            .rename(&path("other"), &path("moved"))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), format!("{} already exists", path("moved")));
        assert!(remote.rename(&path("other"), &path("a dir")).await.is_err());
        assert!(remote.rename(&path("other"), &path("link")).await.is_err());
        assert_eq!(std::fs::read(path("moved")).unwrap(), b"contents\n");
        assert_eq!(std::fs::read(path("other")).unwrap(), b"other");

        // Modes are set exactly, on a directory too, where chmod would
        // otherwise keep the setgid bit.
        let mode = |name: &str| std::fs::metadata(path(name)).unwrap().mode() & 0o7777;
        remote.chmod(&path("moved"), 0o4750).await.unwrap();
        assert_eq!(mode("moved"), 0o4750);
        remote.chmod(&path("a dir"), 0o2775).await.unwrap();
        assert_eq!(mode("a dir"), 0o2775);
        remote.chmod(&path("a dir"), 0o755).await.unwrap();
        assert_eq!(mode("a dir"), 0o755);

        // Ownership: all this user may do is hand a file to itself.
        let meta = std::fs::metadata(path("moved")).unwrap();
        let (uid, gid) = (meta.uid(), meta.gid());
        remote
            .chown(&path("moved"), Some(uid), Some(gid))
            .await
            .unwrap();
        remote.chown(&path("moved"), Some(uid), None).await.unwrap();
        remote.chown(&path("moved"), None, Some(gid)).await.unwrap();
        remote.chown(&path("moved"), None, None).await.unwrap();
        assert!(
            remote
                .chown(&path("missing"), Some(uid), None)
                .await
                .is_err()
        );

        // Removing: files and links one way, empty directories another.
        assert!(remote.remove_file(&path("a dir")).await.is_err());
        assert!(remote.remove_dir(&path("moved")).await.is_err());
        remote.remove_file(&path("link")).await.unwrap();
        assert!(std::path::Path::new(&path("a dir")).is_dir());
        remote.remove_file(&path("moved")).await.unwrap();
        std::fs::write(path("a dir/in the way"), b"").unwrap();
        assert!(remote.remove_dir(&path("a dir")).await.is_err());
        remote.remove_file(&path("a dir/in the way")).await.unwrap();
        remote.remove_dir(&path("a dir")).await.unwrap();
        assert!(!std::path::Path::new(&path("a dir")).exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_copy_within_the_server_opens_both_ends() {
        let Some(remote) = local().await else { return };
        let dir = scratch("copy");
        let payload: Vec<u8> = (0..=255u8).cycle().take(200_000).collect();
        std::fs::write(format!("{dir}/from"), &payload).unwrap();

        // Through a link, whose own size is not the file's.
        std::os::unix::fs::symlink("from", format!("{dir}/link")).unwrap();
        let (mut reader, mut writer) = remote
            .open_copy(&format!("{dir}/link"), &format!("{dir}/to"))
            .await
            .unwrap();
        assert_eq!(reader.size().await, Some(payload.len() as u64));
        assert_eq!(writer.size().await, None);
        let mut chunk = vec![0u8; 16 * 1024];
        loop {
            let n = reader.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            writer.write_all(&chunk[..n]).await.unwrap();
        }
        reader.finish().await.unwrap();
        writer.finish().await.unwrap();
        assert!(std::fs::read(format!("{dir}/to")).unwrap() == payload);

        // A source that is not there is the error, named as the source.
        let err = remote
            .open_copy(&format!("{dir}/missing"), &format!("{dir}/to"))
            .await
            .err()
            .expect("there is no such file");
        let message = format!("{err:#}");
        assert!(
            message.starts_with(&format!("opening remote {dir}/missing")),
            "{message}"
        );
        assert!(message.contains("No such file"), "{message}");

        // Starting anywhere but at the beginning is not something scp does.
        assert!(remote.open_read(&format!("{dir}/from"), 1).await.is_err());
        assert!(remote.open_write(&format!("{dir}/to"), 1, 2).await.is_err());
        let capabilities = remote.capabilities();
        assert!(!capabilities.resume && capabilities.fixed_size);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failed_command_speaks_for_itself() {
        let said = |text: &str, status| {
            failure(&Output {
                status,
                text: text.as_bytes().to_vec(),
            })
            .to_string()
        };
        assert_eq!(
            said(
                "\nmv: cannot stat 'a': No such file or directory\nmore\n",
                1
            ),
            "mv: cannot stat 'a': No such file or directory"
        );
        assert_eq!(
            said("", 3),
            "the command failed on the server (exit status 3)"
        );
        // Braces in what the server said are not a format string here.
        assert_eq!(said("rm: cannot remove '{}'", 1), "rm: cannot remove '{}'");
    }
}
