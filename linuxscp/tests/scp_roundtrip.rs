//! The SCP protocol end to end against a local sshd (see
//! scripts/test-server.sh): one login shared by a pool of remote shells,
//! file management through them, transfers through the server's scp, and
//! the same again as root through the test server's fake `su`.
//!
//! Run with:
//!   ./scripts/test-server.sh start
//!   cargo test -p linuxscp --test scp_roundtrip -- --ignored --test-threads=1

use std::sync::{Arc, Mutex};
use std::time::Duration;

use linuxscp::types::{
    Backend, ConflictDecision, ConnectSpec, Elevation, Event, PromptKind, Protocol, SessionId,
    TransferAction, TransferRequest, TransferSnapshot, TransferState,
};
use linuxscp::{fsops, sessions, ssh, transfers};

const TEST_DIR: &str = "/tmp/linuxscp-test";
/// What the test server's fake `su` accepts.
const SU_PASSWORD: &str = "secret123";
/// Ports on which the test server allows only so many sessions on one
/// connection: fewer than an SCP session would like shells.
const FEW_SESSIONS: [(u16, usize); 2] = [(2297, 1), (2298, 2)];

fn test_spec() -> ConnectSpec {
    let mut spec = ConnectSpec::new("testbox");
    spec.protocol = Protocol::Scp;
    spec.extra_ssh_args = vec![
        "-F".into(),
        format!("{TEST_DIR}/home/.ssh/config"),
        "-o".into(),
        "StrictHostKeyChecking=accept-new".into(),
    ];
    spec
}

/// A connected session whose prompts answer themselves.
struct Session {
    id: SessionId,
    remote: Backend,
    home: String,
    events_tx: async_channel::Sender<Event>,
    /// Everything but the prompts.
    events_rx: async_channel::Receiver<Event>,
    /// The password prompts that came up, in order.
    prompts: Arc<Mutex<Vec<String>>>,
}

/// An event channel on which host-key questions are answered with yes and
/// password prompts with `password`. What else arrives is passed on.
fn answering(
    password: &'static str,
) -> (
    async_channel::Sender<Event>,
    async_channel::Receiver<Event>,
    Arc<Mutex<Vec<String>>>,
) {
    let (events_tx, raw_rx) = async_channel::unbounded::<Event>();
    let (passed_tx, events_rx) = async_channel::unbounded::<Event>();
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let seen = prompts.clone();
    tokio::spawn(async move {
        while let Ok(event) = raw_rx.recv().await {
            match event {
                Event::Prompt(prompt) => {
                    let answer = match prompt.kind {
                        PromptKind::YesNo => "yes",
                        PromptKind::Secret => {
                            seen.lock().unwrap().push(prompt.prompt.clone());
                            password
                        }
                    };
                    let _ = prompt.reply.send(Some(answer.into()));
                }
                other => {
                    let _ = passed_tx.send(other).await;
                }
            }
        }
    });
    (events_tx, events_rx, prompts)
}

async fn connect(id: SessionId, spec: ConnectSpec) -> Session {
    let (events_tx, events_rx, prompts) = answering(SU_PASSWORD);
    let conn = ssh::connect::connect(id, spec, events_tx.clone())
        .await
        .expect("connect failed");
    sessions::register(
        id,
        sessions::SessionHandle::new(conn.remote.clone(), conn.cancel.clone(), "testbox".into()),
    );
    Session {
        id,
        remote: Backend::Remote(id),
        home: conn.initial_dir,
        events_tx,
        events_rx,
        prompts,
    }
}

impl Session {
    fn start(&self, request: TransferRequest) -> u64 {
        transfers::start(request, self.events_tx.clone())
    }

    /// The terminal snapshot of the next transfer to end. Conflicts are
    /// answered with `decision` and returned alongside.
    async fn finished(&self, decision: ConflictDecision) -> (TransferSnapshot, Vec<bool>) {
        let mut offered_resume = Vec::new();
        loop {
            match self.events_rx.recv().await.expect("event stream ended") {
                Event::Conflict(conflict) => {
                    offered_resume.push(conflict.can_resume);
                    let _ = conflict.reply.send(decision);
                }
                Event::TransferUpdate(snap) if snap.state.is_terminal() => {
                    return (snap, offered_resume);
                }
                _ => {}
            }
        }
    }

    async fn done(&self) {
        let (snap, _) = self.finished(ConflictDecision::Overwrite).await;
        assert_eq!(snap.state, TransferState::Done, "{:?}", snap.error);
    }

    async fn upload(&self, local: &str, remote_dir: &str) {
        let entry = fsops::stat(Backend::Local, local).await.unwrap();
        self.start(copy(Backend::Local, self.remote, vec![entry], remote_dir));
        self.done().await;
    }

    async fn download(&self, remote: &str, local_dir: &str) {
        let entry = fsops::stat(self.remote, remote).await.unwrap();
        self.start(copy(self.remote, Backend::Local, vec![entry], local_dir));
        self.done().await;
    }
}

fn copy(
    src_backend: Backend,
    dst_backend: Backend,
    items: Vec<linuxscp::types::FsEntry>,
    dst_dir: &str,
) -> TransferRequest {
    TransferRequest {
        src_backend,
        dst_backend,
        items,
        dst_dir: dst_dir.to_owned(),
        move_src: false,
        overwrite: false,
        overwrite_in_place: false,
    }
}

