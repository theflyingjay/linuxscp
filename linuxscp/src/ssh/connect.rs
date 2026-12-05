//! Spawning the system OpenSSH binary and turning it into an SFTP session.
//!
//! Plain connections use the sftp subsystem (`ssh -s host sftp`). Elevated
//! connections (sudo / su -) force a remote pty, drive the password prompt,
//! switch the pty to raw mode and exec sftp-server over it — the same trick
//! WinSCP uses, so root file management works without touching sshd config.
//!
//! SCP sessions are set up in [`crate::remote::scp`]. They share what any
//! ssh process needs from here: its arguments, its last words on stderr,
//! and getting a remote bootstrap past sudo or su.

use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::Context;
use russh_sftp::client::SftpSession;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::askpass::AskpassServer;
use super::lifeline::Lifeline;
use crate::remote::Remote;
use crate::remote::sftp::SftpRemote;
use crate::tr;
use crate::types::{
    AuthMethod, ConnectSpec, Elevation, Event, PromptKind, PromptRequest, Protocol, SessionId,
};

/// A PuTTY `.ppk` handed to `ssh -i` fails with "invalid format" and then
/// falls through to a password prompt, which reads as a wrong password.
/// Catch it up front and say what to do instead.
fn reject_ppk_identity(spec: &ConnectSpec) -> anyhow::Result<()> {
    if spec.auth != AuthMethod::Key {
        return Ok(());
    }
    let Some(path) = spec.identity_file.as_deref().filter(|p| !p.is_empty()) else {
        return Ok(());
    };
    if super::ppk::is_ppk_file(std::path::Path::new(path)) {
        anyhow::bail!(tr!(
            "{} is a PuTTY private key (.ppk), which OpenSSH cannot read. \
             Open the site in the Site Manager and choose Convert… next to the key \
             file to turn it into an OpenSSH key.",
            path
        ));
    }
    Ok(())
}

/// Well-known sftp-server locations across distros, tried in order.
const SFTP_SERVER_CANDIDATES: &str = "/usr/lib/openssh/sftp-server \
     /usr/libexec/openssh/sftp-server /usr/lib/ssh/sftp-server \
     /usr/libexec/sftp-server /usr/lib/sftp-server";

const READY: &[u8] = b"LSCP_READY\n";
const NOSERVER: &[u8] = b"LSCP_NOSERVER";
const PASS_PROMPT: &[u8] = b"LSCP_PASS:";
const SU_PROMPT: &[u8] = b"Password:";

/// Budget for the SFTP handshake. It cannot complete until ssh has
/// authenticated, and an interactive login — a password typed by hand, a
/// Duo push, a one-time code — takes as long as the user needs, so this is
/// only a backstop: ssh exiting (bad credentials, the server's
/// LoginGraceTime, connection refused) or the user cancelling a prompt ends
/// a doomed attempt right away.
pub(crate) const HANDSHAKE_TIMEOUT_SECS: u64 = 300;
/// Per-request timeout once the session is up, counted from when a request
/// is handed to ssh. Writes of file data are the exception: see
/// [`TRANSFER_TIMEOUT_SECS`].
pub(crate) const REQUEST_TIMEOUT_SECS: u64 = 30;
/// How long a write of file data may wait to be acknowledged. A transfer
/// keeps several writes in flight and the server answers them in order, so
/// each one waits for everything ahead of it to cross the link. On a slow
/// uplink that takes minutes and is no sign of trouble; this is a backstop
/// for a server that has stopped answering altogether.
pub(crate) const TRANSFER_TIMEOUT_SECS: u64 = 60 * 60;
/// How long to wait for ssh's last words on stderr after it exits.
const STDERR_SETTLE: Duration = Duration::from_millis(500);
/// Write requests a remote file keeps in flight. With OpenSSH's 255 KiB
/// write limit that is an upload window of up to 2 MiB per file. Closing
/// such a file sizes its retries from this (see
/// `remote::sftp::File::close`).
pub(crate) const MAX_CONCURRENT_WRITES: usize = 8;

