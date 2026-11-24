//! The remote shells of an SCP session.
//!
//! Each shell is one `ssh` session on the connection the master holds (see
//! `ssh::mux`), running a loop on the server that reads a line, evaluates it
//! and waits for the next. Nothing about that loop is interactive: there is
//! no prompt to find and no line editing to get past, and the loop reads
//! exactly one line, so whatever follows it reaches the command it started.
//! That is what lets `scp` take over a shell's input for one file and hand
//! it back afterwards.
//!
//! A shell is only ever in one of two states: idle, or part-way through
//! the reply to one command. The moment something goes wrong mid-reply (an
//! error, a timeout, the caller giving up) there is no telling what the
//! shell will send next, so it is not repaired: dropping it ends its ssh
//! process, and the [`Pool`] starts another when one is needed.

use std::future::poll_fn;
use std::io;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::process::{Child, Command};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::ssh::connect::{
    EndedEarly, REQUEST_TIMEOUT_SECS, StderrTail, await_ready, base_ssh_args, elevated_command,
    shell_quote,
};
use crate::ssh::mux;
use crate::tr;
use crate::types::{ConnectSpec, Elevation, Event};

/// Shells a session keeps at most: one for each of the transfer engine's
/// four copy workers, one for the scan that feeds them and one for the
/// panes, so browsing stays responsive while files move.
const MAX_SHELLS: usize = 6;

/// How long a shell may go without sending or taking a byte that is due,
/// before it is given up as stalled.
const STALL: Duration = Duration::from_secs(REQUEST_TIMEOUT_SECS);

/// How long after a shell was given up a refusal to start another is put
/// down to the server not having caught up (see [`State::settling`]).
const SETTLE: Duration = Duration::from_secs(2);

/// The shortest and the longest wait before asking again meanwhile.
const RETRY: (Duration, Duration) = (Duration::from_millis(25), Duration::from_millis(250));

/// Bytes read from a shell ahead of their use.
const READ_AHEAD: usize = 64 * 1024;

/// The most a reply may hold. Replies are listings and small files; this
/// only keeps a server that never stops talking from using up memory.
const MAX_REPLY: usize = 256 * 1024 * 1024;

/// The longest line of the scp protocol worth reading: a control record or
/// an error message. scp itself stops at 2048 bytes.
const MAX_LINE: usize = 8 * 1024;

/// What a shell runs on the server. The locale is pinned so that `ls`
/// prints dates one way and errors come in one language, and the time zone
/// so that those dates are UTC. It is the UTF-8 flavour of the C locale
/// for the sake of an `ls` that decides for itself which characters of a
/// name to print (BusyBox): in plain C that would be none beyond ASCII.
/// Where the server has no such locale, programs fall back to plain C.
///
/// The variables unset are ones a user's profile may export that reach
/// further than a locale does: they change what GNU `ls` prints for sizes,
/// times and names, which language messages are in, and where `cd` looks.
const LOOP: &str = r#"LC_ALL=C.UTF-8; TZ=UTC0; export LC_ALL TZ; unset LANGUAGE BLOCK_SIZE LS_BLOCK_SIZE TIME_STYLE QUOTING_STYLE CDPATH; echo LSCP_READY; while IFS= read -r l; do eval "$l"; done"#;

fn loop_script(pty: bool) -> String {
    if pty {
        // A terminal has to be told to pass every byte through and to stop
        // echoing; if it cannot be, the shell is of no use. The pipe to
        // cat keeps the terminal out of the commands' sight, so that `ls`
        // and `scp` print what they print into a pipe.
        format!("stty raw -echo || exit; {LOOP} | cat")
    } else {
        LOOP.to_owned()
    }
}

/// What the server is asked to run for a shell. The login shell that
/// parses it may be csh or fish, so, as for the remote terminal, it is one
/// `exec` of /bin/sh with single-quoted words: nothing to expand, no `!`,
/// no backslash.
fn exec_line(elevation: Elevation) -> String {
    match elevation {
        Elevation::None => format!("exec /bin/sh -c {}", shell_quote(&loop_script(false))),
        // sudo and su need a terminal for their password prompt, and get
        // the loop as `$1` to pass on to the root shell.
        Elevation::Sudo | Elevation::Su => format!(
            "exec /bin/sh -c {} sh {}",
            shell_quote(&elevated_command(elevation, "\"$1\"")),
            shell_quote(&loop_script(true))
        ),
    }
}

/// How shells reach the server.
pub(super) enum Transport {
    /// Sessions on the connection behind this control socket.
    Mux { socket: PathBuf },
    /// A shell on this machine standing in for the server, which may be
    /// one that limits its sessions.
    #[cfg(test)]
    Local(Option<tests::Sessions>),
}

/// A command's exit status and everything it printed.
#[derive(Debug)]
pub(super) struct Output {
    pub status: i32,
    pub text: Vec<u8>,
}