/// A fresh, empty directory under the test dir. The sshd is this machine,
/// so the tests can look at "remote" files directly.
fn scratch(name: &str) -> String {
    let dir = format!("{TEST_DIR}/{name}");
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The root password of the test server changed, for as long as this is
/// kept: its fake `su` takes the one in this file over its usual one.
struct ChangedRootPassword(String);

impl ChangedRootPassword {
    fn to(password: &str) -> Self {
        let file = format!("{TEST_DIR}/bin/su.password");
        std::fs::write(&file, password).unwrap();
        Self(file)
    }
}

impl Drop for ChangedRootPassword {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// End every remote shell an SCP session has on the test server, as its
/// administrator might, and wait for the ssh processes this one reached
/// them through to have noticed.
async fn end_remote_shells() {
    let killed = std::process::Command::new("pkill")
        .args(["-f", "^/bin/sh -c .*echo LSCP_READY"])
        .status()
        .expect("running pkill");
    assert!(killed.success(), "found no remote shell to end");
    // A shell's ssh is the one that names the control socket first.
    let clients = format!("^ssh -S .*/mux-{}-", std::process::id());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let running = std::process::Command::new("pgrep")
            .args(["-f", &clients])
            .status()
            .expect("running pgrep");
        if !running.success() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "an ssh outlived its remote shell"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// How many sessions the test server has refused to open so far, going by
/// its log.
fn sessions_refused() -> usize {
    let log = std::fs::read_to_string(format!("{TEST_DIR}/sshd/log")).unwrap_or_default();
    log.matches("no more sessions").count()
}

/// Bytes whose value depends on where they are, so that data landing in
/// the wrong place cannot go unnoticed.
fn pattern(len: usize) -> Vec<u8> {
    (0..len as u64)
        .map(|i| (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8)
        .collect()
}

/// Every byte value, and the sequences an ssh client with a terminal acts
/// on when they start a line: `~.` disconnects, `~~` sends one tilde.
fn awkward_bytes() -> Vec<u8> {
    let mut bytes: Vec<u8> = (0..=255u8).cycle().take(128 * 1024).collect();
    bytes.extend_from_slice(b"\n~.dot\n~~tilde\r~Bbreak\n\x04\x03\x1a\x11\x13");
    bytes
}

fn me() -> String {
    let output = std::process::Command::new("id")
        .arg("-un")
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_files_and_transfers() {
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let session = connect(1, test_spec()).await;
        let remote = session.remote;

        // The session opens in the home directory, and can list it.
        let home = std::fs::canonicalize(std::env::var("HOME").unwrap()).unwrap();
        assert_eq!(session.home, home.to_string_lossy());
        assert_eq!(fsops::home_dir(remote).await.unwrap(), session.home);
        let listing = fsops::list_dir(remote, TEST_DIR)
            .await
            .expect("list failed");
        assert!(listing.iter().any(|e| e.name == "home" && e.is_dir));

        // Upload, bigger than the engine's `.filepart` threshold.
        let src = scratch("scp-src");
        let dst = scratch("scp-dst");
        let down = scratch("scp-down");
        let payload = pattern(4 * 1024 * 1024 + 123);
        std::fs::write(format!("{src}/big.bin"), &payload).unwrap();
        session.upload(&format!("{src}/big.bin"), &dst).await;
        assert!(std::fs::read(format!("{dst}/big.bin")).unwrap() == payload);
        assert!(
            !std::path::Path::new(&format!("{dst}/big.bin{}", transfers::PART_SUFFIX)).exists(),
            ".filepart should be renamed away"
        );

        // ...and back down.
        session.download(&format!("{dst}/big.bin"), &down).await;
        assert!(std::fs::read(format!("{down}/big.bin")).unwrap() == payload);

        // Small files skip the staging, and may be empty.
        std::fs::write(format!("{src}/small.txt"), b"hello").unwrap();
        std::fs::write(format!("{src}/empty"), b"").unwrap();
        session.upload(&format!("{src}/small.txt"), &dst).await;
        session.upload(&format!("{src}/empty"), &dst).await;
        assert_eq!(std::fs::read(format!("{dst}/small.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(format!("{dst}/empty")).unwrap(), b"");
        session.download(&format!("{dst}/empty"), &down).await;
        assert_eq!(std::fs::read(format!("{down}/empty")).unwrap(), b"");

        // Remote file management: mkdir, rename, chmod, delete.
        let tree = format!("{dst}/nested/deep");
        fsops::mkdir_all(remote, &tree).await.unwrap();
        assert!(fsops::exists(remote, &tree).await);
        fsops::rename(remote, &tree, &format!("{dst}/nested/renamed"))
            .await
            .unwrap();
        assert!(std::path::Path::new(&format!("{dst}/nested/renamed")).is_dir());
        fsops::chmod(remote, &format!("{dst}/big.bin"), 0o600)
            .await
            .unwrap();
        let meta = fsops::stat(remote, &format!("{dst}/big.bin"))
            .await
            .unwrap();
        assert_eq!((meta.mode, meta.size), (Some(0o600), payload.len() as u64));
        assert!(!meta.is_dir && !meta.is_symlink);
        let modified = std::fs::metadata(format!("{dst}/big.bin"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        assert_eq!(meta.mtime, Some(modified));

        // A rename does not replace what is in its way, file or directory.
        let err = fsops::rename(
            remote,
            &format!("{dst}/small.txt"),
            &format!("{dst}/big.bin"),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("already exists"), "{err:#}");
        assert!(
            fsops::rename(
                remote,
                &format!("{dst}/small.txt"),
                &format!("{dst}/nested")
            )
            .await
            .is_err()
        );
        assert_eq!(std::fs::read(format!("{dst}/small.txt")).unwrap(), b"hello");
        assert_eq!(
            std::fs::metadata(format!("{dst}/big.bin")).unwrap().len(),
            payload.len() as u64
        );

        // Directories keep exactly the mode asked for, special bits too.
        std::fs::create_dir(format!("{dst}/setgid")).unwrap();
        fsops::chmod(remote, &format!("{dst}/setgid"), 0o2775)
            .await
            .unwrap();
        let mode = |path: String| async move { fsops::stat(remote, &path).await.unwrap().mode };
        assert_eq!(mode(format!("{dst}/setgid")).await, Some(0o2775));
        fsops::chmod(remote, &format!("{dst}/setgid"), 0o755)
            .await
            .unwrap();
        assert_eq!(mode(format!("{dst}/setgid")).await, Some(0o755));

        let nested = fsops::stat(remote, &format!("{dst}/nested")).await.unwrap();
        assert!(nested.is_dir);
        fsops::delete(remote, &nested).await.unwrap();
        assert!(!fsops::exists(remote, &format!("{dst}/nested")).await);

        // Symbolic links: made, listed with where they point, and followed
        // far enough to say which of them a pane can open.
        fsops::symlink(remote, &format!("{dst}/big-link"), "big.bin")
            .await
            .unwrap();
        fsops::symlink(remote, &format!("{dst}/dir-link"), "setgid")
            .await
            .unwrap();
        fsops::symlink(remote, &format!("{dst}/dangling"), "nowhere")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_link(format!("{dst}/big-link"))
                .unwrap()
                .to_string_lossy(),
            "big.bin"
        );
        // Not through a link that is already there, even one to a directory.
        assert!(
            fsops::symlink(remote, &format!("{dst}/dir-link"), "big.bin")
                .await
                .is_err()
        );
        assert!(!std::path::Path::new(&format!("{dst}/setgid/big.bin")).exists());
        assert_eq!(
            fsops::read_link(remote, &format!("{dst}/dir-link"))
                .await
                .unwrap(),
            "setgid"
        );

        let listed = fsops::list_dir(remote, &dst).await.unwrap();
        let entry = |name: &str| listed.iter().find(|e| e.name == name).unwrap();
        let link = entry("big-link");
        assert!(link.is_symlink && !link.is_dir);
        assert_eq!(link.link_target.as_deref(), Some("big.bin"));
        assert_eq!(link.path, format!("{dst}/big-link"));
        let dir_link = entry("dir-link");
        assert!(dir_link.is_symlink && dir_link.is_dir);
        let dangling = entry("dangling");
        assert!(dangling.is_symlink && !dangling.is_dir);
        assert!(entry("setgid").is_dir && !entry("setgid").is_symlink);
        assert!(!listed.iter().any(|e| e.name == "." || e.name == ".."));

        // A directory reached through a link is listed, not the link.
        let through_link = fsops::list_dir(remote, &format!("{dst}/dir-link"))
            .await
            .unwrap();
        assert!(through_link.is_empty());
        assert_eq!(
            fsops::canonicalize(remote, &format!("{dst}/dir-link"))
                .await
                .unwrap(),
            format!("{dst}/setgid")
        );

        // Listings resolve numeric ids to names via /etc/passwd.
        let me = me();
        assert_eq!(entry("big.bin").owner.as_deref(), Some(me.as_str()));

        // Recursive disk usage sees the uploaded file.
        let usage = fsops::disk_usage(remote, &listed).await.unwrap();
        assert!(usage.bytes >= payload.len() as u64);

        // Properties plumbing: resolve our own name to ids, then apply a
        // recursive mode + owner change to a small tree.
        let my_group = {
            let output = std::process::Command::new("id")
                .arg("-gn")
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let (uid, gid) = fsops::resolve_ids(remote, Some(me.clone()), Some(my_group))
            .await
            .expect("resolving own user/group failed");
        assert!(uid.is_some() && gid.is_some());
        let attr_root = format!("{dst}/attrs/inner");
        fsops::mkdir_all(remote, &attr_root).await.unwrap();
        std::fs::write(format!("{attr_root}/leaf.txt"), b"x").unwrap();
        let root_entry = fsops::stat(remote, &format!("{dst}/attrs")).await.unwrap();
        let changes = fsops::AttrChanges {
            mode: Some(0o640),
            uid,
            gid,
            add_x_dirs: true,
        };
        let changed = fsops::apply_attrs(remote, &[root_entry], &changes, true, None)
            .await
            .expect("apply_attrs failed");
        assert_eq!(changed, 3, "attrs + inner + leaf.txt");
        assert_eq!(mode(attr_root.clone()).await, Some(0o750));
        assert_eq!(mode(format!("{attr_root}/leaf.txt")).await, Some(0o640));

        // Errors are the server's own words.
        let err = fsops::list_dir(remote, &format!("{dst}/no-such-dir"))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("No such file"), "{err:#}");
        let err = fsops::mkdir(remote, &format!("{dst}/big.bin"))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("exists"), "{err:#}");
        assert!(!fsops::exists(remote, &format!("{dst}/no-such-file")).await);

        sessions::close(session.id);
    });
}

/// File names that a shell command line has to be careful with, through
/// every kind of operation.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_awkward_names() {
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let session = connect(2, test_spec()).await;
        let remote = session.remote;
        let src = scratch("scp-names-src");
        let dst = scratch("scp-names-dst/it's a \"dir\" $HOME `id` *");
        let down = scratch("scp-names-down");

        let names = [
            " leading space",
            "trailing space ",
            "two  spaces",
            "-dash",
            "--",
            "quote'single",
            "quote\"double",
            "back\\slash",
            "dollar $HOME $(id) `id`",
            "glob * ? [a]",
            "semi; colon & pipe | redirect > x",
            "arrow -> fake",
            "tilde ~",
            "hash #",
            "bang !",
            "tab\there",
            "café 中文.txt",
        ];
        for (index, name) in names.iter().enumerate() {
            std::fs::write(format!("{src}/{name}"), format!("contents {index}")).unwrap();
        }
        let entries = fsops::list_dir(Backend::Local, &src).await.unwrap();
        session.start(copy(Backend::Local, remote, entries, &dst));
        session.done().await;

        // Every name arrives as it is, and lists as it is.
        let mut listed: Vec<String> = fsops::list_dir(remote, &dst)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        listed.sort();
        let mut expected: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        expected.sort();
        assert_eq!(listed, expected);
        for (index, name) in names.iter().enumerate() {
            assert_eq!(
                std::fs::read_to_string(format!("{dst}/{name}")).unwrap(),
                format!("contents {index}"),
                "{name:?}"
            );
        }

        // Each one through stat, chmod, rename, download and delete.
        for name in names {
            let path = format!("{dst}/{name}");
            let moved = format!("{dst}/moved {name}");
            let entry = fsops::stat(remote, &path).await.unwrap();
            assert_eq!(entry.name, name);
            fsops::chmod(remote, &path, 0o640).await.unwrap();
            fsops::rename(remote, &path, &moved).await.unwrap();
            let entry = fsops::stat(remote, &moved).await.unwrap();
            assert_eq!(entry.mode, Some(0o640), "{name:?}");
            session.start(copy(remote, Backend::Local, vec![entry.clone()], &down));
            session.done().await;
            assert!(std::path::Path::new(&format!("{down}/moved {name}")).is_file());
            fsops::delete(remote, &entry).await.unwrap();
            assert!(!std::path::Path::new(&moved).exists(), "{name:?}");
        }
        assert!(fsops::list_dir(remote, &dst).await.unwrap().is_empty());

        // A name with a line break is shown for what it is (GNU ls can say)
        // and refused by anything that would have to put it in a command.
        std::fs::write(format!("{dst}/line\nbreak"), b"x").unwrap();
        std::os::unix::fs::symlink(&down, format!("{dst}/link\nbreak")).unwrap();
        std::fs::write(format!("{dst}/plain"), b"y").unwrap();
        let listed = fsops::list_dir(remote, &dst).await.unwrap();
        let mut names: Vec<&str> = listed.iter().map(|e| e.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["line\nbreak", "link\nbreak", "plain"]);
        let err = fsops::stat(remote, &format!("{dst}/line\nbreak"))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("line break"), "{err:#}");
        // The shell that refused is none the worse for it.
        assert!(fsops::exists(remote, &format!("{dst}/plain")).await);

        sessions::close(session.id);
    });
}

/// SCP cannot continue a file, so nothing is offered or attempted that
/// would need it to.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_transfers_start_over() {
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let session = connect(3, test_spec()).await;
        let remote = session.remote;
        let src = scratch("scp-over-src");
        let dst = scratch("scp-over-dst");
        let down = scratch("scp-over-down");
        let payload = pattern(3 * 1024 * 1024);
        std::fs::write(format!("{src}/big.bin"), &payload).unwrap();
        let part = format!("{dst}/big.bin{}", transfers::PART_SUFFIX);

        // A partial file left behind, whose contents are not the file's
        // beginning: continuing from it would show.
        std::fs::write(&part, vec![0xAA; 1024 * 1024]).unwrap();
        session.upload(&format!("{src}/big.bin"), &dst).await;
        assert!(std::fs::read(format!("{dst}/big.bin")).unwrap() == payload);
        assert!(!std::path::Path::new(&part).exists());

        // The same for a download, where the partial file is local.
        let local_part = format!("{down}/big.bin{}", transfers::PART_SUFFIX);
        std::fs::write(&local_part, vec![0xAA; 1024 * 1024]).unwrap();
        session.download(&format!("{dst}/big.bin"), &down).await;
        assert!(std::fs::read(format!("{down}/big.bin")).unwrap() == payload);
        assert!(!std::path::Path::new(&local_part).exists());

        // A destination that exists is a conflict without a way to resume;
        // overwriting it replaces a longer file completely.
        std::fs::write(format!("{dst}/big.bin"), vec![0x55; payload.len() + 4096]).unwrap();
        let entry = fsops::stat(Backend::Local, &format!("{src}/big.bin"))
            .await
            .unwrap();
        session.start(copy(Backend::Local, remote, vec![entry.clone()], &dst));
        let (snap, offered_resume) = session.finished(ConflictDecision::Overwrite).await;
        assert_eq!(snap.state, TransferState::Done, "{:?}", snap.error);
        assert_eq!(offered_resume, [false]);
        assert!(std::fs::read(format!("{dst}/big.bin")).unwrap() == payload);

        // Answered with "resume" all the same, the file is replaced too.
        std::fs::write(format!("{dst}/big.bin"), b"shorter").unwrap();
        session.start(copy(Backend::Local, remote, vec![entry.clone()], &dst));
        let (snap, _) = session.finished(ConflictDecision::Resume).await;
        assert_eq!(snap.state, TransferState::Done, "{:?}", snap.error);
        assert!(std::fs::read(format!("{dst}/big.bin")).unwrap() == payload);

        // A cancelled upload takes its partial file with it, since nothing
        // could ever continue it, and the session carries on.
        let big = pattern(64 * 1024 * 1024);
        std::fs::write(format!("{src}/huge.bin"), &big).unwrap();
        let entry = fsops::stat(Backend::Local, &format!("{src}/huge.bin"))
            .await
            .unwrap();
        let part = format!("{dst}/huge.bin{}", transfers::PART_SUFFIX);
        let id = session.start(copy(Backend::Local, remote, vec![entry.clone()], &dst));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the upload never started"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        transfers::control(id, TransferAction::Cancel);
        let (snap, _) = session.finished(ConflictDecision::Overwrite).await;
        assert_eq!(snap.state, TransferState::Cancelled, "{:?}", snap.error);
        // The worker tidies up after the job has reported.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::path::Path::new(&part).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the partial file was left behind"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!std::path::Path::new(&format!("{dst}/huge.bin")).exists());

        // The next attempt goes through, on the same session.
        session.start(copy(Backend::Local, remote, vec![entry], &dst));
        session.done().await;
        assert!(std::fs::read(format!("{dst}/huge.bin")).unwrap() == big);
        let listed = fsops::list_dir(remote, &dst).await.unwrap();
        assert!(
            listed
                .iter()
                .any(|e| e.name == "huge.bin" && e.size == big.len() as u64)
        );

        sessions::close(session.id);
    });
}

