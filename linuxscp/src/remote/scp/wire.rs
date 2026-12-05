//! The scp protocol: what the server's `scp -t` (take a file) and `scp -f`
//! (send one) speak on their standard streams, and the file a transfer
//! copies through while one of them runs in a shell.
//!
//! The two sides take turns at fixed points. A single zero byte says "go
//! on"; a 1 or a 2 followed by a line of text says what went wrong, 2
//! meaning that its sender has given up altogether. A file is announced by
//! a control record, `C<mode> <size> <name>`, and then sent as exactly that
//! many bytes and a zero.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::channel::{Lease, Output, Shell, stalled};
use crate::fsops;
use crate::ssh::connect::shell_quote;
use crate::tr;

/// Exit status of an upload's command when its target is a directory, and
/// scp is not started at all.
const TARGET_IS_DIRECTORY: i32 = 21;

/// What the other side said in place of "go on".
enum Trouble {
    /// 1 or 2 and a message: scp could not do what it was asked.
    Refused(String),
    /// Something else entirely, so scp is not there to talk to: the
    /// command has ended and this is the first byte of its frame.
    Ended(u8),
}

/// Read the other side's turn: `Ok` if it says to go on.
async fn turn(shell: &mut Shell) -> io::Result<Result<(), Trouble>> {
    Ok(match shell.read_byte().await? {
        0 => Ok(()),
        1 | 2 => Err(Trouble::Refused(message(&shell.read_line().await?))),
        other => Err(Trouble::Ended(other)),
    })
}

fn message(line: &[u8]) -> String {
    String::from_utf8_lossy(line).trim().to_owned()
}

/// Start `scp -t` on `path` and announce a file of `size` bytes. When this
/// returns, scp is waiting for exactly that many.
///
/// If scp turns the file down it is left where it is, waiting for another
/// record, and the shell with it: an upload that fails costs the shell it
/// ran in.
async fn begin_upload(shell: &mut Shell, path: &str, size: u64) -> io::Result<()> {
    let target = shell_quote(path);
    // Pointed at a directory, scp would put the file inside it, under the
    // name the record gives.
    let line = shell.framed(&format!(
        "( if [ -d {target} ]; then exit {TARGET_IS_DIRECTORY}; fi; \
         exec scp -q -t -- {target} ) 2>/dev/null"
    ));
    shell.send_line(&line).await?;
    // scp says when it is ready, and then what it makes of the file. The
    // mode is the one a new file gets before the server's umask.
    started(shell, path).await?;
    let record = format!("C0666 {size} {}\n", record_name(path));
    shell.send(record.as_bytes()).await?;
    started(shell, path).await
}

/// scp's turn while an upload is starting, when scp may not be there.
async fn started(shell: &mut Shell, path: &str) -> io::Result<()> {
    match turn(shell).await? {
        Ok(()) => Ok(()),
        Err(Trouble::Refused(message)) => Err(io::Error::other(message)),
        Err(Trouble::Ended(byte)) => Err(not_started(shell.read_frame(&[byte]).await?, path)),
    }
}

/// scp's turn in the middle of a file, where only scp can be talking.
async fn acknowledged(shell: &mut Shell) -> io::Result<()> {
    match turn(shell).await? {
        Ok(()) => Ok(()),
        Err(Trouble::Refused(message)) => Err(io::Error::other(message)),
        Err(Trouble::Ended(_)) => Err(out_of_step()),
    }
}

/// All of an upload's bytes have been sent: have scp confirm that it wrote
/// them, and see it off so that the shell is free again.
async fn end_upload(shell: &mut Shell) -> io::Result<()> {
    // A zero ends the data, and scp answers for the file as a whole: once
    // it has closed it, which on a slow disk is when the last of the file
    // gets there.
    shell.send(&[0]).await?;
    shell.be_patient();
    acknowledged(shell).await?;
    // It then waits for another file. `E` says there is none, which it
    // acknowledges on its way out.
    shell.send(b"E\n").await?;
    acknowledged(shell).await?;
    let end = shell.read_frame(&[]).await?;
    if end.status != 0 {
        return Err(io::Error::other(tr!(
            "scp failed on the server (exit status {})",
            end.status
        )));
    }
    Ok(())
}