/// One remote shell and the conversation with it.
pub(super) struct Shell {
    writer: Box<dyn AsyncWrite + Send + Unpin>,
    reader: Box<dyn AsyncRead + Send + Unpin>,
    /// Read from the shell and not used yet: `buf[pos..len]`.
    buf: Box<[u8]>,
    pos: usize,
    len: usize,
    /// Ends every reply, followed by the command's exit status. Random, so
    /// nothing a command prints can pass for it.
    marker: Arc<str>,
    /// A command was sent whose reply has not been read to its end.
    busy: bool,
    /// How long the shell may keep this side waiting for a byte.
    stall: Duration,
    /// The current command may take longer than that to answer (see
    /// [`Self::be_patient`]).
    patient: bool,
    process: Option<Process>,
}

/// The ssh process a shell runs through. It is killed when dropped.
struct Process {
    child: Child,
    /// Drains what ssh says so that it never blocks on saying it.
    _stderr: StderrTail,
}

impl Shell {
    fn new(
        writer: Box<dyn AsyncWrite + Send + Unpin>,
        reader: Box<dyn AsyncRead + Send + Unpin>,
        leftover: &[u8],
        marker: Arc<str>,
        process: Option<Process>,
    ) -> Self {
        let mut buf = vec![0u8; READ_AHEAD.max(leftover.len())].into_boxed_slice();
        buf[..leftover.len()].copy_from_slice(leftover);
        Self {
            writer,
            reader,
            buf,
            pos: 0,
            len: leftover.len(),
            marker,
            busy: false,
            stall: STALL,
            patient: false,
            process,
        }
    }

    /// Run a command and collect what it printed, errors included. The
    /// command gets no input and a shell of its own, so nothing it does
    /// (`cd`, `exit`) outlasts it.
    pub(super) async fn run(&mut self, command: &str) -> io::Result<Output> {
        self.submit(command).await?;
        self.read_frame(&[]).await
    }

    /// [`Self::run`] for a command that may take the server a long time
    /// with nothing to show for it meanwhile.
    pub(super) async fn run_patiently(&mut self, command: &str) -> io::Result<Output> {
        self.submit(command).await?;
        self.be_patient();
        self.read_frame(&[]).await
    }

    async fn submit(&mut self, command: &str) -> io::Result<()> {
        let line = self.framed(&format!("( {command} ) </dev/null 2>&1"));
        self.send_line(&line).await
    }

    /// Wait for the rest of the current command's reply for as long as the
    /// connection lasts, rather than give the shell up as stalled.
    ///
    /// For the few things a healthy server can be silent over for longer
    /// than that: a rename that turns out to cross file systems, the end
    /// of a file reaching a slow disk. Giving up on those would not stop
    /// them, only lose track of them.
    pub(super) fn be_patient(&mut self) {
        self.patient = true;
    }

    /// How long a transfer through this shell may stand still.
    pub(super) fn stall(&self) -> Duration {
        self.stall
    }

    /// `command`, followed by what ends its reply: a line of its own with
    /// the marker and the exit status.
    pub(super) fn framed(&self, command: &str) -> String {
        format!("{command}; printf '\\n%s %s\\n' {} \"$?\"", self.marker)
    }