/// scp has to be told a file's size before its first byte. That is the
/// size of the file as it is opened, whatever a listing said earlier.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_is_told_the_size_of_what_is_copied() {
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let session = connect(8, test_spec()).await;
        let remote = session.remote;
        let src = scratch("scp-size-src");
        let dst = scratch("scp-size-dst");

        // A local file that changed after it was listed.
        std::fs::write(format!("{src}/changed.txt"), b"short").unwrap();
        let stale = fsops::stat(Backend::Local, &format!("{src}/changed.txt"))
            .await
            .unwrap();
        std::fs::write(format!("{src}/changed.txt"), b"rather longer by now").unwrap();
        session.start(copy(Backend::Local, remote, vec![stale], &dst));
        session.done().await;
        assert_eq!(
            std::fs::read(format!("{dst}/changed.txt")).unwrap(),
            b"rather longer by now"
        );

        // A symbolic link lists with the size of the link, and copies as
        // the file it leads to: from one folder of the server to another...
        let target = pattern(700 * 1024);
        std::fs::write(format!("{dst}/target.bin"), &target).unwrap();
        std::os::unix::fs::symlink("target.bin", format!("{dst}/link.bin")).unwrap();
        let link_in = |listed: Vec<linuxscp::types::FsEntry>| {
            let link = listed.into_iter().find(|e| e.name == "link.bin").unwrap();
            assert!(link.is_symlink && link.size < 100, "{link:?}");
            link
        };
        let link = link_in(fsops::list_dir(remote, &dst).await.unwrap());
        let within = scratch("scp-size-within");
        session.start(copy(remote, remote, vec![link], &within));
        session.done().await;
        assert!(std::fs::read(format!("{within}/link.bin")).unwrap() == target);

        // ...and from an SFTP session, where the size has to be asked for.
        let mut spec = test_spec();
        spec.protocol = Protocol::Sftp;
        let sftp = connect(9, spec).await;
        let link = link_in(fsops::list_dir(sftp.remote, &dst).await.unwrap());
        let across = scratch("scp-size-across");
        session.start(copy(sftp.remote, remote, vec![link], &across));
        session.done().await;
        assert!(std::fs::read(format!("{across}/link.bin")).unwrap() == target);

        sessions::close(sftp.id);
        sessions::close(session.id);
    });
}