/// SFTP client settings for a new session. How much a transfer keeps in
/// flight is set here explicitly: russh-sftp's own defaults for it differ
/// from release to release.
pub(crate) fn sftp_config() -> russh_sftp::client::Config {
    let defaults = russh_sftp::client::Config::default();
    russh_sftp::client::Config {
        // Covers the handshake only; `connect` lowers it once the session
        // is up.
        request_timeout_secs: HANDSHAKE_TIMEOUT_SECS,
        max_concurrent_writes: MAX_CONCURRENT_WRITES,
        // A whole packet, so the size of each write is decided by the limit
        // the server advertises rather than capped below it.
        max_write_packet_len: defaults.max_packet_len,
        // No read-ahead: one read request at a time.
        max_concurrent_reads: 1,
        ..defaults
    }
}

pub struct Connection {
    /// The server's files, over the protocol the spec asked for.
    pub remote: Arc<Remote>,
    pub initial_dir: String,
    /// Cancelling kills the ssh process and tears the session down.
    pub cancel: CancellationToken,
}

pub async fn connect(
    id: SessionId,
    spec: ConnectSpec,
    events: async_channel::Sender<Event>,
) -> anyhow::Result<Connection> {
    reject_ppk_identity(&spec)?;
    match spec.protocol {
        Protocol::Sftp => connect_sftp(id, spec, events).await,
        Protocol::Scp => crate::remote::scp::connect(id, spec, events).await,
    }
}

async fn connect_sftp(
    id: SessionId,
    spec: ConnectSpec,
    events: async_channel::Sender<Event>,
) -> anyhow::Result<Connection> {
    let askpass = AskpassServer::spawn(events.clone(), spec.secret.clone())?;
    let aborted = askpass.aborted();

    let mut cmd = Command::new("ssh");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in askpass.ssh_env()? {
        cmd.env(key, value);
    }
    cmd.args(base_ssh_args(&spec));

    match spec.elevation {
        Elevation::None => {
            cmd.arg("-s").arg(&spec.host).arg("sftp");
        }
        Elevation::Sudo | Elevation::Su => {
            // With a pty, ssh watches what it sends for its escape
            // character at the start of a line: `~.` disconnects and `~~`
            // sends a single tilde. The SFTP stream is binary and can
            // contain either, so escapes are switched off.
            cmd.args(["-tt", "-e", "none"])
                .arg(&spec.host)
                .arg("--")
                .arg(bootstrap_script(
                    spec.elevation,
                    spec.sftp_server_path.as_deref(),
                ));
        }
    }

    let mut child = cmd
        .spawn()
        .context(tr!("spawning ssh (is OpenSSH installed?)"))?;
    // An ssh with a pty stays when its input closes, and the sftp-server
    // it runs as root with it. Should this program go away with the
    // session open, the lifeline ends ssh in its place. Wherever ssh is
    // ended here, or has ended, the lifeline goes first: see its `Drop`.
    let lifeline = match spec.elevation {
        Elevation::None => None,
        Elevation::Sudo | Elevation::Su => Some(Lifeline::tie(&child)?),
    };
    let stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = StderrTail::spawn(child.stderr.take().expect("piped stderr"));

    // For elevated sessions, drive the password prompt until the remote
    // bootstrap reports the pty is raw and sftp-server is about to start.
    let mut stdin = stdin;
    let mut leftover = Vec::new();
    if spec.elevation != Elevation::None {
        let driven = await_ready(
            &spec,
            None,
            &mut stdout,
            &mut stdin,
            &mut child,
            &events,
            &aborted,
        )
        .await;
        match driven {
            Ok(ready) => leftover = ready.leftover,
            Err(err) => {
                drop(lifeline);
                let _ = child.kill().await;
                let detail = stderr.settled().await;
                if detail.is_empty() {
                    return Err(err);
                }
                return Err(err.context(detail));
            }
        }
    }

    let stream = SshStream {
        stdout,
        stdin,
        prefix: leftover,
    };

    // The handshake's INIT sits in ssh's stdin pipe until authentication is
    // done, so rather than trusting a timer, race it against the ways an
    // attempt ends early: ssh exiting, or the user cancelling a prompt.
    let sftp = tokio::select! {
        result = SftpSession::new_with_config(stream, sftp_config()) => match result {
            Ok(sftp) => Arc::new(sftp),
            Err(err) => {
                drop(lifeline);
                let _ = child.kill().await;
                let detail = stderr.settled().await;
                let base = handshake_error(err, &spec.host);
                return Err(if detail.is_empty() {
                    base
                } else {
                    base.context(detail)
                });
            }
        },
        status = child.wait() => {
            drop(lifeline);
            // ssh gave up before sftp-server ever answered: wrong password,
            // LoginGraceTime, unreachable host. Its stderr says which.
            let detail = stderr.settled().await;
            if aborted.is_cancelled() {
                anyhow::bail!(tr!("connection cancelled"));
            }
            if detail.is_empty() {
                anyhow::bail!(
                    tr!(
                        "ssh exited before the SFTP session started ({})",
                        describe_exit(status)
                    )
                );
            }
            anyhow::bail!(detail);
        }
        _ = aborted.cancelled() => {
            drop(lifeline);
            let _ = child.kill().await;
            anyhow::bail!(tr!("connection cancelled"));
        }
    };
    sftp.set_timeout(REQUEST_TIMEOUT_SECS);

    let initial_dir = match &spec.remote_dir {
        Some(dir) => sftp
            .canonicalize(dir.clone())
            .await
            .unwrap_or_else(|_| dir.clone()),
        None => sftp
            .canonicalize(".")
            .await
            .context(tr!("resolving remote home directory"))?,
    };

    // Watch the child: report unexpected death, kill on cancel.
    let cancel = CancellationToken::new();
    {
        let cancel = cancel.clone();
        let events = events.clone();
        let sftp = sftp.clone();
        tokio::spawn(async move {
            tokio::select! {
                status = child.wait() => {
                    drop(lifeline);
                    if !cancel.is_cancelled() {
                        let detail = stderr.settled().await;
                        let reason = if detail.is_empty() {
                            tr!("ssh exited ({})", describe_exit(status))
                        } else {
                            detail
                        };
                        let _ = events.send(Event::SessionClosed { id, reason }).await;
                    }
                }
                _ = cancel.cancelled() => {
                    drop(lifeline);
                    let _ = sftp.close().await;
                    let _ = child.kill().await;
                }
            }
            // Keep the askpass server alive as long as the session:
            // ssh may re-prompt (e.g. rekey with ProxyJump chains).
            drop(askpass);
        });
    }

    Ok(Connection {
        remote: Arc::new(Remote::Sftp(SftpRemote::new(sftp))),
        initial_dir,
        cancel,
    })
}

