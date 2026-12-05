//! The login an SCP session shares between its remote shells.
//!
//! OpenSSH can carry many sessions over one authenticated connection: a
//! master process logs in and listens on a control socket, and every `ssh`
//! that is pointed at the socket opens its session there instead of
//! connecting again. So the user logs in once, through the usual askpass
//! prompts, however many shells the session goes on to use.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Once;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Context;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use super::askpass::{self, AskpassServer};
use super::connect::{HANDSHAKE_TIMEOUT_SECS, StderrTail, base_ssh_args, describe_exit};
use super::lifeline::Lifeline;
use crate::tr;
use crate::types::{ConnectSpec, Event, SessionId};

/// How often to look for the control socket while ssh is logging in.
const POLL: Duration = Duration::from_millis(25);

/// The ssh process that holds the connection, from the moment it has
/// logged in. Dropping it ends the connection; [`Master::watch`] hands it
/// to a task that keeps it for the life of the session instead.
pub(crate) struct Master {
    /// Ends ssh if this process goes away without doing so. Ahead of
    /// `child`, to be dropped before it.
    lifeline: Lifeline,
    child: Child,
    stderr: StderrTail,
    /// Kept as long as the connection: ssh may prompt again later (a rekey
    /// through a ProxyJump chain, for one).
    askpass: AskpassServer,
    socket: SocketFile,
}

impl Master {
    /// Log in to `spec`'s host and start listening for sessions. Returns
    /// once ssh has authenticated, or with what kept it from doing so.
    pub(crate) async fn start(
        spec: &ConnectSpec,
        events: &async_channel::Sender<Event>,
    ) -> anyhow::Result<Self> {
        let askpass = AskpassServer::spawn(events.clone(), spec.secret.clone())?;
        let aborted = askpass.aborted();
        let socket = SocketFile::new()?;

        let mut cmd = Command::new("ssh");
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in askpass.ssh_env()? {
            cmd.env(key, value);
        }
        // -N: no session of its own. ControlPersist would have ssh leave
        // the connection to a background process this one cannot watch.
        cmd.args(["-M", "-N", "-o", "ControlPersist=no", "-S"])
            .arg(control_path(&socket.0))
            .args(base_ssh_args(spec))
            .arg(&spec.host);

        let mut child = cmd
            .spawn()
            .context(tr!("spawning ssh (is OpenSSH installed?)"))?;
        let lifeline = Lifeline::tie(&child)?;
        let mut stderr = StderrTail::spawn(child.stderr.take().expect("piped stderr"));

        // ssh creates the socket once it has authenticated, which takes as
        // long as the user needs for the prompts. As with the SFTP
        // handshake, what ends a doomed attempt early is ssh exiting or a
        // prompt being cancelled; the timeout is only a backstop.
        let listening = async {
            while !socket.0.exists() {
                tokio::time::sleep(POLL).await;
            }
        };
        // Where ssh is ended here, or has ended, the lifeline goes first:
        // see its `Drop`.
        tokio::select! {
            _ = listening => {}
            status = child.wait() => {
                drop(lifeline);
                let detail = stderr.settled().await;
                if aborted.is_cancelled() {
                    anyhow::bail!(tr!("connection cancelled"));
                }
                if detail.is_empty() {
                    anyhow::bail!(tr!(
                        "ssh exited before the connection was ready ({})",
                        describe_exit(status)
                    ));
                }
                anyhow::bail!(detail);
            }
            _ = aborted.cancelled() => {
                drop(lifeline);
                let _ = child.kill().await;
                anyhow::bail!(tr!("connection cancelled"));
            }
            _ = tokio::time::sleep(Duration::from_secs(HANDSHAKE_TIMEOUT_SECS)) => {
                drop(lifeline);
                let _ = child.kill().await;
                anyhow::bail!(tr!(
                    "{} did not finish logging in within {} seconds",
                    spec.host,
                    HANDSHAKE_TIMEOUT_SECS
                ));
            }
        }

        Ok(Self {
            child,
            lifeline,
            stderr,
            askpass,
            socket,
        })
    }