/// A tree of files moves through several shells at once while another one
/// keeps answering the pane.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_copies_in_parallel_while_browsing() {
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let session = connect(4, test_spec()).await;
        let remote = session.remote;
        let src = scratch("scp-tree-src");
        let dst = scratch("scp-tree-dst");
        let down = scratch("scp-tree-down");

        // Files big enough to be in flight together, in nested folders,
        // one of them empty.
        let mut expected = Vec::new();
        for dir in ["tree", "tree/a", "tree/a/b", "tree/empty dir"] {
            std::fs::create_dir_all(format!("{src}/{dir}")).unwrap();
        }
        for (index, name) in [
            "tree/1.bin",
            "tree/a/2.bin",
            "tree/a/3.bin",
            "tree/a/b/4.bin",
        ]
        .into_iter()
        .enumerate()
        {
            let bytes = pattern(8 * 1024 * 1024 + index);
            std::fs::write(format!("{src}/{name}"), &bytes).unwrap();
            expected.push((name, bytes));
        }
        for index in 0..40 {
            let name = format!("tree/a/small-{index:02}.txt");
            std::fs::write(format!("{src}/{name}"), format!("small {index}")).unwrap();
        }

        let entry = fsops::stat(Backend::Local, &format!("{src}/tree"))
            .await
            .unwrap();
        session.start(copy(Backend::Local, remote, vec![entry], &dst));

        // Listings keep coming back while the copy runs.
        let listings = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let browsing = tokio::spawn({
            let listings = listings.clone();
            async move {
                loop {
                    let listed = tokio::time::timeout(
                        Duration::from_secs(10),
                        fsops::list_dir(remote, TEST_DIR),
                    )
                    .await
                    .expect("a listing waited behind the transfer")
                    .expect("list failed");
                    assert!(listed.iter().any(|e| e.name == "home"));
                    listings.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        });
        let (snap, _) = session.finished(ConflictDecision::Overwrite).await;
        // Still listing when the copy was done, rather than stopped by a
        // listing that failed.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !browsing.is_finished(),
            "browsing failed during the transfer"
        );
        browsing.abort();
        assert_eq!(snap.state, TransferState::Done, "{:?}", snap.error);
        assert_eq!(snap.files_done, 44);
        assert!(
            listings.load(std::sync::atomic::Ordering::Relaxed) > 1,
            "no listing completed during the transfer"
        );

        for (name, bytes) in &expected {
            assert!(
                std::fs::read(format!("{dst}/{name}")).unwrap() == *bytes,
                "{name}"
            );
        }
        assert!(std::path::Path::new(&format!("{dst}/tree/empty dir")).is_dir());
        assert_eq!(
            std::fs::read_to_string(format!("{dst}/tree/a/small-39.txt")).unwrap(),
            "small 39"
        );

        // The whole tree back down again.
        let entry = fsops::stat(remote, &format!("{dst}/tree")).await.unwrap();
        session.start(copy(remote, Backend::Local, vec![entry], &down));
        let (snap, _) = session.finished(ConflictDecision::Overwrite).await;
        assert_eq!(snap.state, TransferState::Done, "{:?}", snap.error);
        assert_eq!(snap.files_done, 44);
        for (name, bytes) in &expected {
            assert!(
                std::fs::read(format!("{down}/{name}")).unwrap() == *bytes,
                "{name}"
            );
        }

        // And from one folder of the server to another, where every file
        // has both of its ends on this session.
        let copied = scratch("scp-tree-copy");
        let entry = fsops::stat(remote, &format!("{dst}/tree")).await.unwrap();
        session.start(copy(remote, remote, vec![entry], &copied));
        let (snap, _) = session.finished(ConflictDecision::Overwrite).await;
        assert_eq!(snap.state, TransferState::Done, "{:?}", snap.error);
        assert_eq!(snap.files_done, 44);
        for (name, bytes) in &expected {
            assert!(
                std::fs::read(format!("{copied}/{name}")).unwrap() == *bytes,
                "{name}"
            );
        }

        // A move takes the source away once everything has arrived.
        let moved = scratch("scp-tree-moved");
        let entry = fsops::stat(remote, &format!("{copied}/tree"))
            .await
            .unwrap();
        let mut request = copy(remote, Backend::Local, vec![entry], &moved);
        request.move_src = true;
        session.start(request);
        session.done().await;
        assert!(!std::path::Path::new(&format!("{copied}/tree")).exists());
        assert!(std::path::Path::new(&format!("{moved}/tree/a/b/4.bin")).is_file());

        sessions::close(session.id);
    });
}