/// The ssh arguments that make a connection reach the same account the same
/// way, whatever the session is for: port, login name, auth settings, then
/// the `LINUXSCP_SSH_ARGS` debug hook and the spec's own extra arguments.
/// Everything up to (but not including) the destination host, so callers
/// append `host` and whatever command or subsystem they need.
pub fn base_ssh_args(spec: &ConnectSpec) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if let Some(port) = spec.port {
        args.push("-p".into());
        args.push(port.to_string());
    }
    if let Some(user) = spec.user.as_deref().filter(|u| !u.is_empty()) {
        args.push("-l".into());
        args.push(user.into());
    }
    match spec.auth {
        AuthMethod::Agent => {}
        AuthMethod::Password => {
            // Force an interactive login so ssh actually prompts (routed to
            // our askpass) rather than silently using a key. keyboard-
            // interactive goes first, as in OpenSSH's own default order: it
            // is what PAM stacks such as Duo require, and those servers
            // reject plain password auth outright, so trying it first only
            // burned the saved password and produced "Permission denied,
            // please try again". A server offering only password auth is
            // unaffected, since ssh skips methods it doesn't advertise.
            for opt in [
                "PreferredAuthentications=keyboard-interactive,password",
                "PubkeyAuthentication=no",
                "NumberOfPasswordPrompts=3",
            ] {
                args.push("-o".into());
                args.push(opt.into());
            }
        }
        AuthMethod::Key => {
            if let Some(path) = spec.identity_file.as_deref().filter(|p| !p.is_empty()) {
                // IdentitiesOnly stops the agent from offering other keys
                // first, so the chosen PEM is actually the one tried.
                args.push("-i".into());
                args.push(path.into());
                args.push("-o".into());
                args.push("IdentitiesOnly=yes".into());
            }
        }
    }
    // Debug/power-user hook: extra ssh arguments for every connection.
    if let Some(extra) = std::env::var("LINUXSCP_SSH_ARGS")
        .ok()
        .and_then(|extra| shell_words::split(&extra).ok())
    {
        args.extend(extra);
    }
    args.extend(spec.extra_ssh_args.iter().cloned());
    args
}