    /// Send a line for the loop to evaluate. Whatever it starts has to end
    /// with a frame (see [`Self::framed`]) that [`Self::read_frame`] reads
    /// before the shell can take another line.
    pub(super) async fn send_line(&mut self, line: &str) -> io::Result<()> {
        // The loop takes one line per command, so a line break inside one
        // would start the next; and shells drop NUL bytes.
        if line.contains(['\n', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                tr!("file names containing a line break are not supported over SCP"),
            ));
        }
        self.busy = true;
        self.patient = false;
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        self.send(&bytes).await
    }

    /// Send bytes to whatever is reading the shell's input right now.
    pub(super) async fn send(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            let sent = tokio::time::timeout(self.stall, self.writer.write(bytes))
                .await
                .map_err(|_| stalled())??;
            if sent == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[sent..];
        }
        tokio::time::timeout(self.stall, self.writer.flush())
            .await
            .map_err(|_| stalled())?
    }

    /// Read the rest of a reply, up to the line with the marker. `seen` is
    /// the part of the reply the caller has taken already.
    pub(super) async fn read_frame(&mut self, seen: &[u8]) -> io::Result<Output> {
        let mut text = seen.to_vec();
        let mut line_start = text.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        loop {
            self.read_line_into(&mut text, MAX_REPLY).await?;
            if let Some(status) = self.status(&text[line_start..]) {
                // Drop the marker's line and the line break `framed` put
                // in front of it, which is not the command's.
                text.truncate(line_start.saturating_sub(1));
                self.busy = false;
                return Ok(Output { status, text });
            }
            text.push(b'\n');
            line_start = text.len();
        }
    }

    /// The exit status, if `line` is the one that ends a reply.
    fn status(&self, line: &[u8]) -> Option<i32> {
        let status = line
            .strip_prefix(self.marker.as_bytes())?
            .strip_prefix(b" ")?;
        std::str::from_utf8(status).ok()?.parse().ok()
    }

    pub(super) async fn read_byte(&mut self) -> io::Result<u8> {
        self.fill().await?;
        let byte = self.buf[self.pos];
        self.pos += 1;
        Ok(byte)
    }

    /// Read up to the next line break, which is consumed and left out.
    pub(super) async fn read_line(&mut self) -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        self.read_line_into(&mut line, MAX_LINE).await?;
        Ok(line)
    }

    /// [`Self::read_line`], appending to `out`, which may grow to `limit`.
    async fn read_line_into(&mut self, out: &mut Vec<u8>, limit: usize) -> io::Result<()> {
        loop {
            self.fill().await?;
            let ahead = &self.buf[self.pos..self.len];
            let line_break = ahead.iter().position(|&b| b == b'\n');
            let taken = line_break.unwrap_or(ahead.len());
            out.extend_from_slice(&ahead[..taken]);
            self.pos += taken + usize::from(line_break.is_some());
            if out.len() > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    tr!("the server sent more than this program can make sense of"),
                ));
            }
            if line_break.is_some() {
                return Ok(());
            }
        }
    }

    /// Wait until the shell has sent at least one byte not yet used.
    async fn fill(&mut self) -> io::Result<()> {
        if self.patient {
            return poll_fn(|cx| self.poll_fill(cx)).await;
        }
        tokio::time::timeout(self.stall, poll_fn(|cx| self.poll_fill(cx)))
            .await
            .map_err(|_| stalled())?
    }

    fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pos < self.len {
            return Poll::Ready(Ok(()));
        }
        let mut read = ReadBuf::new(&mut self.buf);
        ready!(Pin::new(&mut self.reader).poll_read(cx, &mut read))?;
        let len = read.filled().len();
        if len == 0 {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                tr!("the remote shell closed the connection"),
            )));
        }
        self.pos = 0;
        self.len = len;
        Poll::Ready(Ok(()))
    }

    /// For a download: move bytes the shell sent into `out`, `limit` of
    /// them at most. Returns how many.
    pub(super) fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
        limit: u64,
    ) -> Poll<io::Result<usize>> {
        ready!(self.poll_fill(cx))?;
        let count = (self.len - self.pos)
            .min(out.remaining())
            .min(usize::try_from(limit).unwrap_or(usize::MAX));
        out.put_slice(&self.buf[self.pos..self.pos + count]);
        self.pos += count;
        Poll::Ready(Ok(count))
    }

    /// For an upload: pass bytes on to what reads the shell's input.
    pub(super) fn poll_send(
        &mut self,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, bytes)
    }

    /// Whether the shell can take a command: nothing is left of the last
    /// one's reply.
    pub(super) fn is_idle(&self) -> bool {
        !self.busy
    }

    fn is_running(&mut self) -> bool {
        match &mut self.process {
            Some(process) => matches!(process.child.try_wait(), Ok(None)),
            None => true,
        }
    }
}

pub(super) fn stalled() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        tr!("the server stopped responding"),
    )
}

/// The shells of one session: started when first needed, kept for the next
/// command, and never more of them than the server has been found to allow.
pub(super) struct Pool {
    inner: Arc<Inner>,
}

struct Inner {
    transport: Transport,
    spec: ConnectSpec,
    events: async_channel::Sender<Event>,
    /// Fires when the session is over, and with it every wait for a shell.
    closed: CancellationToken,
    marker: Arc<str>,
    /// One permit for every shell that may be in use at the same time.
    permits: Arc<Semaphore>,
    state: Mutex<State>,
    /// Shells are started one at a time, so an elevated session asks for
    /// its password once: the next start finds it remembered.
    starting: tokio::sync::Mutex<()>,
    /// Held by a copy within the session while it gathers its two shells.
    pairing: tokio::sync::Mutex<()>,
    /// Signalled when the pool settles for fewer shells.
    shrunk: Notify,
}

struct State {
    idle: Vec<Shell>,
    /// Shells that exist, whether idle or in use.
    live: usize,
    /// How many shells may exist; the number of permits there are.
    capacity: usize,
    /// What sudo or su accepted for the session's first shell, for the
    /// ones started after it. Wiped when the pool is dropped.
    password: Option<Zeroizing<String>>,
    /// When a shell was last given up rather than kept.
    discarded: Option<Instant>,
}

impl State {
    /// Whether the server may still be counting a shell that was given up
    /// among the ones it runs, and if so, how long to wait before asking
    /// it for another again. sshd counts a session until what ran in it
    /// has exited, which is after this side has let go of it. The waits
    /// grow with the time gone by, so that asking stays cheap.
    fn settling(&self) -> Option<Duration> {
        let since = self.discarded?.elapsed();
        (since < SETTLE).then(|| since.clamp(RETRY.0, RETRY.1))
    }
}

impl Pool {
    pub(super) fn new(
        transport: Transport,
        spec: ConnectSpec,
        events: async_channel::Sender<Event>,
        closed: CancellationToken,
    ) -> Self {
        Self::with_capacity(MAX_SHELLS, transport, spec, events, closed)
    }