/// Where the server allows fewer sessions on a connection than this side
/// would open shells (sshd's MaxSessions), the session works with the ones
/// it gets.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_makes_do_with_the_sessions_the_server_allows() {
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        for (index, (port, allowed)) in FEW_SESSIONS.into_iter().enumerate() {
            let refused_before = sessions_refused();
            let mut spec = test_spec();
            spec.port = Some(port);
            let session = connect(10 + index as u64, spec).await;
            let remote = session.remote;
            let src = scratch("scp-few-src");
            let dst = scratch("scp-few-dst");
            let down = scratch("scp-few-down");

            // More files at a time than there are shells for, while the
            // scan that finds them and a pane want one as well.
            std::fs::create_dir_all(format!("{src}/tree/sub")).unwrap();
            let mut expected = Vec::new();
            for index in 0..6 {
                let name = format!("tree/sub/{index}.bin");
                let bytes = pattern(2 * 1024 * 1024 + index);
                std::fs::write(format!("{src}/{name}"), &bytes).unwrap();
                expected.push((name, bytes));
            }
            for index in 0..12 {
                let name = format!("tree/small-{index:02}.txt");
                std::fs::write(format!("{src}/{name}"), format!("small {index}")).unwrap();
            }
            let entry = fsops::stat(Backend::Local, &format!("{src}/tree"))
                .await
                .unwrap();
            session.start(copy(Backend::Local, remote, vec![entry], &dst));
            let browsing = tokio::spawn(async move {
                loop {
                    let listed = fsops::list_dir(remote, TEST_DIR).await;
                    let listed = listed.expect("list failed");
                    assert!(listed.iter().any(|e| e.name == "home"));
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            let (snap, _) = session.finished(ConflictDecision::Overwrite).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(
                !browsing.is_finished(),
                "browsing failed with {allowed} session(s)"
            );
            browsing.abort();
            assert_eq!(snap.state, TransferState::Done, "{:?}", snap.error);
            assert_eq!(snap.files_done, 18);
            for (name, bytes) in &expected {
                assert!(
                    std::fs::read(format!("{dst}/{name}")).unwrap() == *bytes,
                    "{name}"
                );
            }
            // All of which is only worth something if the server did turn
            // a shell down.
            assert!(
                sessions_refused() > refused_before,
                "port {port} allowed every session it was asked for"
            );
            let entry = fsops::stat(remote, &format!("{dst}/tree")).await.unwrap();
            session.start(copy(remote, Backend::Local, vec![entry], &down));
            session.done().await;
            for (name, bytes) in &expected {
                assert!(
                    std::fs::read(format!("{down}/{name}")).unwrap() == *bytes,
                    "{name}"
                );
            }

            // A cancelled copy costs the shell it ran in, and the server
            // takes a moment to count that one as gone. What comes right
            // after must not find the session out of shells: tidying up
            // the partial file, a listing, the next copy.
            let big = pattern(48 * 1024 * 1024);
            std::fs::write(format!("{src}/huge.bin"), &big).unwrap();
            let entry = fsops::stat(Backend::Local, &format!("{src}/huge.bin"))
                .await
                .unwrap();
            let part = format!("{dst}/huge.bin{}", transfers::PART_SUFFIX);
            for round in 0..5 {
                let id = session.start(copy(Backend::Local, remote, vec![entry.clone()], &dst));
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0) == 0 {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the upload never started"
                    );
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                transfers::control(id, TransferAction::Cancel);
                let (snap, _) = session.finished(ConflictDecision::Overwrite).await;
                assert_eq!(snap.state, TransferState::Cancelled, "{:?}", snap.error);
                let listed = fsops::list_dir(remote, &dst).await;
                let listed = listed.unwrap_or_else(|err| {
                    panic!("round {round}, {allowed} session(s): listing after a cancel: {err:#}")
                });
                assert!(listed.iter().any(|e| e.name == "tree"));
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while std::path::Path::new(&part).exists() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "round {round}, {allowed} session(s): the partial file was left behind"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            session.start(copy(Backend::Local, remote, vec![entry], &dst));
            session.done().await;
            assert!(std::fs::read(format!("{dst}/huge.bin")).unwrap() == big);

            // A copy from one folder of the server to another has both
            // of its ends on this session, and so needs two shells.
            let copied = scratch("scp-few-copy");
            let entry = fsops::stat(remote, &format!("{dst}/tree")).await.unwrap();
            session.start(copy(remote, remote, vec![entry], &copied));
            let (snap, _) = session.finished(ConflictDecision::Overwrite).await;
            if allowed >= 2 {
                assert_eq!(snap.state, TransferState::Done, "{:?}", snap.error);
                for (name, bytes) in &expected {
                    assert!(
                        std::fs::read(format!("{copied}/{name}")).unwrap() == *bytes,
                        "{name}"
                    );
                }
            } else {
                assert_eq!(snap.state, TransferState::Failed);
                let error = snap.error.unwrap_or_default();
                assert!(error.contains("one remote shell at a time"), "{error}");
            }
            // Which leaves the session as useful as it was.
            assert!(fsops::exists(remote, &format!("{dst}/huge.bin")).await);

            sessions::close(session.id);
        }
    });
}

