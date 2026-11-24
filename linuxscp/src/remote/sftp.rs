//! The SFTP protocol, spoken by russh-sftp over the pipes of an `ssh`
//! process that runs the server's sftp subsystem (or `sftp-server` itself,
//! for elevated sessions).

use std::io::{self, SeekFrom};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use russh_sftp::client::SftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::fs::File as SftpFile;
use russh_sftp::protocol::{FileAttributes, FileType, OpenFlags};
use tokio::io::{AsyncRead, AsyncSeekExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use super::Capabilities;
use crate::fsops::{file_name, join};
use crate::sessions::IdNames;
use crate::ssh::connect::{MAX_CONCURRENT_WRITES, REQUEST_TIMEOUT_SECS, TRANSFER_TIMEOUT_SECS};
use crate::tr;
use crate::types::FsEntry;

/// An SFTP session. Cloning it gives another handle on the same session,
/// which is how a file open on it sends its writes.
#[derive(Clone)]
pub struct SftpRemote {
    session: Arc<SftpSession>,
    /// Held while [`Self::send_write`] has the session's timeout switched.
    write_gate: Arc<Mutex<()>>,
}

impl SftpRemote {
    pub(crate) fn new(session: Arc<SftpSession>) -> Self {
        Self {
            session,
            write_gate: Arc::default(),
        }
    }

    /// Send a write of file data: a request that gets
    /// [`TRANSFER_TIMEOUT_SECS`] to be answered, not the request timeout
    /// the session applies to everything else.
    ///
    /// russh-sftp has one timeout per session, and each request keeps the
    /// value that was in force when it was sent. So the session is switched
    /// over for just as long as `send` runs, and `send` must do nothing but
    /// queue the write, which takes microseconds. The gate keeps two
    /// transfers on one session from interleaving their switches. A request
    /// that another task sends during those microseconds gets the longer
    /// timeout as well, which would only show if the server then never
    /// answered it.
    fn send_write<T>(&self, send: impl FnOnce() -> T) -> T {
        /// Puts the request timeout back and only then, as its field is
        /// dropped, opens the gate to the next write.
        struct Switched<'a> {
            sftp: &'a SftpSession,
            _gate: MutexGuard<'a, ()>,
        }
        impl Drop for Switched<'_> {
            fn drop(&mut self) {
                self.sftp.set_timeout(REQUEST_TIMEOUT_SECS);
            }
        }
        // A poisoned gate means a transfer panicked while sending; the
        // timeout was put back as it unwound, so carry on.
        let gate = self
            .write_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _switched = Switched {
            sftp: &self.session,
            _gate: gate,
        };
        self.session.set_timeout(TRANSFER_TIMEOUT_SECS);
        send()
    }

    pub(super) fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume: true,
            fixed_size: false,
        }
    }

    pub(super) async fn read_dir(
        &self,
        path: &str,
        names: Option<&IdNames>,
    ) -> anyhow::Result<Vec<FsEntry>> {
        let entries = self.session.read_dir(path.to_owned()).await?;
        let mut out = Vec::new();
        for entry in entries {
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            let full = join(path, &name);
            out.push(entry_from_attrs(&full, &name, &entry.metadata(), names));
        }
        Ok(out)
    }

    pub(super) async fn list(
        &self,
        path: &str,
        names: Option<&IdNames>,
    ) -> anyhow::Result<Vec<FsEntry>> {
        let mut entries = self.read_dir(path, names).await?;
        for entry in &mut entries {
            // Show what symlinks point at (dir-ness drives navigation).
            if entry.is_symlink {
                if let Ok(target_attrs) = self.session.metadata(entry.path.clone()).await {
                    entry.is_dir = target_attrs.file_type().is_dir();
                }
                entry.link_target = self.session.read_link(entry.path.clone()).await.ok();
            }
        }
        Ok(entries)
    }

    pub(super) async fn lstat(
        &self,
        path: &str,
        names: Option<&IdNames>,
    ) -> anyhow::Result<FsEntry> {
        let attrs = self.session.symlink_metadata(path.to_owned()).await?;
        Ok(entry_from_attrs(path, file_name(path), &attrs, names))
    }

    pub(super) async fn stat(
        &self,
        path: &str,
        names: Option<&IdNames>,
    ) -> anyhow::Result<FsEntry> {
        let attrs = self.session.metadata(path.to_owned()).await?;
        Ok(entry_from_attrs(path, file_name(path), &attrs, names))
    }

    pub(super) async fn realpath(&self, path: &str) -> anyhow::Result<String> {
        Ok(self.session.canonicalize(path).await?)
    }

    pub(super) async fn mkdir(&self, path: &str) -> anyhow::Result<()> {
        Ok(self.session.create_dir(path.to_owned()).await?)
    }

    pub(super) async fn rename(&self, from: &str, to: &str) -> anyhow::Result<()> {
        Ok(self.session.rename(from.to_owned(), to.to_owned()).await?)
    }

    pub(super) async fn remove_file(&self, path: &str) -> anyhow::Result<()> {
        Ok(self.session.remove_file(path.to_owned()).await?)
    }

    pub(super) async fn remove_dir(&self, path: &str) -> anyhow::Result<()> {
        Ok(self.session.remove_dir(path.to_owned()).await?)
    }

    pub(super) async fn chmod(&self, path: &str, mode: u32) -> anyhow::Result<()> {
        let mut attrs = self.session.metadata(path.to_owned()).await?;
        // Preserve the file-type bits, replace the permission bits.
        let type_bits = attrs.permissions.unwrap_or(0) & !0o7777;
        attrs.permissions = Some(type_bits | (mode & 0o7777));
        attrs.size = None;
        attrs.uid = None;
        attrs.gid = None;
        attrs.atime = None;
        attrs.mtime = None;
        Ok(self.session.set_metadata(path.to_owned(), attrs).await?)
    }

    pub(super) async fn chown(
        &self,
        path: &str,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> anyhow::Result<()> {
        // SFTPv3 sends uid and gid together, so fill the missing half
        // from the file's current attributes.
        let current = self.session.metadata(path.to_owned()).await?;
        let mut attrs = FileAttributes::empty();
        attrs.uid = uid.or(current.uid);
        attrs.gid = gid.or(current.gid);
        if attrs.uid.is_none() || attrs.gid.is_none() {
            anyhow::bail!(tr!("server did not report current owner ids for {}", path));
        }
        Ok(self.session.set_metadata(path.to_owned(), attrs).await?)
    }

    pub(super) async fn symlink(&self, link: &str, target: &str) -> anyhow::Result<()> {
        // OpenSSH's sftp-server historically swaps SSH_FXP_SYMLINK's
        // linkpath/targetpath relative to the draft standard, so the
        // first path on the wire must be the *target*. russh-sftp sends
        // its first argument first — hence target, then link.
        Ok(self
            .session
            .symlink(target.to_owned(), link.to_owned())
            .await?)
    }

    pub(super) async fn read_link(&self, path: &str) -> anyhow::Result<String> {
        Ok(self.session.read_link(path.to_owned()).await?)
    }

    pub(super) async fn read_file(&self, path: &str) -> anyhow::Result<Vec<u8>> {
        Ok(self.session.read(path).await?)
    }

    pub(super) async fn open_read(&self, path: &str, offset: u64) -> anyhow::Result<File> {
        let mut file = self
            .session
            .open_with_flags(path.to_owned(), OpenFlags::READ)
            .await?;
        if offset > 0 {
            // SeekFrom::Start never touches the server, so this can't
            // fail.
            file.seek(SeekFrom::Start(offset)).await?;
        }
        Ok(File {
            file: Box::new(file),
            writing: false,
            remote: self.clone(),
        })
    }

    pub(super) async fn open_write(&self, path: &str, offset: u64) -> anyhow::Result<File> {
        let flags = if offset == 0 {
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE
        } else {
            OpenFlags::WRITE | OpenFlags::CREATE
        };
        let mut file = self.session.open_with_flags(path.to_owned(), flags).await?;
        if offset > 0 {
            file.seek(SeekFrom::Start(offset)).await?;
        }
        Ok(File {
            file: Box::new(file),
            writing: true,
            remote: self.clone(),
        })
    }
}