    fn with_capacity(
        capacity: usize,
        transport: Transport,
        spec: ConnectSpec,
        events: async_channel::Sender<Event>,
        closed: CancellationToken,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                transport,
                spec,
                events,
                closed,
                marker: format!("LSCP-{}", uuid::Uuid::new_v4().simple()).into(),
                permits: Arc::new(Semaphore::new(capacity)),
                state: Mutex::new(State {
                    idle: Vec::new(),
                    live: 0,
                    capacity,
                    password: None,
                    discarded: None,
                }),
                starting: tokio::sync::Mutex::new(()),
                pairing: tokio::sync::Mutex::new(()),
                shrunk: Notify::new(),
            }),
        }
    }

    /// A shell ready for a command, waiting for one to come free when the
    /// session has as many as it may. It returns to the pool when the
    /// lease is dropped, provided its last reply was read to the end.
    pub(super) async fn acquire(&self) -> anyhow::Result<Lease> {
        let pool = &self.inner;
        loop {
            let permit = tokio::select! {
                biased;
                _ = pool.closed.cancelled() => anyhow::bail!(tr!("session is closed")),
                permit = pool.permits.clone().acquire_owned() => {
                    permit.expect("the pool never closes its semaphore")
                }
            };
            if let Some(shell) = pool.take_idle() {
                return Ok(Lease::new(pool, shell, permit));
            }
            let _starting = pool.starting.lock().await;
            // One may have been handed back during the wait for a turn.
            if let Some(shell) = pool.take_idle() {
                return Ok(Lease::new(pool, shell, permit));
            }
            match pool.start().await {
                Ok(shell) => {
                    pool.state.lock().unwrap().live += 1;
                    return Ok(Lease::new(pool, shell, permit));
                }
                Err(err) => {
                    let answered = match err.downcast_ref::<EndedEarly>() {
                        Some(early) if !pool.closed.is_cancelled() => early.answered,
                        _ => return Err(err),
                    };
                    // A shell given up a moment ago may still count as
                    // running over there, and this one as one too many.
                    // Its turn comes when that has settled. Only where
                    // the server would not start anything, though: sudo
                    // and su saying no are not asked again and again.
                    let settling = match answered {
                        false => pool.state.lock().unwrap().settling(),
                        true => None,
                    };
                    if let Some(wait) = settling {
                        tracing::debug!("no remote shell yet ({err:#}); asking again");
                        tokio::select! {
                            _ = pool.closed.cancelled() => {}
                            _ = tokio::time::sleep(wait) => {}
                        }
                        continue;
                    }
                    let mut state = pool.state.lock().unwrap();
                    if state.live == 0 {
                        return Err(err);
                    }
                    // The server ran the shells there are and would not
                    // run this one: sshd's MaxSessions, most likely. The
                    // session makes do with the ones it has from here on.
                    tracing::info!(
                        "no further remote shell ({err:#}); keeping to {}",
                        state.live
                    );
                    let spare = state.capacity.saturating_sub(state.live + 1);
                    permit.forget();
                    state.capacity -= 1 + pool.permits.forget_permits(spare);
                    drop(state);
                    pool.shrunk.notify_waiters();
                }
            }
        }
    }

    /// Two shells, for a copy from one path of the session to another.
    ///
    /// Such a copy needs both for as long as it runs. Were it to take them
    /// one after the other like anything else, enough copies at once could
    /// each end up holding its first while waiting for a second that only
    /// another of them could free. So they gather their pairs one copy at
    /// a time: whoever waits for a second shell here is then waiting for
    /// work that will finish.
    pub(super) async fn acquire_pair(&self) -> anyhow::Result<(Lease, Lease)> {
        let pool = &self.inner;
        let _pairing = pool.pairing.lock().await;
        let first = self.acquire().await?;
        loop {
            // Registered before the check, so that settling for a single
            // shell while this waits for the second is not missed.
            let shrunk = pool.shrunk.notified();
            if pool.state.lock().unwrap().capacity < 2 {
                anyhow::bail!(tr!("the server runs one remote shell at a time, \
                     which is not enough to copy from one of its folders to another"));
            }
            tokio::select! {
                second = self.acquire() => return Ok((first, second?)),
                _ = shrunk => {}
            }
        }
    }
}

impl Inner {
    /// An idle shell whose ssh process is still there.
    fn take_idle(&self) -> Option<Shell> {
        let mut state = self.state.lock().unwrap();
        while let Some(mut shell) = state.idle.pop() {
            if shell.is_running() {
                return Some(shell);
            }
            state.live -= 1;
        }
        None
    }

