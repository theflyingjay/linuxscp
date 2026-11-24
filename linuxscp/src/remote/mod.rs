//! The server side of a session, behind one interface whatever protocol
//! reaches it. [`fsops`](crate::fsops) and the transfer engine work through
//! [`Remote`]; each variant speaks one protocol.
//!
//! Paths are absolute paths on the server. `names` is the session's map
//! from numeric owner and group ids to names, for the listings that show
//! them.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::Context as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::sessions::IdNames;
use crate::tr;
use crate::types::FsEntry;

pub mod scp;
pub mod sftp;

/// What a protocol can do beyond the operations every [`Remote`] has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Files can be read and written starting at an offset, which is what
    /// continuing an interrupted transfer takes.
    pub resume: bool,
    /// A file opened for writing has to be given exactly the number of
    /// bytes it was opened with, so that number had better be right.
    pub fixed_size: bool,
}

/// A connected server.
pub enum Remote {
    Sftp(sftp::SftpRemote),
    Scp(scp::ScpRemote),
}

/// Forward a call to whichever protocol this remote (or file) is on. Every
/// protocol's type has the same methods, so one expression serves them all.
macro_rules! each {
    ($value:expr, $inner:ident => $call:expr) => {
        match $value {
            Self::Sftp($inner) => $call,
            Self::Scp($inner) => $call,
        }
    };
}

fn opening(path: &str) -> String {
    tr!("opening remote {}", path)
}

fn creating(path: &str) -> String {
    tr!("creating remote {}", path)
}

impl Remote {
    pub fn capabilities(&self) -> Capabilities {
        each!(self, remote => remote.capabilities())
    }

    /// A directory listing for a pane: symbolic links say where they point
    /// and whether that is a directory.
    pub async fn list(&self, path: &str, names: Option<&IdNames>) -> anyhow::Result<Vec<FsEntry>> {
        each!(self, remote => remote.list(path, names).await)
    }

    /// A directory's entries as the server stores them: a symbolic link is
    /// reported as a link and nothing more. Cheaper than [`Self::list`].
    pub async fn read_dir(
        &self,
        path: &str,
        names: Option<&IdNames>,
    ) -> anyhow::Result<Vec<FsEntry>> {
        each!(self, remote => remote.read_dir(path, names).await)
    }

    /// Describe `path` itself, without following a symbolic link.
    pub async fn lstat(&self, path: &str, names: Option<&IdNames>) -> anyhow::Result<FsEntry> {
        each!(self, remote => remote.lstat(path, names).await)
    }

    /// Describe what `path` leads to, following symbolic links.
    pub async fn stat(&self, path: &str, names: Option<&IdNames>) -> anyhow::Result<FsEntry> {
        each!(self, remote => remote.stat(path, names).await)
    }

    /// The absolute path of a directory. A relative path starts from the
    /// directory the session opened in, so `.` is that directory.
    pub async fn realpath(&self, path: &str) -> anyhow::Result<String> {
        each!(self, remote => remote.realpath(path).await)
    }

    pub async fn mkdir(&self, path: &str) -> anyhow::Result<()> {
        each!(self, remote => remote.mkdir(path).await)
    }

    /// Rename `from` to `to`, which must not exist yet.
    pub async fn rename(&self, from: &str, to: &str) -> anyhow::Result<()> {
        each!(self, remote => remote.rename(from, to).await)
    }

    /// Remove a file or a symbolic link, but not a directory.
    pub async fn remove_file(&self, path: &str) -> anyhow::Result<()> {
        each!(self, remote => remote.remove_file(path).await)
    }

    /// Remove an empty directory.
    pub async fn remove_dir(&self, path: &str) -> anyhow::Result<()> {
        each!(self, remote => remote.remove_dir(path).await)
    }

    /// Set the permission bits (the low 12 bits of the mode).
    pub async fn chmod(&self, path: &str, mode: u32) -> anyhow::Result<()> {
        each!(self, remote => remote.chmod(path, mode).await)
    }