/// The same work as root, through the test server's fake `su`: the shells
/// run on a terminal there, which must not touch a byte of what passes.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_as_root_through_su() {
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let mut spec = test_spec();
        spec.elevation = Elevation::Su;
        let session = connect(5, spec).await;
        let remote = session.remote;
        let src = scratch("scp-su-src");
        let dst = scratch("scp-su-dst");
        let down = scratch("scp-su-down");

        // File management works as it does without a terminal in between.
        let listing = fsops::list_dir(remote, TEST_DIR).await.unwrap();
        assert!(listing.iter().any(|e| e.name == "scp-su-dst" && e.is_dir));
        fsops::mkdir_all(remote, &format!("{dst}/a dir/inner"))
            .await
            .unwrap();
        fsops::symlink(remote, &format!("{dst}/link"), "a dir")
            .await
            .unwrap();
        let listed = fsops::list_dir(remote, &dst).await.unwrap();
        let link = listed.iter().find(|e| e.name == "link").unwrap();
        assert!(link.is_symlink && link.is_dir);
        assert_eq!(link.link_target.as_deref(), Some("a dir"));
        assert_eq!(listed.len(), 2);
        let err = fsops::list_dir(remote, &format!("{dst}/missing"))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("No such file"), "{err:#}");

        // Every byte value both ways, with what a terminal or an ssh client
        // attached to one would act on.
        let payload = awkward_bytes();
        std::fs::write(format!("{src}/awkward.bin"), &payload).unwrap();
        session.upload(&format!("{src}/awkward.bin"), &dst).await;
        assert!(
            std::fs::read(format!("{dst}/awkward.bin")).unwrap() == payload,
            "the terminal changed what was uploaded"
        );
        session.download(&format!("{dst}/awkward.bin"), &down).await;
        assert!(
            std::fs::read(format!("{down}/awkward.bin")).unwrap() == payload,
            "the terminal changed what was downloaded"
        );

        // Several files at once need several shells, each of which had to
        // get past su. Its password was asked for once.
        let mut entries = Vec::new();
        for index in 0..4 {
            let bytes = pattern(6 * 1024 * 1024 + index);
            std::fs::write(format!("{src}/{index}.bin"), &bytes).unwrap();
            entries.push(
                fsops::stat(Backend::Local, &format!("{src}/{index}.bin"))
                    .await
                    .unwrap(),
            );
        }
        session.start(copy(Backend::Local, remote, entries, &dst));
        session.done().await;
        for index in 0..4 {
            assert!(
                std::fs::read(format!("{dst}/{index}.bin")).unwrap()
                    == pattern(6 * 1024 * 1024 + index)
            );
        }
        let prompts = session.prompts.lock().unwrap().clone();
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert!(prompts[0].contains("root password"), "{prompts:?}");

        // Cancelling a transfer costs the shells it had; the session goes
        // on with new ones, still without asking again.
        let big = pattern(48 * 1024 * 1024);
        std::fs::write(format!("{src}/huge.bin"), &big).unwrap();
        let entry = fsops::stat(Backend::Local, &format!("{src}/huge.bin"))
            .await
            .unwrap();
        let part = format!("{dst}/huge.bin{}", transfers::PART_SUFFIX);
        let id = session.start(copy(Backend::Local, remote, vec![entry.clone()], &dst));
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the upload never started"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        transfers::control(id, TransferAction::Cancel);
        let (snap, _) = session.finished(ConflictDecision::Overwrite).await;
        assert_eq!(snap.state, TransferState::Cancelled, "{:?}", snap.error);
        session.start(copy(Backend::Local, remote, vec![entry], &dst));
        session.done().await;
        assert!(std::fs::read(format!("{dst}/huge.bin")).unwrap() == big);
        assert_eq!(session.prompts.lock().unwrap().len(), 1);

        sessions::close(session.id);
    });
}

