//! Unix-socket server backing the `linuxscp-askpass` helper.
//!
//! Each connection attempt gets its own socket. When OpenSSH needs a
//! password / passphrase / host-key confirmation it runs our helper, which
//! connects here; we forward the prompt to the GTK thread as an
//! [`Event::Prompt`] and relay the answer back.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;

use crate::tr;
use crate::types::{Event, PromptKind, PromptRequest};

/// One-shot secret used to auto-answer the first password/passphrase prompt
/// for a saved site; later prompts fall through to the UI.
type Preset = Arc<Mutex<Option<String>>>;

pub struct AskpassServer {
    pub sock_path: PathBuf,
    cancel: CancellationToken,
    /// Set when the user cancels a password/passphrase prompt; see
    /// [`Self::aborted`].
    aborted: CancellationToken,
}

impl AskpassServer {
    /// Bind a fresh socket and start accepting helper connections. `preset`
    /// auto-answers the first secret prompt (saved password/passphrase).
    pub fn spawn(
        events: async_channel::Sender<Event>,
        preset: Option<String>,
    ) -> anyhow::Result<Self> {
        let dir = socket_dir();
        std::fs::create_dir_all(&dir).context(tr!("creating askpass socket dir"))?;

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let (sock_path, listener) =
            bind_unused(&dir, &COUNTER).context(tr!("binding askpass socket"))?;

        let preset: Preset = Arc::new(Mutex::new(preset));
        let cancel = CancellationToken::new();
        let aborted = CancellationToken::new();
        let cancel_child = cancel.clone();
        let aborted_child = aborted.clone();
        let path_for_task = sock_path.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_child.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let client = Client {
                            events: events.clone(),
                            preset: preset.clone(),
                            cancel: cancel_child.clone(),
                            aborted: aborted_child.clone(),
                        };
                        tokio::spawn(async move {
                            if let Err(err) = handle_client(stream, client).await {
                                tracing::warn!("askpass client error: {err:#}");
                            }
                        });
                    }
                }
            }
            let _ = std::fs::remove_file(&path_for_task);
        });

        Ok(Self {
            sock_path,
            cancel,
            aborted,
        })
    }

    /// Fires when the user cancels a password or passphrase prompt. ssh on
    /// its own treats that as an empty answer and asks again (up to
    /// NumberOfPasswordPrompts times); the connection attempt should stop
    /// instead.
    pub fn aborted(&self) -> CancellationToken {
        self.aborted.clone()
    }

    /// Environment variables the spawned ssh process needs.
    pub fn ssh_env(&self) -> anyhow::Result<Vec<(&'static str, String)>> {
        let helper = helper_path().context(tr!("locating linuxscp-askpass helper"))?;
        Ok(vec![
            ("SSH_ASKPASS", helper.to_string_lossy().into_owned()),
            ("SSH_ASKPASS_REQUIRE", "force".into()),
            (
                "LINUXSCP_ASKPASS_SOCK",
                self.sock_path.to_string_lossy().into_owned(),
            ),
        ])
    }
}

impl Drop for AskpassServer {
    fn drop(&mut self) {
        self.cancel.cancel();
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

/// Bind a socket in `dir` under a name that nothing has yet:
/// `askpass-<pid>-<n>.sock`, for the next `n` from `counter` that is free.
///
/// The pid in the name does not make the name ours alone. A process that is
/// killed, or that ends with a session still connected, leaves its sockets
/// behind, and a later process can have the same pid. In a Flatpak every
/// run of the app does: it is always process 2 there, and the directory
/// outlives it. Binding to a name that is taken fails, which used to fail
/// the connection attempt. So such a name is passed over, and what is
/// there is left alone, whether or not anything still listens on it.
fn bind_unused(dir: &Path, counter: &AtomicU64) -> std::io::Result<(PathBuf, UnixListener)> {
    loop {
        let n = counter.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("askpass-{}-{n}.sock", std::process::id()));
        match UnixListener::bind(&path) {
            Ok(listener) => return Ok((path, listener)),
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(err) => return Err(err),
        }
    }
}

/// Where this process keeps its unix sockets: the user's runtime directory
/// where the system provides one, otherwise the temp dir.
pub(crate) fn socket_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("linuxscp")
}

/// The helper lives next to our own binary in the build tree and in /usr/bin
/// when installed; fall back to PATH.
pub fn helper_path() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        // Also look one level up: test binaries live in target/debug/deps.
        for dir in exe.ancestors().skip(1).take(2) {
            let candidate = dir.join("linuxscp-askpass");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|p| p.join("linuxscp-askpass"))
        .find(|p| p.is_file())
}

/// What one helper connection needs from the server.
struct Client {
    events: async_channel::Sender<Event>,
    preset: Preset,
    /// The server's lifetime: once it ends, so does any prompt still open.
    cancel: CancellationToken,
    aborted: CancellationToken,
}