fn entry_from_attrs(
    path: &str,
    name: &str,
    attrs: &FileAttributes,
    names: Option<&IdNames>,
) -> FsEntry {
    let file_type: FileType = attrs.file_type();
    // Prefer names the server sent, then the session's /etc/passwd and
    // /etc/group maps, then the raw numeric ids.
    let owner = attrs.user.clone().or_else(|| {
        attrs.uid.map(|uid| {
            names
                .and_then(|n| n.users.get(&uid).cloned())
                .unwrap_or_else(|| uid.to_string())
        })
    });
    let group = attrs.group.clone().or_else(|| {
        attrs.gid.map(|gid| {
            names
                .and_then(|n| n.groups.get(&gid).cloned())
                .unwrap_or_else(|| gid.to_string())
        })
    });
    FsEntry {
        name: name.to_owned(),
        path: path.to_owned(),
        is_dir: file_type.is_dir(),
        is_symlink: file_type.is_symlink(),
        size: attrs.size.unwrap_or(0),
        mtime: attrs.mtime.map(|t| t as i64),
        mode: attrs.permissions.map(|p| p & 0o7777),
        owner,
        group,
        link_target: None,
    }
}

/// A file open on an SFTP session.
///
/// A copy closes its handle explicitly and waits for the server to confirm
/// it. Dropping the russh-sftp file closes it as well, but only by sending
/// the request, so a job could report its outcome while the server was
/// still working through that file's in-flight writes.
pub struct File {
    /// Boxed: several times the size of the other kinds of file a copy can
    /// have open.
    file: Box<SftpFile>,
    /// Opened for writing, so finishing it sends what is still queued and
    /// closes the handle. A file being read has nothing left to confirm.
    writing: bool,
    /// The session the file is on. Writes are sent through it, which is
    /// what gives them longer to be acknowledged than other requests (see
    /// [`SftpRemote::send_write`]).
    remote: SftpRemote,
}