/// Start `scp -f` on `path`. Returns the size it announces; that many
/// bytes of the file follow.
async fn begin_download(shell: &mut Shell, path: &str) -> io::Result<u64> {
    // scp -f waits for a zero before each thing it sends. /dev/zero has
    // them all, so this side has nothing to say and only reads.
    let line = shell.framed(&format!(
        "scp -q -f -- {} </dev/zero 2>/dev/null",
        shell_quote(path)
    ));
    shell.send_line(&line).await?;
    match shell.read_byte().await? {
        b'C' => {
            let record = shell.read_line().await?;
            // `<mode> <size> <name>`, and the name may have spaces.
            record
                .split(|&b| b == b' ')
                .nth(1)
                .and_then(|size| std::str::from_utf8(size).ok()?.parse().ok())
                .ok_or_else(out_of_step)
        }
        1 | 2 => {
            // Having said why not, scp has nothing to send and exits.
            let message = message(&shell.read_line().await?);
            shell.read_frame(&[]).await?;
            Err(io::Error::other(message))
        }
        other => Err(not_started(shell.read_frame(&[other]).await?, path)),
    }
}

/// All of a download's bytes have been read: scp says whether they were
/// the file's (it sends zeros in place of what it could not read), and
/// exits.
async fn end_download(shell: &mut Shell) -> io::Result<()> {
    let complaint = match turn(shell).await? {
        Ok(()) => None,
        Err(Trouble::Refused(message)) => Some(message),
        Err(Trouble::Ended(_)) => return Err(out_of_step()),
    };
    // Whichever it was, scp is done now and the command with it.
    let end = shell.read_frame(&[]).await?;
    if let Some(message) = complaint {
        return Err(io::Error::other(message));
    }
    if end.status != 0 {
        return Err(io::Error::other(tr!(
            "scp failed on the server (exit status {})",
            end.status
        )));
    }
    Ok(())
}

/// The file name for an upload's control record. scp only uses it when it
/// is pointed at a directory, which uploads rule out, but it turns down a
/// record whose name it does not like.
fn record_name(path: &str) -> &str {
    let name = fsops::file_name(path);
    let plain = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.bytes().any(|b| b.is_ascii_control());
    if plain { name } else { "file" }
}

/// Why a command that should have started scp ended without it.
fn not_started(end: Output, path: &str) -> io::Error {
    io::Error::other(match end.status {
        TARGET_IS_DIRECTORY => tr!("{} is a directory", path),
        126 | 127 => no_scp(),
        status => {
            let said = message(&end.text);
            if said.is_empty() {
                tr!(
                    "scp could not be started on the server (exit status {})",
                    status
                )
            } else {
                said
            }
        }
    })
}

/// What to say about a server that has no scp program to run.
pub(super) fn no_scp() -> String {
    tr!("the server has no scp command, which the SCP protocol relies on")
}

fn out_of_step() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        tr!("the server's scp did not follow the protocol"),
    )
}

fn changed_size() -> io::Error {
    io::Error::other(tr!("the file changed size while it was being copied"))
}

/// A file being copied to or from the server by its `scp` program, which
/// has a shell to itself for as long as the file takes.
///
/// The protocol has no way to start in the middle of a file and none to
/// stop early: scp is told the size before the first byte and takes or
/// sends exactly that. So a copy that ends short of it, or is abandoned,
/// is over only when scp is gone, and that happens by dropping the shell.
pub struct File {
    /// Where scp is running. Taken when the file is finished, which gives
    /// an idle shell back to the pool, or closed, which ends a busy one.
    /// Boxed: a shell is a lot to carry around in a file that is itself
    /// one variant among smaller ones.
    shell: Option<Box<Lease>>,
    uploading: bool,
    /// Bytes of the announced size that have yet to pass.
    remaining: u64,
    stall: Stall,
}

impl File {
    pub(super) async fn upload(mut shell: Lease, path: &str, size: u64) -> io::Result<Self> {
        begin_upload(&mut shell, path, size).await?;
        Ok(Self {
            shell: Some(Box::new(shell)),
            uploading: true,
            remaining: size,
            stall: Stall::default(),
        })
    }

    pub(super) async fn download(mut shell: Lease, path: &str) -> io::Result<Self> {
        let size = begin_download(&mut shell, path).await?;
        Ok(Self {
            shell: Some(Box::new(shell)),
            uploading: false,
            remaining: size,
            stall: Stall::default(),
        })
    }

    /// What is still to come of a download: all of it, before the first
    /// read.
    pub(in crate::remote) async fn size(&mut self) -> Option<u64> {
        (!self.uploading).then_some(self.remaining)
    }

    pub(in crate::remote) async fn finish(&mut self) -> io::Result<()> {
        let Some(mut shell) = self.shell.take() else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        if self.remaining != 0 {
            // The source turned out shorter than the size scp was given.
            return Err(changed_size());
        }
        if self.uploading {
            end_upload(&mut shell).await
        } else {
            end_download(&mut shell).await
        }
    }