    /// Change the owner, the group or both; `None` leaves that one alone.
    pub async fn chown(
        &self,
        path: &str,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> anyhow::Result<()> {
        each!(self, remote => remote.chown(path, uid, gid).await)
    }

    /// Create a symbolic link at `link` pointing to `target`.
    pub async fn symlink(&self, link: &str, target: &str) -> anyhow::Result<()> {
        each!(self, remote => remote.symlink(link, target).await)
    }

    pub async fn read_link(&self, path: &str) -> anyhow::Result<String> {
        each!(self, remote => remote.read_link(path).await)
    }

    /// The whole contents of a small file.
    pub async fn read_file(&self, path: &str) -> anyhow::Result<Vec<u8>> {
        each!(self, remote => remote.read_file(path).await)
    }

    /// Open a file for reading from `offset` on.
    pub async fn open_read(&self, path: &str, offset: u64) -> anyhow::Result<File> {
        match self {
            Self::Sftp(remote) => remote.open_read(path, offset).await.map(File::Sftp),
            Self::Scp(remote) => remote.open_read(path, offset).await.map(File::Scp),
        }
        .with_context(|| opening(path))
    }

    /// Open a file for writing, creating it if needed. Writing starts at
    /// `offset`; at 0 whatever the file held is replaced. `size` is the
    /// length the file will have once the copy is complete, which some
    /// protocols have to announce before the first byte (see
    /// [`Capabilities::fixed_size`]).
    pub async fn open_write(&self, path: &str, offset: u64, size: u64) -> anyhow::Result<File> {
        match self {
            Self::Sftp(remote) => remote.open_write(path, offset).await.map(File::Sftp),
            Self::Scp(remote) => remote.open_write(path, offset, size).await.map(File::Scp),
        }
        .with_context(|| creating(path))
    }

    /// Open both ends of a copy from one path on this server to another:
    /// `from` as [`Self::open_read`] would and `to` as [`Self::open_write`]
    /// would. A protocol that needs something of the server for every open
    /// file takes what both need in one step here, so that copies cannot
    /// each hold half of it and wait for the other half.
    pub async fn open_copy(
        &self,
        from: &str,
        to: &str,
        offset: u64,
        size: u64,
    ) -> anyhow::Result<(File, File)> {
        match self {
            Self::Sftp(_) => {
                let mut reader = self.open_read(from, offset).await?;
                match self.open_write(to, offset, size).await {
                    Ok(writer) => Ok((reader, writer)),
                    Err(err) => {
                        reader.close().await;
                        Err(err)
                    }
                }
            }
            Self::Scp(remote) => {
                anyhow::ensure!(offset == 0, "scp cannot start in the middle of a file");
                let (reader, writer) = remote.open_copy(from, to).await?;
                Ok((File::Scp(reader), File::Scp(writer)))
            }
        }
    }
}

/// A file opened on a [`Remote`], for one direction of one copy.
///
/// Dropping one is not how to be done with it: a copy that got all of its
/// data through calls [`Self::finish`], and every copy calls
/// [`Self::close`].
pub enum File {
    Sftp(sftp::File),
    Scp(scp::File),
}

impl File {
    /// How many bytes a file opened for reading has to give, asked of the
    /// file itself. A listing may be out of date by now, and for a symbolic
    /// link it has the size of the link, not of what is read through it.
    pub async fn size(&mut self) -> Option<u64> {
        each!(self, file => file.size().await)
    }

    /// Complete this end of a copy once all of its data has gone through.
    /// For a file being written this sends what is still buffered and has
    /// the server confirm the file; for a file being read it is where the
    /// server confirms that it sent everything. Until this has returned
    /// `Ok` for both ends, the copy has not succeeded.
    pub async fn finish(&mut self) -> io::Result<()> {
        each!(self, file => file.finish().await)
    }

    /// Release the file after a copy, whether or not it completed. What
    /// cannot be cleaned up is logged rather than reported.
    pub async fn close(&mut self) {
        each!(self, file => file.close().await)
    }
}

impl AsyncRead for File {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        each!(self.get_mut(), file => Pin::new(file).poll_read(cx, buf))
    }
}

impl AsyncWrite for File {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        each!(self.get_mut(), file => Pin::new(file).poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each!(self.get_mut(), file => Pin::new(file).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        each!(self.get_mut(), file => Pin::new(file).poll_shutdown(cx))
    }
}