impl File {
    pub(super) async fn size(&mut self) -> Option<u64> {
        self.file.metadata().await.ok()?.size
    }

    pub(super) async fn finish(&mut self) -> io::Result<()> {
        if self.writing {
            self.file.shutdown().await
        } else {
            Ok(())
        }
    }

    /// Close the handle and wait for the server's reply. Best-effort: a
    /// handle that has not settled within the grace period is left to the
    /// russh-sftp file's drop, which sends the close without waiting, so a
    /// stalled connection can delay a worker but never wedge it.
    pub(super) async fn close(&mut self) {
        const GRACE: Duration = Duration::from_secs(30);
        // After a failed or cancelled copy, each `shutdown` call reports
        // one failed in-flight write and stops there; only a call that
        // finds none left goes on to close the handle. That makes one
        // attempt per write that can be in flight, then the one that closes.
        const ATTEMPTS: usize = MAX_CONCURRENT_WRITES + 1;
        let file = &mut self.file;
        let settle = async {
            for _ in 0..ATTEMPTS {
                match file.shutdown().await {
                    Ok(()) => return true,
                    // The handle went with the session.
                    Err(err) if session_ended(&err) => return true,
                    Err(_) => {}
                }
            }
            false
        };
        if !matches!(tokio::time::timeout(GRACE, settle).await, Ok(true)) {
            tracing::debug!("remote file close was not confirmed; leaving it to drop");
        }
    }
}

/// Whether an error from a remote file means its SFTP session is over (ssh
/// exited, or the session was closed) rather than that the server refused a
/// request. russh-sftp reports both a request it can no longer send and one
/// whose reply will never arrive as `UnexpectedBehavior`.
fn session_ended(err: &io::Error) -> bool {
    matches!(
        err.get_ref()
            .and_then(|inner| inner.downcast_ref::<SftpError>()),
        Some(SftpError::UnexpectedBehavior(_))
    )
}