    /// Start a shell and wait for its loop to be ready, getting it past
    /// sudo or su on the way for an elevated session.
    async fn start(&self) -> anyhow::Result<Shell> {
        let mut command = self.command();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .context(tr!("spawning ssh (is OpenSSH installed?)"))?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = StderrTail::spawn(child.stderr.take().expect("piped stderr"));

        let remembered = self.state.lock().unwrap().password.clone();
        let ready = await_ready(
            &self.spec,
            remembered,
            &mut stdout,
            &mut stdin,
            &mut child,
            &self.events,
            &self.closed,
        )
        .await;
        match ready {
            Ok(ready) => {
                if ready.password.is_some() {
                    self.state.lock().unwrap().password = ready.password;
                }
                Ok(Shell::new(
                    Box::new(stdin),
                    Box::new(stdout),
                    &ready.leftover,
                    self.marker.clone(),
                    Some(Process {
                        child,
                        _stderr: stderr,
                    }),
                ))
            }
            Err(err) => {
                let _ = child.kill().await;
                // Unless sudo or su were never reached, the remembered
                // password may be what they turned down. It is not given
                // to them again unasked: the next shell has the user
                // prompted instead, as wrong passwords lock accounts.
                let unasked = err
                    .downcast_ref::<EndedEarly>()
                    .is_some_and(|early| !early.answered);
                if !unasked {
                    self.state.lock().unwrap().password = None;
                }
                let detail = stderr.settled().await;
                Err(if detail.is_empty() {
                    err
                } else {
                    err.context(detail)
                })
            }
        }
    }

    fn command(&self) -> Command {
        match &self.transport {
            Transport::Mux { socket } => {
                let elevation = self.spec.elevation;
                let mut command = Command::new("ssh");
                command
                    .args(mux::client_args(socket))
                    // Whether there is a terminal is decided here and not
                    // by the user's RequestTTY. With one, ssh would act on
                    // `~.` and the like in what it is given to send, so
                    // its escape character is switched off.
                    .args(["-e", "none"])
                    .arg(if elevation == Elevation::None {
                        "-T"
                    } else {
                        "-tt"
                    })
                    .args(base_ssh_args(&self.spec))
                    .arg(&self.spec.host)
                    .arg("--")
                    .arg(exec_line(elevation));
                command
            }
            #[cfg(test)]
            Transport::Local(sessions) => {
                // What a login shell's startup files may have to say comes
                // ahead of the loop, as it would on a server.
                let script = format!("echo 'Have a lot of fun...'; {}", loop_script(false));
                let mut command = Command::new("/bin/sh");
                match sessions {
                    Some(sessions) => sessions.run(&mut command, &script),
                    None => {
                        command.arg("-c").arg(script);
                    }
                }
                // As unhelpful an environment as a server could give its
                // shells, so the tests have the loop deal with it.
                command
                    .env("LANGUAGE", "de:fr")
                    .env("BLOCK_SIZE", "K")
                    .env("LS_BLOCK_SIZE", "human-readable")
                    .env("TIME_STYLE", "+%d.%m.%Y")
                    .env("QUOTING_STYLE", "shell-always")
                    .env("CDPATH", "/");
                command
            }
        }
    }
}

/// A shell on loan from its [`Pool`].
///
/// Dropping the lease gives the shell back if it is idle. A shell dropped
/// in the middle of a reply is not kept: that ends its ssh process, and
/// with it whatever the shell was running.
pub(super) struct Lease {
    shell: Option<Shell>,
    pool: Arc<Inner>,
    /// Released after the shell has gone back, so that whoever was waiting
    /// for a permit finds the shell.
    _permit: OwnedSemaphorePermit,
}

impl Lease {
    fn new(pool: &Arc<Inner>, shell: Shell, permit: OwnedSemaphorePermit) -> Self {
        Self {
            shell: Some(shell),
            pool: pool.clone(),
            _permit: permit,
        }
    }
}

impl Deref for Lease {
    type Target = Shell;

    fn deref(&self) -> &Shell {
        self.shell.as_ref().expect("a lease holds its shell")
    }
}