/// Remote bootstrap for elevated sessions. Runs under `ssh -tt`, so it owns
/// a pty. It locates sftp-server, then elevates; the elevated shell flips
/// the pty to raw mode (making it 8-bit clean), prints a sentinel and execs
/// sftp-server, at which point the pty carries the binary SFTP protocol.
fn bootstrap_script(elevation: Elevation, server_override: Option<&str>) -> String {
    let find_server = match server_override {
        Some(path) => format!("P={}", shell_quote(path)),
        None => format!(
            "P=; for c in {SFTP_SERVER_CANDIDATES}; do [ -x \"$c\" ] && P=\"$c\" && break; done; \
             [ -n \"$P\" ] || P=$(command -v sftp-server) || {{ echo LSCP_NOSERVER; exit 127; }}"
        ),
    };
    // The elevated command is double-quoted so `$P` is expanded by the
    // unprivileged outer shell before sudo/su ever runs; the escaped inner
    // quotes keep paths with spaces intact for the root shell.
    const INNER: &str = r#""stty raw -echo; printf 'LSCP_READY\n'; exec \"$P\"""#;
    format!("{find_server}; {}", elevated_command(elevation, INNER))
}

/// The command that becomes root and has a shell there run `script`, which
/// has to be a single word of shell syntax. The prompts it can raise are
/// the ones [`await_ready`] answers.
pub(crate) fn elevated_command(elevation: Elevation, script: &str) -> String {
    match elevation {
        Elevation::Sudo => format!("exec sudo -p LSCP_PASS: sh -c {script}"),
        // LC_ALL=C pins su's password prompt to English so we can detect it.
        Elevation::Su => format!("LC_ALL=C exec su -s /bin/sh -c {script} - root"),
        Elevation::None => unreachable!(),
    }
}

/// Single-quote `s` for a POSIX shell (also understood by csh and fish, which
/// matters where the remote login shell is not POSIX).
pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Turn a failed handshake into something a user can act on.
fn handshake_error(err: russh_sftp::client::error::Error, host: &str) -> anyhow::Error {
    match err {
        russh_sftp::client::error::Error::Timeout => anyhow::anyhow!(tr!(
            "no response from the SFTP server on {} after {} seconds",
            host,
            HANDSHAKE_TIMEOUT_SECS
        )),
        err => anyhow::Error::new(err).context(tr!("establishing SFTP session")),
    }
}

pub(crate) fn describe_exit(status: std::io::Result<ExitStatus>) -> String {
    match status {
        Ok(status) => status.to_string(),
        Err(err) => tr!("wait failed: {}", err),
    }
}

/// ssh's stderr, collected in the background. It is the only place messages
/// like "Permission denied (publickey)" show up, so it is what the user gets
/// to see when an attempt fails.
pub(crate) struct StderrTail {
    buf: Arc<Mutex<Vec<u8>>>,
    reader: Option<tokio::task::JoinHandle<()>>,
}

impl StderrTail {
    pub(crate) fn spawn(mut stderr: ChildStderr) -> Self {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let reader = {
            let buf = buf.clone();
            tokio::spawn(async move {
                let mut chunk = [0u8; 4096];
                loop {
                    match stderr.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut buf = buf.lock().unwrap();
                            buf.extend_from_slice(&chunk[..n]);
                            let excess = buf.len().saturating_sub(16 * 1024);
                            if excess > 0 {
                                buf.drain(..excess);
                            }
                        }
                    }
                }
            })
        };
        Self {
            buf,
            reader: Some(reader),
        }
    }

    /// The last few meaningful lines, for once ssh has exited (or been
    /// killed). Waits briefly for the reader to drain what ssh wrote on its
    /// way out, so a final "Permission denied" isn't lost to the race
    /// between the exit status arriving and the pipe becoming readable.
    pub(crate) async fn settled(&mut self) -> String {
        if let Some(reader) = self.reader.take() {
            let _ = tokio::time::timeout(STDERR_SETTLE, reader).await;
        }
        let buf = self.buf.lock().unwrap();
        let text = String::from_utf8_lossy(&buf);
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| {
                // ssh's own remarks on how a session was set up or wound
                // down, which say nothing about why.
                !l.trim().is_empty()
                    && !l.contains("Pseudo-terminal")
                    && !l.starts_with("Shared connection to ")
            })
            .collect();
        let skip = lines.len().saturating_sub(4);
        lines[skip..].join("\n")
    }
}