impl AsyncRead for File {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.file).poll_read(cx, buf)
    }
}

impl AsyncWrite for File {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        // The file's `poll_write` queues the write and returns without
        // waiting for the server, which is all that `send_write` allows.
        let File { file, remote, .. } = &mut *self;
        remote.send_write(|| Pin::new(&mut **file).poll_write(cx, buf))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.file).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.file).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use tokio::io::{AsyncReadExt, DuplexStream};
    use tokio::task::JoinHandle;

    // SFTP packet types and status codes (draft-ietf-secsh-filexfer-02),
    // as far as the scripted server below needs them.
    const FXP_INIT: u8 = 1;
    const FXP_VERSION: u8 = 2;
    const FXP_OPEN: u8 = 3;
    const FXP_CLOSE: u8 = 4;
    const FXP_WRITE: u8 = 6;
    const FXP_STAT: u8 = 17;
    const FXP_STATUS: u8 = 101;
    const FXP_HANDLE: u8 = 102;
    const FX_OK: u32 = 0;
    const FX_FAILURE: u32 = 4;

    /// What the scripted server does with a write request.
    #[derive(Clone, Copy)]
    enum Writes {
        /// Answer with a failure status, as a full disk would.
        Refused,
        /// Never answer.
        Unanswered,
        /// Accept it, but only after this long.
        Late(Duration),
    }

    fn put_string(packet: &mut Vec<u8>, text: &[u8]) {
        packet.extend_from_slice(&(text.len() as u32).to_be_bytes());
        packet.extend_from_slice(text);
    }

    fn put_status(packet: &mut Vec<u8>, id: &[u8], code: u32) {
        packet.push(FXP_STATUS);
        packet.extend_from_slice(id);
        packet.extend_from_slice(&code.to_be_bytes());
        put_string(packet, b"status");
        put_string(packet, b"en");
    }

    /// A minimal SFTP server on the far end of an in-memory pipe: enough of
    /// the protocol to open a file, then treat every write to it as
    /// `writes` says. It never answers a stat. `closes` counts the close
    /// requests it has answered.
    async fn serve(mut stream: DuplexStream, writes: Writes, closes: Arc<AtomicU32>) {
        loop {
            let Ok(len) = stream.read_u32().await else {
                return;
            };
            let mut request = vec![0u8; len as usize];
            if stream.read_exact(&mut request).await.is_err() {
                return;
            }
            // Every request but INIT starts with its id.
            let (kind, id) = (request[0], &request[1..5]);
            let mut reply = Vec::new();
            match kind {
                FXP_INIT => {
                    reply.push(FXP_VERSION);
                    reply.extend_from_slice(&3u32.to_be_bytes());
                }
                FXP_OPEN => {
                    reply.push(FXP_HANDLE);
                    reply.extend_from_slice(id);
                    put_string(&mut reply, b"handle");
                }
                FXP_WRITE => match writes {
                    Writes::Refused => put_status(&mut reply, id, FX_FAILURE),
                    Writes::Unanswered => continue,
                    Writes::Late(delay) => {
                        tokio::time::sleep(delay).await;
                        put_status(&mut reply, id, FX_OK);
                    }
                },
                FXP_STAT => continue,
                FXP_CLOSE => {
                    closes.fetch_add(1, Ordering::SeqCst);
                    put_status(&mut reply, id, FX_OK);
                }
                _ => put_status(&mut reply, id, FX_OK),
            }
            let mut packet = (reply.len() as u32).to_be_bytes().to_vec();
            packet.extend_from_slice(&reply);
            if stream.write_all(&packet).await.is_err() {
                return;
            }
        }
    }

    /// A remote file open for writing on a session with the scripted
    /// server, set up as `connect` sets up real ones. Aborting the returned
    /// task is the server going away.
    async fn remote_file(writes: Writes) -> (File, Arc<AtomicU32>, JoinHandle<()>) {
        let (client, server) = tokio::io::duplex(4096);
        let closes = Arc::new(AtomicU32::new(0));
        let server = tokio::spawn(serve(server, writes, closes.clone()));
        let sftp = SftpSession::new_with_config(client, crate::ssh::connect::sftp_config())
            .await
            .expect("handshake with the scripted server");
        sftp.set_timeout(REQUEST_TIMEOUT_SECS);
        let file = SftpRemote::new(Arc::new(sftp))
            .open_write("file", 0)
            .await
            .expect("open on the scripted server");
        (file, closes, server)
    }

    /// Fail a test promptly instead of sitting out the engine's timeouts.
    async fn promptly<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), future)
            .await
            .expect("did not finish in time")
    }

    #[tokio::test]
    async fn close_gets_past_a_full_window_of_failed_writes() {
        let (mut stream, closes, _server) = remote_file(Writes::Refused).await;
        // As many writes as can be in flight, every one of them refused.
        for _ in 0..MAX_CONCURRENT_WRITES {
            stream.write_all(b"data").await.unwrap();
        }
        promptly(stream.close()).await;
        // Checked while the file is still alive: had `close` given up
        // early, dropping the file would send the close instead.
        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn session_end_is_told_apart_from_a_refused_request() {
        let (mut stream, _closes, _server) = remote_file(Writes::Refused).await;
        stream.write_all(b"data").await.unwrap();
        let refused = promptly(stream.shutdown()).await.unwrap_err();
        assert!(!session_ended(&refused), "{refused:?}");

        // A write whose reply will never come, then no session at all.
        let (mut stream, _closes, server) = remote_file(Writes::Unanswered).await;
        stream.write_all(b"data").await.unwrap();
        server.abort();
        let unanswered = promptly(stream.shutdown()).await.unwrap_err();
        assert!(session_ended(&unanswered), "{unanswered:?}");
        let unsendable = promptly(stream.shutdown()).await.unwrap_err();
        assert!(session_ended(&unsendable), "{unsendable:?}");
    }

    // The two tests below run on a paused clock, which skips ahead whenever
    // everything is waiting, so their minutes pass at once.

    #[tokio::test(start_paused = true)]
    async fn a_write_may_take_far_longer_than_other_requests_to_be_answered() {
        // On a slow uplink a write is acknowledged once everything in
        // flight ahead of it has crossed the link.
        let late = Duration::from_secs(REQUEST_TIMEOUT_SECS + 60);
        assert!(late < Duration::from_secs(TRANSFER_TIMEOUT_SECS));
        let (mut stream, closes, _server) = remote_file(Writes::Late(late)).await;
        let started = tokio::time::Instant::now();

        stream.write_all(b"data").await.unwrap();
        // Waits for the write to be acknowledged, then closes the file.
        stream
            .finish()
            .await
            .expect("the write outlasts the request timeout");

        assert!(started.elapsed() >= late);
        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn sending_a_write_leaves_other_requests_on_the_request_timeout() {
        let (mut stream, _closes, _server) = remote_file(Writes::Unanswered).await;
        stream.write_all(b"data").await.unwrap();
        let started = tokio::time::Instant::now();

        let unanswered = stream.remote.session.metadata("file").await;

        assert!(
            matches!(unanswered, Err(SftpError::Timeout)),
            "{unanswered:?}"
        );
        assert_eq!(started.elapsed().as_secs(), REQUEST_TIMEOUT_SECS);
    }

    #[tokio::test]
    async fn write_sends_on_one_session_take_turns() {
        // Several files upload over one session at once. Were two of them
        // sending at the same moment, the first to finish would switch the
        // timeout back before the other had sent its write.
        let (stream, _closes, _server) = remote_file(Writes::Unanswered).await;
        let remote = &stream.remote;
        let second_sent = AtomicBool::new(false);

        std::thread::scope(|threads| {
            remote.send_write(|| {
                threads.spawn(|| remote.send_write(|| second_sent.store(true, Ordering::SeqCst)));
                // Ample time for the other thread to get in, if it could.
                std::thread::sleep(Duration::from_millis(100));
                assert!(!second_sent.load(Ordering::SeqCst));
            });
        });

        assert!(second_sent.load(Ordering::SeqCst));
    }
}