    /// The control socket, for [`client_args`].
    pub(crate) fn socket(&self) -> &Path {
        &self.socket.0
    }

    /// What ssh had to say, if it has exited.
    pub(crate) async fn last_words(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(_)) => Some(self.stderr.settled().await).filter(|words| !words.is_empty()),
            _ => None,
        }
    }

    /// Keep the connection for the life of the session: until `cancel`
    /// fires, which ends it, or until ssh exits by itself, which is
    /// reported as the session closing and fires `cancel` in turn.
    pub(crate) fn watch(
        self,
        id: SessionId,
        events: async_channel::Sender<Event>,
        cancel: CancellationToken,
    ) {
        let Self {
            mut child,
            lifeline,
            mut stderr,
            askpass,
            socket,
        } = self;
        tokio::spawn(async move {
            tokio::select! {
                status = child.wait() => {
                    // ssh is gone, and its process id free for another.
                    drop(lifeline);
                    if !cancel.is_cancelled() {
                        let detail = stderr.settled().await;
                        let reason = if detail.is_empty() {
                            tr!("ssh exited ({})", describe_exit(status))
                        } else {
                            detail
                        };
                        let _ = events.send(Event::SessionClosed { id, reason }).await;
                        cancel.cancel();
                    }
                }
                _ = cancel.cancelled() => {
                    drop(lifeline);
                    let _ = child.kill().await;
                }
            }
            drop(socket);
            drop(askpass);
        });
    }
}

/// Arguments that make an `ssh` open its session on the connection behind
/// `socket` rather than on one of its own.
pub(crate) fn client_args(socket: &Path) -> Vec<String> {
    [
        "-S",
        &control_path(socket),
        // The user's config may say otherwise, but a client of this
        // connection never becomes a master in its turn.
        "-o",
        "ControlMaster=no",
        // With the socket gone, ssh would quietly log in again by itself,
        // as whoever its keys make it and with prompts nobody sees. A
        // proxy command that fails leaves it no way to connect at all.
        "-o",
        "ProxyCommand=false",
        // Forwardings in the user's config were set up by the master.
        "-o",
        "ClearAllForwardings=yes",
        // A command the config has ssh run on this host is for the user's
        // own sessions. Next to the one a shell is started with, ssh
        // would refuse to run either.
        "-o",
        "RemoteCommand=none",
    ]
    .map(String::from)
    .to_vec()
}

/// `socket` as a ControlPath, where ssh expands `%` sequences.
fn control_path(socket: &Path) -> String {
    socket.to_string_lossy().replace('%', "%%")
}

/// The control socket's path. ssh creates the file and removes it again
/// when it exits by itself, but not when it is killed, so dropping this
/// removes it.
struct SocketFile(PathBuf);

impl SocketFile {
    fn new() -> anyhow::Result<Self> {
        let dir = askpass::socket_dir();
        std::fs::create_dir_all(&dir).context(tr!("creating the control socket directory"))?;
        // Whoever can replace the socket can pose as the server to every
        // shell of the session. In the user's runtime directory that is
        // nobody else; in the shared temp dir it would be whoever made
        // this directory first, and then tightening it fails.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| tr!("making {} private", dir.display()))?;

        static CLEANUP: Once = Once::new();
        CLEANUP.call_once(|| askpass::cleanup_stale_sockets(&dir));

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("mux-{}-{n}.sock", std::process::id()));
        // A file a crashed process left under this name (same pid, later)
        // would make ssh carry on without a control socket.
        let _ = std::fs::remove_file(&path);
        Ok(Self(path))
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_path_escapes_percent_signs() {
        assert_eq!(
            control_path(Path::new("/run/user/1000/50%/mux-1-0.sock")),
            "/run/user/1000/50%%/mux-1-0.sock"
        );
        let args = client_args(Path::new("/run/x.sock"));
        assert_eq!(&args[..2], ["-S", "/run/x.sock"]);
        assert!(args.contains(&"ControlMaster=no".to_string()));
    }
}