/// The root password is kept for the shells that come after the first.
/// Once it no longer gets one past su it is dropped rather than tried
/// again, since wrong passwords are what accounts get locked for: the
/// user is asked, and what works then is what is kept from there on.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_does_not_repeat_a_root_password_that_stopped_working() {
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let mut spec = test_spec();
        spec.elevation = Elevation::Su;
        let session = connect(12, spec).await;
        let remote = session.remote;
        let asked = || session.prompts.lock().unwrap().len();
        let list = || async {
            fsops::list_dir(remote, TEST_DIR)
                .await
                .map(|listed| listed.iter().any(|e| e.name == "home"))
                .map_err(|err| format!("{err:#}"))
        };
        assert_eq!(asked(), 1);

        // A shell that ended on the server is replaced when one is next
        // needed, and gets past su without the user.
        end_remote_shells().await;
        assert_eq!(list().await, Ok(true));
        assert_eq!(asked(), 1);

        // Not so once the password has changed. The one remembered is
        // tried, since nothing says it is wrong until su does...
        let changed = ChangedRootPassword::to("another one");
        end_remote_shells().await;
        let err = list().await.unwrap_err();
        assert!(err.contains("su: Authentication failure"), "{err}");
        assert_eq!(asked(), 1);
        // ...but only that once. From here on the user is asked, who in
        // this test goes on giving the old one.
        for prompts in [2, 3] {
            let err = list().await.unwrap_err();
            assert!(err.contains("su: Authentication failure"), "{err}");
            assert_eq!(asked(), prompts);
        }

        // An answer that su accepts is the one remembered again.
        drop(changed);
        assert_eq!(list().await, Ok(true));
        assert_eq!(asked(), 4);
        end_remote_shells().await;
        assert_eq!(list().await, Ok(true));
        assert_eq!(asked(), 4);

        sessions::close(session.id);
    });
}