    pub(in crate::remote) async fn close(&mut self) {
        self.shell = None;
    }

    /// The shell, and the state around it, for one poll.
    fn parts(&mut self, uploading: bool) -> io::Result<(&mut Shell, &mut u64, &mut Stall)> {
        if self.uploading != uploading {
            return Err(io::ErrorKind::Unsupported.into());
        }
        match &mut self.shell {
            Some(shell) => Ok((shell, &mut self.remaining, &mut self.stall)),
            None => Err(io::ErrorKind::NotConnected.into()),
        }
    }
}

impl AsyncRead for File {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let (shell, remaining, stall) = self.get_mut().parts(false)?;
        if *remaining == 0 {
            // The end of the file, though not of what scp has to say.
            return Poll::Ready(Ok(()));
        }
        match shell.poll_data(cx, out, *remaining) {
            Poll::Ready(Ok(count)) => {
                *remaining -= count as u64;
                stall.clear();
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => stall.poll(cx, shell.stall()).map(Err),
        }
    }
}

impl AsyncWrite for File {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let (shell, remaining, stall) = self.get_mut().parts(true)?;
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if *remaining == 0 {
            // The source has more in it than the size scp was given.
            return Poll::Ready(Err(changed_size()));
        }
        let fits = bytes
            .len()
            .min(usize::try_from(*remaining).unwrap_or(usize::MAX));
        match shell.poll_send(cx, &bytes[..fits]) {
            Poll::Ready(Ok(count)) => {
                *remaining -= count as u64;
                stall.clear();
                Poll::Ready(Ok(count))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => stall.poll(cx, shell.stall()).map(Err),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Notices a transfer that has stopped moving. The clock starts when the
/// stream has to wait and is cleared by every byte that gets through.
#[derive(Default)]
struct Stall(Option<Pin<Box<tokio::time::Sleep>>>);

impl Stall {
    fn clear(&mut self) {
        self.0 = None;
    }

    /// The stream is waiting. Ready, with the error to report, once it has
    /// been waiting for as long as `limit`.
    fn poll(&mut self, cx: &mut Context<'_>, limit: Duration) -> Poll<io::Error> {
        self.0
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)))
            .as_mut()
            .poll(cx)
            .map(|()| stalled())
    }
}

#[cfg(test)]
mod tests {
    use super::super::channel::Pool;
    use super::super::channel::tests::{have_scp, scripted};
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    /// Read what the client sends until `ending` has arrived.
    async fn read_until(server: &mut DuplexStream, ending: &[u8]) -> Vec<u8> {
        let mut seen = Vec::new();
        while !seen.ends_with(ending) {
            seen.push(server.read_u8().await.expect("the client hung up"));
        }
        seen
    }

    #[tokio::test]
    async fn an_upload_takes_its_turns() {
        let (mut shell, mut server) = scripted();
        let serve = tokio::spawn(async move {
            let command = read_until(&mut server, b"\n").await;
            server.write_all(&[0]).await.unwrap();
            let record = read_until(&mut server, b"\n").await;
            server.write_all(&[0]).await.unwrap();
            let mut data = [0u8; 5];
            server.read_exact(&mut data).await.unwrap();
            assert_eq!(server.read_u8().await.unwrap(), 0);
            server.write_all(&[0]).await.unwrap();
            assert_eq!(read_until(&mut server, b"\n").await, b"E\n");
            server.write_all(b"\0\nLSCP-test 0\n").await.unwrap();
            (command, record, data)
        });

        begin_upload(&mut shell, "/srv/it's here/a b.txt", 5)
            .await
            .unwrap();
        shell.send(b"hello").await.unwrap();
        end_upload(&mut shell).await.unwrap();

        let (command, record, data) = serve.await.unwrap();
        assert_eq!(
            String::from_utf8(command).unwrap(),
            "( if [ -d '/srv/it'\\''s here/a b.txt' ]; then exit 21; fi; \
             exec scp -q -t -- '/srv/it'\\''s here/a b.txt' ) 2>/dev/null; \
             printf '\\n%s %s\\n' LSCP-test \"$?\"\n"
        );
        assert_eq!(record, b"C0666 5 a b.txt\n");
        assert_eq!(&data, b"hello");
    }