/// What [`await_ready`] found on the way to the READY sentinel.
pub(crate) struct Ready {
    /// Bytes read past the sentinel: the start of whatever the remote side
    /// sends once it is ready (SFTP data, or a shell's first reply).
    pub leftover: Vec<u8>,
    /// The password that got sudo or su to let the bootstrap through, when
    /// they asked for one.
    pub password: Option<Zeroizing<String>>,
}

/// ssh went away before the remote bootstrap was ready, without a prompt
/// having been turned down: the server never ran it, or it failed there.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct EndedEarly {
    message: String,
    /// sudo or su had been given a password by then, so it is they who
    /// ended it, and the password may be what they did not like.
    pub answered: bool,
}

impl EndedEarly {
    /// The remote side never got as far as asking for anything.
    fn unasked(message: String) -> Self {
        Self {
            message,
            answered: false,
        }
    }

    /// `what` happened, after sudo or su had printed `output`. Its last
    /// line is often the reason ("su: Authentication failure"), and on a
    /// pty it reaches no other place where it could be shown. `sent` is
    /// the password they were last given, if any: should the terminal have
    /// echoed it, the line it is on is not passed on.
    fn after(output: &[u8], sent: Option<&str>, what: String) -> Self {
        let output = String::from_utf8_lossy(output);
        let echoes = |line: &str| sent.is_some_and(|sent| !sent.is_empty() && line.contains(sent));
        let last = output
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .filter(|line| !echoes(line));
        Self {
            message: match last {
                Some(last) => format!("{what}: {last}"),
                None => what,
            },
            answered: sent.is_some(),
        }
    }
}