async fn handle_client(mut stream: UnixStream, client: Client) -> anyhow::Result<()> {
    let Client {
        events,
        preset,
        cancel,
        aborted,
    } = client;
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    anyhow::ensure!(len < 64 * 1024, tr!("askpass prompt too large"));
    let mut prompt = vec![0u8; len];
    stream.read_exact(&mut prompt).await?;
    let prompt = String::from_utf8_lossy(&prompt).into_owned();

    let kind = classify(&prompt);

    // Auto-answer the first secret prompt with a saved credential, if any.
    // If it's wrong, ssh re-invokes us and the preset is already spent, so we
    // fall through to prompting the user.
    let preset_secret = if kind == PromptKind::Secret {
        preset.lock().unwrap().take()
    } else {
        None
    };
    if let Some(secret) = preset_secret {
        reply(&mut stream, 0, secret.as_bytes()).await?;
        return Ok(());
    }

    let (tx, rx) = tokio::sync::oneshot::channel();
    events
        .send(Event::Prompt(PromptRequest {
            prompt,
            kind,
            reply: tx,
        }))
        .await
        .ok()
        .context(tr!("UI event channel closed"))?;

    // Wait for the user — unless the connection attempt ends first, in which
    // case dropping `rx` is what lets the UI dismiss the stale dialog.
    let answer = tokio::select! {
        answer = rx => answer.unwrap_or(None),
        _ = cancel.cancelled() => return Ok(()),
    };
    let (status, payload): (u8, &[u8]) = match (&answer, kind) {
        (Some(_), PromptKind::YesNo) => (1, b""),
        (Some(text), PromptKind::Secret) => (0, text.as_bytes()),
        (None, _) => (2, b""),
    };
    if answer.is_none() && kind == PromptKind::Secret {
        // Cancel means "stop", not "try an empty password": end the attempt
        // before ssh asks again. The helper may already be gone by the time
        // we answer it, which is fine.
        aborted.cancel();
        let _ = reply(&mut stream, status, payload).await;
        return Ok(());
    }
    reply(&mut stream, status, payload).await
}

/// Write a status byte + length-prefixed payload back to the helper.
async fn reply(stream: &mut UnixStream, status: u8, payload: &[u8]) -> anyhow::Result<()> {
    stream.write_all(&[status]).await?;
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(payload).await?;
    stream.flush().await?;
    Ok(())
}

fn classify(prompt: &str) -> PromptKind {
    let lower = prompt.to_ascii_lowercase();
    if lower.contains("(yes/no") || lower.contains("are you sure") {
        PromptKind::YesNo
    } else {
        PromptKind::Secret
    }
}

/// True if a process with this id is running.
#[cfg(target_os = "linux")]
fn process_exists(pid: i32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// True if a process with this id is running, where there is no `/proc` to
/// look in (macOS). `kill -0` sends nothing and fails when the process is
/// gone, or is somebody else's, which for a socket of ours comes to the
/// same thing: the process that made it is not there any more. If `kill`
/// itself cannot be run, nothing is known and nothing gets removed.
#[cfg(not(target_os = "linux"))]
fn process_exists(pid: i32) -> bool {
    std::process::Command::new("/bin/kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(true)
}

/// Remove stale sockets from previous runs (crashes, SIGKILL): the askpass
/// ones made here and the control sockets of the `mux` module, whose names
/// carry the pid of the process that made them in the same place.
pub fn cleanup_stale_sockets(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let pid = ["askpass-", "mux-"]
            .iter()
            .find_map(|prefix| name.strip_prefix(prefix))
            .and_then(|rest| rest.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<i32>().ok());
        // If the owning process is gone, the socket is stale.
        let stale = pid.is_some_and(|pid| !process_exists(pid));
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The id of a process that has just ended.
    fn ended_process() -> i32 {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        pid
    }

    #[test]
    fn only_the_sockets_of_ended_processes_are_removed() {
        let gone = ended_process();
        let own = std::process::id();
        assert!(process_exists(own as i32));
        assert!(!process_exists(gone));

        let dir = std::env::temp_dir().join(format!("linuxscp-sockets-{own}"));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: String| {
            let path = dir.join(name);
            std::fs::write(&path, b"").unwrap();
            path
        };
        let stale_askpass = file(format!("askpass-{gone}-0.sock"));
        let stale_mux = file(format!("mux-{gone}-3.sock"));
        let live_askpass = file(format!("askpass-{own}-0.sock"));
        let live_mux = file(format!("mux-{own}-1.sock"));
        // Not one of ours by its name: left alone whatever it is.
        let other = file("notes.txt".to_string());
        let unnumbered = file("askpass-.sock".to_string());

        cleanup_stale_sockets(&dir);

        assert!(!stale_askpass.exists() && !stale_mux.exists());
        assert!(live_askpass.exists() && live_mux.exists());
        assert!(other.exists() && unnumbered.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What a second run of the app finds in a Flatpak, where it has the
    /// same pid as the first and the directory is still there.
    #[tokio::test]
    async fn a_socket_name_that_is_taken_is_passed_over() {
        use std::os::unix::net::{UnixListener as StdListener, UnixStream as StdStream};

        let pid = std::process::id();
        // A short name: the path of a socket has to fit in about 100 bytes.
        let dir = std::env::temp_dir().join(format!("lscp-ask-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let name = |n: u32| dir.join(format!("askpass-{pid}-{n}.sock"));

        // Left behind by a run that ended with a session connected: the
        // file is there, and nothing listens on it.
        drop(StdListener::bind(name(0)).unwrap());
        assert!(name(0).exists());
        assert!(StdStream::connect(name(0)).is_err());
        // In use right now: the same app in another sandbox.
        let in_use = StdListener::bind(name(1)).unwrap();

        let counter = AtomicU64::new(0);
        let (path, _listener) = bind_unused(&dir, &counter).unwrap();
        assert_eq!(path, name(2));
        // What was there is still there, and still answers if it did.
        assert!(name(0).exists());
        assert!(StdStream::connect(name(1)).is_ok());
        drop(in_use);

        // The next attempt carries on after it.
        let (next, _listener) = bind_unused(&dir, &counter).unwrap();
        assert_eq!(next, name(3));

        // Anything else that keeps a socket from being made is an error,
        // not something to try again.
        let nowhere = dir.join("not-there");
        let err = bind_unused(&nowhere, &counter).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