    #[tokio::test]
    async fn an_upload_that_scp_turns_down() {
        // Refused when the file is announced.
        let (mut shell, mut server) = scripted();
        let serve = tokio::spawn(async move {
            read_until(&mut server, b"\n").await;
            server.write_all(&[0]).await.unwrap();
            read_until(&mut server, b"\n").await;
            server
                .write_all(b"\x01scp: /root/x: Permission denied\n")
                .await
                .unwrap();
            server
        });
        let err = begin_upload(&mut shell, "/root/x", 1).await.unwrap_err();
        assert_eq!(err.to_string(), "scp: /root/x: Permission denied");
        let _server = serve.await.unwrap();

        // Refused once the data is in: the disk filled up, say.
        let (mut shell, mut server) = scripted();
        let serve = tokio::spawn(async move {
            read_until(&mut server, b"\n").await;
            server.write_all(&[0]).await.unwrap();
            read_until(&mut server, b"\n").await;
            server.write_all(&[0]).await.unwrap();
            read_until(&mut server, b"x\0").await;
            server
                .write_all(b"\x01scp: /srv/x: No space left on device\n")
                .await
                .unwrap();
            server
        });
        begin_upload(&mut shell, "/srv/x", 1).await.unwrap();
        shell.send(b"x").await.unwrap();
        let err = end_upload(&mut shell).await.unwrap_err();
        assert_eq!(err.to_string(), "scp: /srv/x: No space left on device");
        let _server = serve.await.unwrap();
    }