impl DerefMut for Lease {
    fn deref_mut(&mut self) -> &mut Shell {
        self.shell.as_mut().expect("a lease holds its shell")
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(shell) = self.shell.take() else {
            return;
        };
        let mut state = self.pool.state.lock().unwrap();
        if shell.is_idle() && !self.pool.closed.is_cancelled() {
            state.idle.push(shell);
        } else {
            state.live -= 1;
            state.discarded = Some(Instant::now());
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    const MARKER: &str = "LSCP-test";

    /// A shell whose other end is in the test's hands.
    pub(in crate::remote::scp) fn scripted() -> (Shell, tokio::io::DuplexStream) {
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(ours);
        let shell = Shell::new(Box::new(writer), Box::new(reader), &[], MARKER.into(), None);
        (shell, theirs)
    }

    /// Whether this machine has an scp to play the server's. The tests
    /// that need one pass without it, as they would where there is no ssh.
    pub(in crate::remote::scp) fn have_scp() -> bool {
        find_in_path("scp").is_some()
    }

    /// What sshd's MaxSessions does to the shells of a session, for shells
    /// that run on this machine: there are only so many at a time, and one
    /// goes on counting after this side has let go of it, until what ran
    /// in it has ended and then for as long as `linger`.
    pub(in crate::remote::scp) struct Sessions {
        /// Holds an entry for every session that counts.
        dir: PathBuf,
        max: usize,
        linger: Duration,
    }

    /// Takes one of the entries, or exits as ssh does when the server
    /// refuses a session. The loop (`$1`) gets a process of its own, with
    /// this one's input: the process this side has, and kills, is only its
    /// keeper, as an ssh client is to a session on the server.
    const SESSION: &str = r#"
        slot=; i=0
        while [ "$i" -lt "$MAX" ]; do
            i=$((i + 1))
            if mkdir "$DIR/$i" 2>/dev/null; then slot=$i; break; fi
        done
        [ -n "$slot" ] || exit 255
        export slot
        exec 3<&0
        /bin/sh -c 'trap "" PIPE; eval "$1"; sleep "$LINGER"; rmdir "$DIR/$slot"' sh "$1" <&3 3<&- &
        exec 3<&-
        wait
    "#;

    impl Sessions {
        fn new(max: usize, linger: Duration) -> Self {
            static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("linuxscp-sessions-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self { dir, max, linger }
        }

        /// Have `command` run `script` as one of these sessions.
        pub(super) fn run(&self, command: &mut Command, script: &str) {
            command
                .arg("-c")
                .arg(SESSION)
                .arg("sh")
                .arg(script)
                .env("DIR", &self.dir)
                .env("MAX", self.max.to_string())
                .env("LINGER", self.linger.as_secs_f32().to_string());
        }
    }

    impl Drop for Sessions {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    impl Pool {
        /// A pool whose shells run on this machine.
        pub(in crate::remote::scp) fn local(capacity: usize) -> Self {
            Self::on(capacity, Transport::Local(None))
        }

        /// A pool that would like as many shells as any, on a server that
        /// runs only `max` at a time (see [`Sessions`]).
        fn limited(max: usize, linger: Duration) -> Self {
            Self::on(
                MAX_SHELLS,
                Transport::Local(Some(Sessions::new(max, linger))),
            )
        }

        fn on(capacity: usize, transport: Transport) -> Self {
            let (events, _) = async_channel::unbounded();
            Pool::with_capacity(
                capacity,
                transport,
                ConnectSpec::new("localhost"),
                events,
                CancellationToken::new(),
            )
        }

        /// Another handle on the same pool, as a session's tasks have.
        fn handle(&self) -> Self {
            Pool {
                inner: self.inner.clone(),
            }
        }

        fn shells(&self) -> (usize, usize) {
            let state = self.inner.state.lock().unwrap();
            (state.live, state.idle.len())
        }

        fn capacity(&self) -> usize {
            self.inner.state.lock().unwrap().capacity
        }
    }

    #[test]
    fn exec_lines_read_the_same_to_any_login_shell() {
        let plain = exec_line(Elevation::None);
        assert_eq!(
            plain,
            "exec /bin/sh -c 'LC_ALL=C.UTF-8; TZ=UTC0; export LC_ALL TZ; \
             unset LANGUAGE BLOCK_SIZE LS_BLOCK_SIZE TIME_STYLE QUOTING_STYLE CDPATH; \
             echo LSCP_READY; while IFS= read -r l; do eval \"$l\"; done'"
        );
        let sudo = exec_line(Elevation::Sudo);
        assert!(
            sudo.starts_with("exec /bin/sh -c 'exec sudo -p LSCP_PASS: sh -c \"$1\"' sh 'stty "),
            "{sudo}"
        );
        let su = exec_line(Elevation::Su);
        assert!(
            su.starts_with(
                "exec /bin/sh -c 'LC_ALL=C exec su -s /bin/sh -c \"$1\" - root' sh 'stty "
            ),
            "{su}"
        );
        for line in [&plain, &sudo, &su] {
            // One line, with nothing csh would take for history and no
            // backslash: fish reads those differently inside quotes, and
            // quoting a quote would have needed one.
            assert!(!line.contains(['\n', '!', '\\']), "{line}");
        }
        for line in [&sudo, &su] {
            assert!(line.ends_with("done | cat'"), "{line}");
        }
    }

    /// Hand the plain exec line to every shell on this machine that a
    /// remote login shell could be, and talk to the loop it starts.
    #[test]
    fn exec_line_starts_the_loop_under_non_posix_login_shells() {
        let line = exec_line(Elevation::None);
        let mut tried = Vec::new();
        for shell in ["sh", "dash", "bash", "zsh", "tcsh", "csh", "fish"] {
            let Some(path) = find_in_path(shell) else {
                continue;
            };
            let output = std::process::Command::new(&path)
                .arg("-c")
                .arg(&line)
                .env("ENV", "/dev/null")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write as _;
                    child
                        .stdin
                        .take()
                        .unwrap()
                        .write_all(b"printf '%s %s\\n' \"$LC_ALL\" \"$((6 * 7))\"\n")?;
                    child.wait_with_output()
                })
                .unwrap_or_else(|err| panic!("running {shell}: {err}"));
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                "LSCP_READY\nC.UTF-8 42\n",
                "{shell}: status {:?}, stderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            tried.push(shell);
        }
        assert!(tried.contains(&"sh"), "no /bin/sh to test with?");
    }

    fn find_in_path(bin: &str) -> Option<std::path::PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|p| p.join(bin))
            .find(|p| p.is_file())
    }

