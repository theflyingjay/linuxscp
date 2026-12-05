//! Ending an ssh process that would otherwise outlive this program.
//!
//! An ssh that this program talks to through a pipe ends by itself when
//! the program goes away: its input closes, and it exits. Two kinds do
//! not. One that was given a terminal (`-tt`, for sudo and su) passes the
//! end of its input on and stays, and with it whatever runs as root on
//! the other side. And the master of a shared connection (see
//! [`super::mux`]) has no input to see closing at all.
//!
//! Left alone, either would hold its login open until the server hung up.

use std::process::Stdio;

use anyhow::Context;
use tokio::process::{Child, Command};

use crate::tr;

/// Ends the ssh process it is tied to once this program is gone,
/// whichever way it goes: quitting with the session open, a crash, a kill.
///
/// A small shell reads from a pipe that this program holds the other end
/// of and never writes to. The pipe closing is the program going away,
/// and the shell then ends ssh.
pub(crate) struct Lifeline {
    watcher: Child,
}

/// Reads until the other end of its input is gone, then ends process `$1`.
const WATCH: &str = r#"while IFS= read -r line; do :; done; kill "$1" 2>/dev/null"#;

impl Lifeline {
    pub(crate) fn tie(ssh: &Child) -> anyhow::Result<Self> {
        let pid = ssh.id().expect("a child not yet waited for has its id");
        let watcher = Command::new("/bin/sh")
            .args(["-c", WATCH, "sh", &pid.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| tr!("starting {}", "/bin/sh"))?;
        Ok(Self { watcher })
    }
}

impl Drop for Lifeline {
    /// Let go of ssh, which is from here on for whoever dropped this to
    /// end. That is to be done before ssh is waited for, or right after it
    /// has exited: once it is gone, its process id may become another's.
    fn drop(&mut self) {
        // Stopped before its input closes along with it, so that it never
        // acts on that.
        let _ = self.watcher.start_kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A process to stand in for an ssh that would run on and on.
    fn stand_in() -> Child {
        Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .expect("running sleep")
    }

    #[tokio::test]
    async fn a_lifeline_ends_what_would_outlive_this_process() {
        // All that this process going away amounts to, for the lifeline,
        // is its end of the pipe closing.
        let mut ssh = stand_in();
        let mut lifeline = Lifeline::tie(&ssh).unwrap();
        drop(lifeline.watcher.stdin.take());
        let status = tokio::time::timeout(Duration::from_secs(10), ssh.wait())
            .await
            .expect("left running")
            .unwrap();
        assert!(!status.success(), "{status}");

        // One that is let go of is another matter: by then ssh has been
        // dealt with, and is not for the lifeline to end.
        let mut ssh = stand_in();
        drop(Lifeline::tie(&ssh).unwrap());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(ssh.try_wait().unwrap().is_none());
    }
}