    #[tokio::test]
    async fn an_upload_that_never_reaches_scp() {
        for (status, expected) in [
            (21, "/srv/dir is a directory"),
            (127, "the server has no scp command"),
            (3, "scp could not be started on the server (exit status 3)"),
        ] {
            let (mut shell, mut server) = scripted();
            let reply = format!("\nLSCP-test {status}\n");
            let serve = tokio::spawn(async move {
                read_until(&mut server, b"\n").await;
                server.write_all(reply.as_bytes()).await.unwrap();
                server
            });
            let err = begin_upload(&mut shell, "/srv/dir", 1).await.unwrap_err();
            assert!(err.to_string().starts_with(expected), "{err}");
            // The command ran to its end, so the shell can take another.
            assert!(shell.is_idle());
            serve.await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_download_reads_what_was_announced() {
        let (mut shell, mut server) = scripted();
        let serve = tokio::spawn(async move {
            let command = read_until(&mut server, b"\n").await;
            server
                .write_all(b"C0640 11 my file.txt\nhello\0world\0\nLSCP-test 0\n")
                .await
                .unwrap();
            (command, server)
        });
        let size = begin_download(&mut shell, "/srv/my file.txt")
            .await
            .unwrap();
        assert_eq!(size, 11);
        let mut data = Vec::new();
        for _ in 0..size {
            data.push(shell.read_byte().await.unwrap());
        }
        assert_eq!(data, b"hello\0world");
        end_download(&mut shell).await.unwrap();

        let (command, _server) = serve.await.unwrap();
        assert_eq!(
            String::from_utf8(command).unwrap(),
            "scp -q -f -- '/srv/my file.txt' </dev/zero 2>/dev/null; \
             printf '\\n%s %s\\n' LSCP-test \"$?\"\n"
        );
    }

    #[tokio::test]
    async fn a_download_that_scp_cannot_serve() {
        // No such file: scp says so and exits.
        let (mut shell, mut server) = scripted();
        server
            .write_all(b"\x01scp: /srv/gone: No such file or directory\n\nLSCP-test 1\n")
            .await
            .unwrap();
        let err = begin_download(&mut shell, "/srv/gone").await.unwrap_err();
        assert_eq!(err.to_string(), "scp: /srv/gone: No such file or directory");

        // A read error half-way: the size is made up with zeros and the
        // complaint comes where the confirmation would.
        let (mut shell, mut server) = scripted();
        server
            .write_all(b"C0644 4 f\nab\0\0\x01scp: /srv/f: Input/output error\n\nLSCP-test 1\n")
            .await
            .unwrap();
        assert_eq!(begin_download(&mut shell, "/srv/f").await.unwrap(), 4);
        for _ in 0..4 {
            shell.read_byte().await.unwrap();
        }
        let err = end_download(&mut shell).await.unwrap_err();
        assert_eq!(err.to_string(), "scp: /srv/f: Input/output error");

        // No scp at all.
        let (mut shell, mut server) = scripted();
        server.write_all(b"\nLSCP-test 127\n").await.unwrap();
        let err = begin_download(&mut shell, "/srv/f").await.unwrap_err();
        assert_eq!(err.to_string(), no_scp());
    }

    #[tokio::test]
    async fn a_transfer_that_stands_still_is_noticed() {
        const LIMIT: Duration = Duration::from_millis(40);
        async fn waited_too_long(stall: &mut Stall) -> bool {
            std::future::poll_fn(|cx| Poll::Ready(stall.poll(cx, LIMIT).is_ready())).await
        }
        let mut stall = Stall::default();
        assert!(!waited_too_long(&mut stall).await);
        tokio::time::sleep(LIMIT * 2).await;
        assert!(waited_too_long(&mut stall).await);
        // A byte that gets through starts the clock over.
        stall.clear();
        assert!(!waited_too_long(&mut stall).await);
    }

    #[test]
    fn record_names_scp_will_accept() {
        assert_eq!(record_name("/srv/a b.txt"), "a b.txt");
        assert_eq!(record_name("/srv/中文.txt"), "中文.txt");
        assert_eq!(record_name("/srv/tab\there"), "file");
        assert_eq!(record_name("/"), "file");
        assert_eq!(record_name("/srv/.."), "file");
    }

    /// The real thing: /bin/sh and scp on this machine in place of a
    /// server. Skipped where scp is not installed.
    #[tokio::test]
    async fn files_go_through_the_local_scp_and_back() {
        if !have_scp() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("linuxscp-wire-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("it's a file.bin");
        let path = path.to_str().unwrap();
        let pool = Pool::local(2);
        let shell_id = || async {
            let mut shell = pool.acquire().await.unwrap();
            shell.run("echo $$").await.unwrap().text
        };
        let first_shell = shell_id().await;

        // Every byte value, and enough of them to need many reads.
        let payload: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
        let mut up = File::upload(pool.acquire().await.unwrap(), path, payload.len() as u64)
            .await
            .unwrap();
        up.write_all(&payload).await.unwrap();
        up.finish().await.unwrap();
        assert!(std::fs::read(path).unwrap() == payload);

        let mut down = File::download(pool.acquire().await.unwrap(), path)
            .await
            .unwrap();
        let mut back = Vec::new();
        down.read_to_end(&mut back).await.unwrap();
        down.finish().await.unwrap();
        assert!(back == payload);

        // A shorter file over a longer one leaves nothing of the longer.
        let mut up = File::upload(pool.acquire().await.unwrap(), path, 5)
            .await
            .unwrap();
        up.write_all(b"short").await.unwrap();
        up.finish().await.unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"short");

        // An empty file in both directions.
        let empty = dir.join("empty");
        let empty = empty.to_str().unwrap();
        let mut up = File::upload(pool.acquire().await.unwrap(), empty, 0)
            .await
            .unwrap();
        up.finish().await.unwrap();
        let mut down = File::download(pool.acquire().await.unwrap(), empty)
            .await
            .unwrap();
        let mut back = Vec::new();
        down.read_to_end(&mut back).await.unwrap();
        down.finish().await.unwrap();
        assert!(back.is_empty());

        // All of that went through one shell, handed back every time.
        assert_eq!(shell_id().await, first_shell);

        // What scp refuses comes back as its own words.
        let missing = dir.join("no such dir/f");
        let err = File::upload(pool.acquire().await.unwrap(), missing.to_str().unwrap(), 1)
            .await
            .err()
            .expect("there is no such directory");
        assert!(err.to_string().contains("No such file"), "{err}");
        let err = File::download(pool.acquire().await.unwrap(), missing.to_str().unwrap())
            .await
            .err()
            .expect("there is no such file");
        assert!(err.to_string().contains("No such file"), "{err}");
        let err = File::upload(pool.acquire().await.unwrap(), dir.to_str().unwrap(), 1)
            .await
            .err()
            .expect("the target is a directory");
        assert!(err.to_string().contains("is a directory"), "{err}");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A source that is not the size it was announced with fails the file
    /// rather than leaving scp with too little or the server with too much.
    #[tokio::test]
    async fn a_file_that_changes_size_is_not_passed_off_as_copied() {
        if !have_scp() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("linuxscp-wire-size-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f");
        let path = path.to_str().unwrap();
        let pool = Pool::local(2);

        let mut grew = File::upload(pool.acquire().await.unwrap(), path, 3)
            .await
            .unwrap();
        let err = grew.write_all(b"four").await.unwrap_err();
        assert!(err.to_string().contains("changed size"), "{err}");
        grew.close().await;

        let mut shrank = File::upload(pool.acquire().await.unwrap(), path, 3)
            .await
            .unwrap();
        shrank.write_all(b"ab").await.unwrap();
        let err = shrank.finish().await.unwrap_err();
        assert!(err.to_string().contains("changed size"), "{err}");

        // Neither shell was left in a state to trust, and the pool knows.
        let mut shell = pool.acquire().await.unwrap();
        assert_eq!(shell.run("true").await.unwrap().status, 0);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