    #[tokio::test]
    async fn a_reply_ends_at_the_marker_however_it_arrives() {
        let (mut shell, mut server) = scripted();
        let serve = tokio::spawn(async move {
            let mut request = vec![0u8; 256];
            let n = server.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..n]).into_owned();
            // The reply in pieces that split the marker and its line.
            for piece in [
                "first line\nLSCP-other 0\nLSCP-te",
                "st 7 trailing\nno line break at the end\nLSCP-",
                "test 1",
                "2\nnext",
            ] {
                server.write_all(piece.as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            (request, server)
        });

        let output = shell.run("ls -la '/tmp'").await.unwrap();
        assert_eq!(output.status, 12);
        // Lines that merely resemble the marker's belong to the output;
        // the line break before the real one does not.
        assert_eq!(
            String::from_utf8_lossy(&output.text),
            "first line\nLSCP-other 0\nLSCP-test 7 trailing\nno line break at the end"
        );
        assert!(shell.is_idle());

        let (request, _server) = serve.await.unwrap();
        assert_eq!(
            request,
            "( ls -la '/tmp' ) </dev/null 2>&1; printf '\\n%s %s\\n' LSCP-test \"$?\"\n"
        );
        // What came after the reply is still there for the next reader.
        assert_eq!(shell.read_byte().await.unwrap(), b'n');
    }

    #[tokio::test]
    async fn an_empty_reply_and_one_already_begun() {
        let (mut shell, mut server) = scripted();
        server
            .write_all(b"\nLSCP-test 0\nLSCP-test 21\n")
            .await
            .unwrap();
        let output = shell.read_frame(&[]).await.unwrap();
        assert_eq!((output.status, output.text.as_slice()), (0, &b""[..]));
        // A caller that read the reply's first byte hands it back.
        let output = shell.read_frame(b"\n").await.unwrap();
        assert_eq!((output.status, output.text.as_slice()), (21, &b""[..]));
    }

    #[tokio::test]
    async fn a_command_cannot_span_lines() {
        let (mut shell, _server) = scripted();
        let err = shell.run("rm -f -- '/tmp/a\nb'").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        // Nothing was sent, so the shell is as it was.
        assert!(shell.is_idle());
    }

    #[tokio::test]
    async fn a_shell_that_goes_away_is_an_error_and_not_idle() {
        let (mut shell, mut server) = scripted();
        let serve = tokio::spawn(async move {
            let mut request = [0u8; 256];
            let _ = server.read(&mut request).await.unwrap();
            server.write_all(b"half a rep").await.unwrap();
            // Dropping the stream is the connection closing.
        });
        let err = shell.run("true").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(!shell.is_idle());
        serve.await.unwrap();
    }