/// A wrong su password must fail the connection cleanly, not hang.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_su_wrong_password() {
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let (events_tx, _events_rx, prompts) = answering("wrong");
        let mut spec = test_spec();
        spec.elevation = Elevation::Su;
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            ssh::connect::connect(6, spec, events_tx),
        )
        .await
        .expect("connect hung on a wrong password");
        assert!(result.is_err(), "connect should fail with a wrong password");
        assert!(!prompts.lock().unwrap().is_empty());
    });
}

/// A user's ssh config may hold what they want of their own sessions with
/// a host: a command to run there, a terminal, a shared connection, port
/// forwardings. A session's shells are to have none of it.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_is_not_put_off_by_the_users_ssh_config() {
    use std::os::unix::fs::PermissionsExt;

    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let config = std::fs::read_to_string(format!("{TEST_DIR}/home/.ssh/config")).unwrap();
        let theirs = format!(
            "Host testbox\n  \
             RemoteCommand echo from the config\n  \
             RequestTTY yes\n  \
             ControlMaster auto\n  \
             ControlPath {TEST_DIR}/home/.ssh/shared-%C\n  \
             LocalForward {TEST_DIR}/home/.ssh/forwarded.sock 127.0.0.1:2299\n  \
             StreamLocalBindUnlink yes\n  \
             ExitOnForwardFailure yes\n"
        );
        let busy = config.replacen("Host testbox\n", &theirs, 1);
        assert_ne!(busy, config);
        let path = format!("{TEST_DIR}/home/.ssh/config-busy");
        std::fs::write(&path, busy).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let src = scratch("scp-config-src");
        let payload = awkward_bytes();
        std::fs::write(format!("{src}/file.bin"), &payload).unwrap();
        for (id, elevation) in [(15, Elevation::None), (16, Elevation::Su)] {
            let mut spec = test_spec();
            spec.extra_ssh_args[1] = path.clone();
            spec.elevation = elevation;
            let session = connect(id, spec).await;
            let dst = scratch("scp-config-dst");
            let down = scratch("scp-config-down");
            session.upload(&format!("{src}/file.bin"), &dst).await;
            session.download(&format!("{dst}/file.bin"), &down).await;
            assert!(std::fs::read(format!("{down}/file.bin")).unwrap() == payload);
            sessions::close(session.id);
        }
    });
}

/// Set for the process that [`leave_with_sessions_open`] is meant for.
const LEAVE: &str = "LINUXSCP_TEST_LEAVE";

/// Stands in for the app going away with sessions open. Run by the test
/// below in a process of its own, which it leaves without closing them.
#[test]
#[ignore = "run by scp_logins_do_not_outlive_the_process"]
fn leave_with_sessions_open() {
    if std::env::var_os(LEAVE).is_none() {
        return;
    }
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let plain = connect(13, test_spec()).await;
        let mut spec = test_spec();
        spec.elevation = Elevation::Su;
        let root = connect(14, spec).await;
        for session in [&plain, &root] {
            assert!(fsops::exists(session.remote, TEST_DIR).await);
        }
    });
    // Nothing was closed, and nothing gets to run on the way out.
    std::process::exit(0);
}

/// A process that goes away with SCP sessions open (the app quitting,
/// crashing, being killed) does not leave their logins behind. Nothing
/// else would ever end those ssh processes, or the shells they keep
/// running on the server, root's among them.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_logins_do_not_outlive_the_process() {
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "leave_with_sessions_open"])
        .env(LEAVE, "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    assert!(
        child.wait().unwrap().success(),
        "the sessions were never open"
    );

    // What that process left: the ssh processes on a control socket named
    // after it, and remote shells, none of which are anyone else's now.
    let running = |pattern: &str| {
        let found = std::process::Command::new("pgrep")
            .args(["-a", "-f", pattern])
            .output()
            .expect("running pgrep");
        String::from_utf8_lossy(&found.stdout).into_owned()
    };
    let left =
        || running(&format!("ssh .*-S .*/mux-{pid}-")) + &running("^/bin/sh -c .*echo LSCP_READY");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !left().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "left running:\n{}",
            left()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The connection going away is reported as the session closing, and what
/// the session was asked to do after that fails instead of waiting.
#[test]
#[ignore = "requires the local test sshd from scripts/test-server.sh"]
fn scp_reports_a_lost_connection() {
    let rt = linuxscp::runtime::runtime();
    rt.block_on(async {
        let session = connect(7, test_spec()).await;
        assert!(fsops::exists(session.remote, TEST_DIR).await);

        // The session's login is the ssh process holding a control socket
        // named after this process.
        let pattern = format!("ssh .*-S .*/mux-{}-", std::process::id());
        let killed = std::process::Command::new("pkill")
            .args(["-f", &pattern])
            .status()
            .expect("running pkill");
        assert!(killed.success(), "found no ssh to kill for {pattern}");

        let closed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Event::SessionClosed { id, reason } = session.events_rx.recv().await.unwrap()
                {
                    return (id, reason);
                }
            }
        })
        .await
        .expect("the lost connection was not reported");
        assert_eq!(closed.0, session.id);
        assert!(!closed.1.is_empty());

        let listing = tokio::time::timeout(
            Duration::from_secs(10),
            fsops::list_dir(session.remote, TEST_DIR),
        )
        .await
        .expect("a listing waited on a session that is gone");
        assert!(listing.is_err());
        sessions::forget(session.id);
    });
}