/// Scan bootstrap output until the READY sentinel. For an elevated session
/// that means answering the password prompts of sudo or su on the way: the
/// first with `cached` when there is one, any other through the UI.
/// `aborted` is the askpass server's signal that the user cancelled ssh's
/// own login prompt, which ends the attempt here too.
pub(crate) async fn await_ready(
    spec: &ConnectSpec,
    mut cached: Option<Zeroizing<String>>,
    stdout: &mut ChildStdout,
    stdin: &mut ChildStdin,
    child: &mut Child,
    events: &async_channel::Sender<Event>,
    aborted: &CancellationToken,
) -> anyhow::Result<Ready> {
    let elevated = spec.elevation != Elevation::None;
    let mut buf: Vec<u8> = Vec::new();
    let mut asked = 0u32;
    let mut password = None;
    // sudo and su wait for someone to type a password. A plain shell has
    // only the server to wait for, as any request has.
    let patience = if elevated { 120 } else { REQUEST_TIMEOUT_SECS };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(patience);

    loop {
        if let Some(pos) = find(&buf, READY) {
            return Ok(Ready {
                leftover: buf.split_off(pos + READY.len()),
                password,
            });
        }
        if find(&buf, NOSERVER).is_some() {
            anyhow::bail!(
                "sftp-server binary not found on the remote host; \
                 set an explicit path in the connection settings"
            );
        }
        let wants_password =
            elevated && (find(&buf, PASS_PROMPT).is_some() || ends_with_prompt(&buf, SU_PROMPT));
        if wants_password {
            asked += 1;
            if asked > 3 {
                anyhow::bail!(tr!("authentication failed (too many attempts)"));
            }
            let answer = match cached.take() {
                Some(answer) => answer,
                None => {
                    let title = match spec.elevation {
                        Elevation::Sudo => tr!("sudo password on {}", spec.host),
                        _ => tr!("root password on {}", spec.host),
                    };
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    events
                        .send(Event::Prompt(PromptRequest {
                            prompt: title,
                            kind: PromptKind::Secret,
                            reply: tx,
                        }))
                        .await
                        .ok()
                        .context(tr!("UI closed"))?;
                    let Some(answer) = rx.await.unwrap_or(None) else {
                        anyhow::bail!(tr!("connection cancelled"));
                    };
                    Zeroizing::new(answer)
                }
            };
            stdin.write_all(answer.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await?;
            // Asked again, this one was wrong and the next answer replaces
            // it; otherwise it is the one that worked.
            password = Some(answer);
            buf.clear();
        }

        let mut chunk = [0u8; 4096];
        let n = tokio::select! {
            n = stdout.read(&mut chunk) => n.context(tr!("reading ssh output"))?,
            _ = tokio::time::sleep_until(deadline) => {
                if elevated {
                    anyhow::bail!(tr!("timed out waiting for elevation on {}", spec.host))
                }
                anyhow::bail!(tr!("timed out waiting for a shell on {}", spec.host))
            }
            status = child.wait() => {
                if aborted.is_cancelled() {
                    anyhow::bail!(tr!("connection cancelled"));
                }
                let status = describe_exit(status);
                return Err(if elevated {
                    let what = tr!("ssh exited during elevation ({})", status);
                    EndedEarly::after(&buf, password.as_deref().map(String::as_str), what)
                } else {
                    EndedEarly::unasked(tr!("the remote shell did not start ({})", status))
                }
                .into());
            }
            _ = aborted.cancelled() => {
                anyhow::bail!(tr!("connection cancelled"));
            }
        };
        if n == 0 {
            return Err(if elevated {
                let what = tr!("connection closed during elevation");
                EndedEarly::after(&buf, password.as_deref().map(String::as_str), what)
            } else {
                EndedEarly::unasked(tr!("the remote shell closed before it was ready"))
            }
            .into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 64 * 1024 {
            anyhow::bail!(tr!("unexpected output from remote bootstrap"));
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// True when the buffer ends with `needle` optionally followed by spaces —
/// how `su` renders "Password: " while waiting for input.
fn ends_with_prompt(buf: &[u8], needle: &[u8]) -> bool {
    let trimmed = buf
        .iter()
        .rposition(|&b| b != b' ' && b != b'\r' && b != b'\n')
        .map(|i| &buf[..=i])
        .unwrap_or(&[]);
    trimmed.ends_with(needle)
}

/// stdout/stdin of the ssh child glued into one duplex stream, with an
/// optional prefix of bytes that were read during elevation but belong to
/// the SFTP protocol.
struct SshStream {
    stdout: ChildStdout,
    stdin: ChildStdin,
    prefix: Vec<u8>,
}

impl AsyncRead for SshStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if !self.prefix.is_empty() {
            let n = self.prefix.len().min(buf.remaining());
            let rest = self.prefix.split_off(n);
            buf.put_slice(&self.prefix);
            self.prefix = rest;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for SshStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentinel_scanning() {
        assert_eq!(find(b"xxLSCP_READY\nyy", READY), Some(2));
        assert!(ends_with_prompt(b"\r\nPassword: ", SU_PROMPT));
        assert!(!ends_with_prompt(b"Password: ok\n", SU_PROMPT));
    }

    /// What sudo or su printed last goes into the error, since nothing
    /// else would show it; a password the terminal echoed does not.
    #[test]
    fn an_early_end_quotes_the_reason_but_never_the_password() {
        let after = |output: &[u8], sent| {
            EndedEarly::after(output, sent, "connection closed during elevation".into())
        };
        let said = |output: &[u8], sent| after(output, sent).to_string();
        // Whether a password had been given is kept: it tells a server
        // that would not start anything from sudo or su saying no.
        assert!(after(b"", Some("hunter2")).answered);
        assert!(!after(b"", None).answered);
        assert!(!EndedEarly::unasked("the remote shell did not start".into()).answered);
        assert_eq!(
            said(b"\r\nsu: Authentication failure\r\n\r\n", Some("hunter2")),
            "connection closed during elevation: su: Authentication failure"
        );
        assert_eq!(said(b"", None), "connection closed during elevation");
        assert_eq!(
            said(b"\r\n \r\n", None),
            "connection closed during elevation"
        );
        assert_eq!(
            said(b"Password: \r\nhunter2\r\n", Some("hunter2")),
            "connection closed during elevation"
        );
        // An empty answer is in every line and hides none of them.
        assert_eq!(
            said(b"su: Authentication failure\r\n", Some("")),
            "connection closed during elevation: su: Authentication failure"
        );
    }

    #[test]
    fn bootstrap_scripts_are_single_line() {
        for elevation in [Elevation::Sudo, Elevation::Su] {
            let script = bootstrap_script(elevation, None);
            assert!(!script.contains('\n'), "{script}");
            assert!(script.contains("LSCP_READY"));
        }
        let with_path = bootstrap_script(Elevation::Sudo, Some("/opt/sftp server"));
        assert!(with_path.contains("'/opt/sftp server'"));
    }

    /// Password logins must try keyboard-interactive before password: PAM
    /// stacks such as Duo only work through the former, and a server that
    /// offers only password auth is unaffected by the order.
    #[test]
    fn password_auth_prefers_keyboard_interactive() {
        let mut spec = ConnectSpec::new("example.edu");
        spec.auth = AuthMethod::Password;
        let args = base_ssh_args(&spec);
        assert!(
            args.contains(&"PreferredAuthentications=keyboard-interactive,password".to_string()),
            "{args:?}"
        );
        assert!(
            args.contains(&"PubkeyAuthentication=no".to_string()),
            "{args:?}"
        );
    }

    /// The exact-sequence tests assume the debug hook is not set in the
    /// environment running them.
    fn debug_hook_is_unset() -> bool {
        std::env::var_os("LINUXSCP_SSH_ARGS").is_none()
    }

    /// Everything that selects the account and the route comes first, the
    /// spec's extra arguments last, and the host is left to the caller.
    #[test]
    fn base_args_cover_port_user_key_and_extras() {
        if !debug_hook_is_unset() {
            return;
        }
        let mut spec = ConnectSpec::new("example.edu");
        spec.port = Some(2222);
        spec.user = Some("alice".into());
        spec.auth = AuthMethod::Key;
        spec.identity_file = Some("/home/alice/.ssh/cluster.pem".into());
        spec.extra_ssh_args = vec!["-J".into(), "bastion".into()];
        let args = base_ssh_args(&spec);
        let expected: Vec<String> = [
            "-p",
            "2222",
            "-l",
            "alice",
            "-i",
            "/home/alice/.ssh/cluster.pem",
            "-o",
            "IdentitiesOnly=yes",
            "-J",
            "bastion",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(args, expected);
        assert!(!args.iter().any(|a| a == "example.edu"));
    }

    /// Agent auth with nothing else set adds no arguments at all, so ssh's
    /// own config and defaults apply untouched.
    #[test]
    fn base_args_are_empty_for_plain_agent_auth() {
        if !debug_hook_is_unset() {
            return;
        }
        let spec = ConnectSpec::new("example.edu");
        assert!(base_ssh_args(&spec).is_empty());
        // A blank user or identity path is treated as unset.
        let mut blank = ConnectSpec::new("example.edu");
        blank.user = Some(String::new());
        blank.auth = AuthMethod::Key;
        blank.identity_file = Some(String::new());
        assert!(base_ssh_args(&blank).is_empty());
    }

    /// A PuTTY key as the identity file is refused before ssh is spawned,
    /// with a message that points at the converter; anything else (OpenSSH
    /// keys, missing files, other auth methods) is left for ssh to judge.
    #[test]
    fn ppk_identity_files_are_rejected_up_front() {
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ssh/testdata/ppk");
        let ppk = fixtures.join("ed25519-v3-aes.ppk");
        let openssh = fixtures.join("ed25519.openssh");

        let mut spec = ConnectSpec::new("example.edu");
        spec.auth = AuthMethod::Key;
        spec.identity_file = Some(ppk.to_string_lossy().into_owned());
        let message = reject_ppk_identity(&spec).unwrap_err().to_string();
        assert!(message.contains("PuTTY"), "{message}");
        assert!(message.contains("Convert"), "{message}");
        assert!(message.contains(&*ppk.to_string_lossy()), "{message}");

        spec.identity_file = Some(openssh.to_string_lossy().into_owned());
        assert!(reject_ppk_identity(&spec).is_ok());
        spec.identity_file = Some(fixtures.join("missing").to_string_lossy().into_owned());
        assert!(reject_ppk_identity(&spec).is_ok());
        spec.identity_file = Some(String::new());
        assert!(reject_ppk_identity(&spec).is_ok());

        // The same .ppk path is ignored unless key auth is selected.
        spec.identity_file = Some(ppk.to_string_lossy().into_owned());
        spec.auth = AuthMethod::Agent;
        assert!(reject_ppk_identity(&spec).is_ok());
        spec.auth = AuthMethod::Password;
        assert!(reject_ppk_identity(&spec).is_ok());
    }
}