    #[tokio::test]
    async fn a_silent_shell_is_given_up_on_unless_it_may_take_its_time() {
        let stall = Duration::from_millis(40);

        let (mut shell, _server) = scripted();
        shell.stall = stall;
        let err = shell.run("true").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(!shell.is_idle());

        // A command known to be slow is waited for...
        let (mut shell, mut server) = scripted();
        shell.stall = stall;
        let serve = tokio::spawn(async move {
            let mut request = [0u8; 256];
            let _ = server.read(&mut request).await.unwrap();
            tokio::time::sleep(stall * 5).await;
            server.write_all(b"\nLSCP-test 0\n").await.unwrap();
            server
        });
        let output = shell.run_patiently("mv -- a b").await.unwrap();
        assert_eq!(output.status, 0);
        // ...and the one after it is not.
        let _server = serve.await.unwrap();
        let err = shell.run("true").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// The loop for real: /bin/sh on this machine in place of a server.
    #[tokio::test]
    async fn local_shells_run_commands_and_are_reused() {
        let pool = Pool::local(MAX_SHELLS);
        let first = {
            let mut shell = pool.acquire().await.unwrap();
            let output = shell.run("echo \"$$ $LC_ALL $TZ\"; exit 3").await.unwrap();
            assert_eq!(output.status, 3);
            String::from_utf8(output.text).unwrap()
        };
        assert!(first.ends_with(" C.UTF-8 UTC0\n"), "{first}");
        assert_eq!(pool.shells(), (1, 1));

        // The same shell again, with nothing left over from before: the
        // command's `exit` and its directory ended with it.
        let mut shell = pool.acquire().await.unwrap();
        let again = shell.run("cd /; echo \"$$ $LC_ALL $TZ\"").await.unwrap();
        assert_eq!(String::from_utf8(again.text).unwrap(), first);
        let cwd = shell.run("pwd").await.unwrap();
        assert_ne!(cwd.text, b"/\n");

        // What the environment had in store for ls and cd is gone (these
        // shells are started with all of it set).
        let left = shell
            .run("echo \"${LANGUAGE-}${BLOCK_SIZE-}${LS_BLOCK_SIZE-}${TIME_STYLE-}${QUOTING_STYLE-}${CDPATH-}\"")
            .await
            .unwrap();
        assert_eq!(left.text, b"\n");

        // Output and errors arrive together, bytes as they are.
        let mixed = shell
            .run("printf 'a\\000b\\377'; ls /nonexistent-linuxscp")
            .await
            .unwrap();
        assert_ne!(mixed.status, 0);
        assert!(mixed.text.starts_with(b"a\0b\xff"), "{:?}", mixed.text);
        assert!(mixed.text.len() > 4, "{:?}", mixed.text);
    }

    #[tokio::test]
    async fn a_shell_left_mid_reply_is_not_reused() {
        let pool = Pool::local(MAX_SHELLS);
        let pid = |output: Output| String::from_utf8(output.text).unwrap();
        let first = {
            let mut shell = pool.acquire().await.unwrap();
            let first = pid(shell.run("echo $$").await.unwrap());
            // Give up on a command before its reply is in.
            let line = shell.framed("sleep 30");
            shell.send_line(&line).await.unwrap();
            first
        };
        assert_eq!(pool.shells(), (0, 0));
        let mut shell = pool.acquire().await.unwrap();
        assert_ne!(pid(shell.run("echo $$").await.unwrap()), first);
    }

    #[tokio::test]
    async fn waiting_for_a_shell_ends_with_the_session() {
        let pool = Pool::local(1);
        let _only = pool.acquire().await.unwrap();
        let closed = pool.inner.closed.clone();
        let waiter = tokio::spawn({
            let pool = pool.handle();
            async move { pool.acquire().await.map(|_| ()) }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        closed.cancel();
        assert!(waiter.await.unwrap().is_err());
    }

    /// The id of the process a shell runs its commands from.
    async fn pid(shell: &mut Shell) -> Vec<u8> {
        shell.run("echo $$").await.unwrap().text
    }

    /// Leave a shell in the middle of a command, one that ends when its
    /// input does. Dropping the lease then gives the shell up.
    async fn leave_mid_command(mut shell: Lease) {
        let line = shell.framed("cat");
        shell.send_line(&line).await.unwrap();
    }

    #[tokio::test]
    async fn the_pool_keeps_to_the_shells_the_server_will_run() {
        let pool = Pool::limited(2, Duration::ZERO);
        let mut first = pool.acquire().await.unwrap();
        let second = pool.acquire().await.unwrap();
        // A third is refused. Whoever wanted it is not told so: it waits
        // for one of the two there are.
        let third = tokio::spawn({
            let pool = pool.handle();
            async move { pid(&mut pool.acquire().await.unwrap()).await }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while pool.capacity() != 2 {
            assert!(Instant::now() < deadline, "still hoping for a third");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!third.is_finished());
        assert_eq!(pool.shells(), (2, 0));

        let first_pid = pid(&mut first).await;
        drop(first);
        assert_eq!(third.await.unwrap(), first_pid);
        drop(second);
        assert_eq!((pool.shells(), pool.capacity()), ((2, 2), 2));
    }

    /// sshd goes on counting a session for a moment after its client has
    /// gone. A shell wanted in that moment is neither an error nor the
    /// end of the pool's hopes for as many shells as before.
    #[tokio::test]
    async fn a_shell_just_given_up_does_not_cost_the_next_one() {
        const LINGER: Duration = Duration::from_millis(150);
        let soon = Duration::from_secs(10);

        // The only shell the server runs, given up mid-command.
        let pool = Pool::limited(1, LINGER);
        leave_mid_command(pool.acquire().await.unwrap()).await;
        assert_eq!(pool.shells(), (0, 0));
        let mut shell = tokio::time::timeout(soon, pool.acquire())
            .await
            .expect("waited too long for the server to catch up")
            .expect("refused a shell the server was about to have room for");
        assert_eq!(shell.run("echo ok").await.unwrap().text, b"ok\n");

        // One of two: the other is no reason to settle for it alone.
        let pool = Pool::limited(2, LINGER);
        let mut kept = pool.acquire().await.unwrap();
        leave_mid_command(pool.acquire().await.unwrap()).await;
        let mut again = tokio::time::timeout(soon, pool.acquire())
            .await
            .expect("settled for one shell where the server runs two")
            .unwrap();
        assert_ne!(pid(&mut again).await, pid(&mut kept).await);
        assert_eq!(pool.capacity(), MAX_SHELLS);
    }

    #[tokio::test]
    async fn a_pair_takes_two_shells_or_says_why_not() {
        let pool = Pool::local(2);
        {
            let (mut first, mut second) = pool.acquire_pair().await.unwrap();
            assert_ne!(pid(&mut first).await, pid(&mut second).await);
        }
        assert_eq!(pool.shells(), (2, 2));

        // A server that runs one shell at a time: the second is refused,
        // which is found out while waiting for it.
        let single = Pool::limited(1, Duration::ZERO);
        let err = tokio::time::timeout(Duration::from_secs(10), single.acquire_pair())
            .await
            .expect("a pair that cannot be had must not be waited for")
            .err()
            .expect("one shell is not a pair");
        assert!(format!("{err:#}").contains("one remote shell"), "{err:#}");
        // The shell taken on the way went back.
        assert_eq!((single.shells(), single.capacity()), ((1, 1), 1));
    }
}
