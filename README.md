<div align="center">

<img src="data/io.github.theflyingjay.LinuxSCP.png" width="128" alt="LinuxSCP icon">

# LinuxSCP

**A commander-style SFTP client for GNOME — a WinSCP for Linux.**

Free and open source. Built for people switching from Windows to Linux.

[![Debian and Ubuntu: .deb](https://img.shields.io/badge/Debian%20%2F%20Ubuntu-.deb-2ea44f?style=for-the-badge&logo=debian&logoColor=white)](#install)
[![Fedora and RHEL: .rpm](https://img.shields.io/badge/Fedora%20%2F%20RHEL-.rpm-2ea44f?style=for-the-badge&logo=fedora&logoColor=white)](#install)
[![openSUSE: .rpm](https://img.shields.io/badge/openSUSE-.rpm-2ea44f?style=for-the-badge&logo=opensuse&logoColor=white)](#install)
[![Arch Linux: package](https://img.shields.io/badge/Arch-package-2ea44f?style=for-the-badge&logo=archlinux&logoColor=white)](#install)
[![Any other Linux: Flatpak](https://img.shields.io/badge/Any%20Linux-Flatpak-2ea44f?style=for-the-badge&logo=flatpak&logoColor=white)](#install)
[![macOS, beta: disk image](https://img.shields.io/badge/macOS%20(beta)-.dmg-2ea44f?style=for-the-badge&logo=apple&logoColor=white)](#install)

[![Latest release](https://img.shields.io/github/v/release/theflyingjay/linuxscp?style=flat-square&label=latest%20release)](https://github.com/theflyingjay/linuxscp/releases/latest)
[![Website](https://img.shields.io/badge/website-theflyingjay.github.io%2Flinuxscp-blue?style=flat-square)](https://theflyingjay.github.io/linuxscp/)

</div>

---

LinuxSCP is a native GTK4 / libadwaita SFTP client with a dual-pane, keyboard-driven
"commander" layout. It works **directly with your `~/.ssh/config`** — the same aliases,
jump hosts, keys, and agents you already use on the command line — because it drives the
system OpenSSH binary under the hood. It also handles **`sudo` / `su -` elevation** so you
can manage root-owned files, and every transfer is **resumable**.

![The LinuxSCP main window: a dual-pane commander layout with session tabs](docs/dual-pane.png)

## Install

Download the file for your system, then run the command next to it in the folder you
downloaded it to. Every link is the newest release.

| Your system | Download | Install it |
| --- | --- | --- |
| **Debian, Ubuntu, Linux Mint, Pop!_OS**<br>Debian 13, Ubuntu 24.04, Mint 22, or newer | [x86-64](https://github.com/theflyingjay/linuxscp/releases/latest/download/linuxscp_amd64.deb) · [ARM64](https://github.com/theflyingjay/linuxscp/releases/latest/download/linuxscp_arm64.deb) | `sudo apt install ./linuxscp_amd64.deb` |
| **Fedora, RHEL 10, AlmaLinux 10, Rocky Linux 10**<br>Fedora 40 or newer | [x86-64](https://github.com/theflyingjay/linuxscp/releases/latest/download/linuxscp_x86_64.rpm) · [ARM64](https://github.com/theflyingjay/linuxscp/releases/latest/download/linuxscp_aarch64.rpm) | `sudo dnf install ./linuxscp_x86_64.rpm` |
| **openSUSE Tumbleweed** | [x86-64](https://github.com/theflyingjay/linuxscp/releases/latest/download/linuxscp_x86_64.rpm) · [ARM64](https://github.com/theflyingjay/linuxscp/releases/latest/download/linuxscp_aarch64.rpm) | `sudo zypper install --allow-unsigned-rpm ./linuxscp_x86_64.rpm` |
| **Arch Linux, Manjaro, EndeavourOS** | [x86-64](https://github.com/theflyingjay/linuxscp/releases/latest/download/linuxscp_x86_64.pkg.tar.zst) | `sudo pacman -U ./linuxscp_x86_64.pkg.tar.zst` |
| **Any other Linux**<br>the [Flatpak](#flatpak), with a few differences | [x86-64](https://github.com/theflyingjay/linuxscp/releases/latest/download/linuxscp_x86_64.flatpak) · [ARM64](https://github.com/theflyingjay/linuxscp/releases/latest/download/linuxscp_aarch64.flatpak) | `flatpak install --user ./linuxscp_x86_64.flatpak` |
| **macOS 15 or newer, on Apple Silicon** ([beta](#macos-beta)) | [Apple Silicon](https://github.com/theflyingjay/linuxscp/releases/latest/download/LinuxSCP_arm64.dmg) | Open the disk image and drag LinuxSCP to Applications |

- **x86-64 or ARM64?** Almost every desktop and laptop is x86-64. ARM64 is for the
  Raspberry Pi and ARM laptops. The commands name the x86-64 file, so use the name of the
  file you downloaded.
- **No command line needed on Debian and Ubuntu:** double-clicking the downloaded `.deb`
  opens the software installer; click *Install*.
- **Then** launch LinuxSCP from your applications menu. Updates arrive the same way:
  download the new file and install it over the old one.
- **Wrong file?** Nothing breaks. The package manager checks what the package needs
  (GTK4 ≥ 4.12, libadwaita ≥ 1.5, glibc ≥ 2.39) and refuses rather than half-installing.
  On an older system, use the Flatpak.
- The `.rpm` is not signed, which is what `--allow-unsigned-rpm` tells `zypper`.

Before a release is published, every package is installed and started on Debian 13,
Ubuntu 24.04, Fedora, AlmaLinux 10, openSUSE Tumbleweed and Arch Linux, and the Flatpak on
x86-64 and ARM64. The Mac app is checked on a Mac, by a script. Each release also carries the files under names with the version in
them, and their SHA-256 checksums, on the
[releases page](https://github.com/theflyingjay/linuxscp/releases).

You can also [build from source](#building-from-source).

## Features

- **Dual-pane commander UI** — local on one side, remote on the other, `Tab` to switch,
  and a `..` row at the top of each pane to go up a directory.
- **Tabbed sessions** — open as many connections as you like, WinSCP-style: each tab is a
  full dual-pane session, and the "New Session" button next to the tabs spawns the next one.
  Once there are more tabs than fit across the window, `<` `>` arrows appear to flip
  between them.
  A tab is named after its host, or after the saved site if you turn that on in Preferences.
- **Site manager with folders** — organize saved connections in a nested folder tree
  (WinSCP-style), created and edited entirely in-app: `~/.ssh/config` hosts on the left,
  saved sites in the middle, and the selected site's details edited inline on the right,
  with a new site appearing in the list as you type its name. A search box filters the
  folder tree, the saved sites, and the `~/.ssh/config` hosts together; sites and whole
  folders can be dragged between folders. Set the username, override the port, choose
  password or key-file authentication, pick the elevation mode and a landing directory per
  site. Passwords and key passphrases are stored in the OS keyring (Secret Service /
  gnome-keyring), never in plain text.
- **Bring your PuTTY keys** — pick a `.ppk` from WinSCP or PuTTY as a site's key file and
  LinuxSCP converts it to an OpenSSH key in `~/.ssh` (protected with the same passphrase,
  if you like); the original `.ppk` is left untouched.
- **Zero-config connections too** — still reads `~/.ssh/config` (aliases, `ProxyJump`,
  `ControlMaster`, `IdentityFile`, agent and FIDO/hardware keys) by using your real `ssh` —
  and the config file itself can be edited right inside the site manager.
- **Root file management** — connect and elevate with `sudo` or `su -`, WinSCP-style, without
  changing anything in `sshd_config`. A saved site has that choice, and so do the hosts from
  `~/.ssh/config`: **Login as** in Preferences covers all of them at once.
- **SCP for servers without SFTP** — set a site's file protocol to SCP and files are
  managed through a remote shell and moved by the server's own `scp`, WinSCP-style, with
  the same `sudo` / `su -` elevation. It has [limits SFTP does not](#scp), the main one
  being that transfers cannot be resumed.
- **Robust transfers** — a queue with live progress, speed and ETA; pause, resume and cancel;
  recursive directory copies; conflict prompts (overwrite / resume / skip). Scanning and
  copying run in parallel and several files are in flight at once, so large trees start
  transferring immediately and folders full of small files aren't bottlenecked by
  per-file round trips. The queue docks under the panes and can be dragged taller or
  shorter; its height is remembered.
  Each job shows which way it went and which session it belongs to, and a finished job
  stays listed, with how long it took, until you remove it.
- **Resume across disconnects** — interrupted files are staged as `.filepart` and continued
  from their offset on the next try.
- **Full file management** — create folders, rename, delete (recursive), new symlinks, and
  a right-click context menu with clipboard copy / cut / paste ("Copy to…" and "Move to…"
  included). A WinSCP-style Properties dialog shows size and disk usage and edits
  permissions, owner and group — recursively when asked. Remote owners are shown by name,
  and drag and drop works between panes.
  Files dragged in from a file manager such as Files (Nautilus) or Dolphin are copied into
  the pane's folder, and uploaded when the pane is remote.
- **Edit files where they are** — double-click a file to open it in your text editor. A
  remote file is downloaded to a private temporary copy, and every save is uploaded
  straight back, so changing a config file on a server is double-click, edit, save.
- **Transfer notifications** — when a transfer finishes, LinuxSCP plays a success chime and
  posts a GNOME desktop notification. Both are independently toggleable in Preferences.
- **Local folders where you want them** — choose in Preferences which folder local panes
  start in instead of your home folder, and bookmark the local folders you keep coming
  back to: the bookmark button in a local pane's toolbar, or `Ctrl+D`, lists them, and a
  click jumps there.
- **In your language** — the interface is available in English and Simplified Chinese
  (简体中文). It follows your system language, or the one you pick in Preferences, which
  applies from the next start. More languages are welcome: see [Translating](#translating).
- **Quality of life** — splash screen, "open terminal here" (local shell or `ssh` into the
  host), reconnect on drop, and remembered preferences. Typing a path in either pane
  (local or remote) drops down the matching folders as you go: `/mnt/` lists what is in
  `/mnt`, `Tab` completes the name, and a double-click or `Enter` opens the folder.
  Typing a letter in a file list jumps to the next entry that starts with it.

## Authentication and saved sites

![The Site Manager: ~/.ssh/config hosts, saved sites in folders, and inline site details](docs/site-manager.png)

Open the **Site Manager** (the server button in either pane's header, or automatically at
launch). From there you can:

- Build a folder tree and drop sites into it; folders nest arbitrarily, and both sites
  and whole folders can be **dragged** to reorganize (the Delete key removes whatever is
  selected).
- Create a site with an explicit **host, port, and username** — it appears in the site
  list immediately and is edited in the details panel on the right, WinSCP-style.
- **Search** across everything at once: saved sites, folders, and `~/.ssh/config` hosts.
- **Edit `~/.ssh/config`** in-app; the host list reloads on save. The editor finds and
  replaces text, shows the line and column the cursor is on, goes to a line by its number
  (which is how `ssh` points at a mistake in the config), and asks before it closes with
  edits that were not saved. Its keys are [listed below](#keyboard-shortcuts).
- Connect to a `~/.ssh/config` host with one click. It is connected to as yourself unless
  **Login as** in Preferences says root via `sudo` or `su -`; that one setting covers all
  of these hosts. A saved site has its own.
- Choose how to authenticate:
  - **SSH agent / default keys** — defer to your agent and `~/.ssh/config` (the default).
  - **Password** — typed each time, or saved to the keyring and auto-filled.
  - **Key file** — pick a private key in OpenSSH or PEM format; an optional passphrase
    can be saved too. A PuTTY **`.ppk`** (the format WinSCP, PuTTY and FileZilla on
    Windows use, versions 2 and 3) is recognised on selection and converted: LinuxSCP
    shows the key's type, fingerprint and comment, asks for its passphrase, writes an
    OpenSSH copy to `~/.ssh` — never overwriting anything, encrypted with the same
    passphrase unless you say otherwise — and points the site at the copy. The `.ppk`
    itself is not modified. RSA, ECDSA and Ed25519 keys convert; DSA keys cannot be used
    because OpenSSH has dropped them.
- Set a per-site **elevation** mode (`sudo` / `su -`) and a **remote directory** to open in.
- Pick the **file protocol**: SFTP, or [SCP](#scp) for a server that has no SFTP subsystem.

Secrets live in the OS keyring keyed by an opaque site id; `settings.json` only records
whether a secret exists, never its value.

## Keyboard shortcuts

| Key | Action | Key | Action |
| --- | --- | --- | --- |
| `Tab` | Switch active pane | `F5` | Copy to other pane |
| `Enter` | Open directory | `F6` | Move to other pane |
| `Backspace` | Parent directory | `F7` | New directory |
| `F2` | Rename | `F8` / `Del` | Delete |
| `F9` | Properties (permissions, owner, group) | `Ctrl+H` | Toggle hidden files |
| `Ctrl+C` / `Ctrl+X` | Copy / cut selection | `Ctrl+V` | Paste |
| `Ctrl+R` | Refresh | `Ctrl+L` | Edit path |
| `Tab` (in path) | Complete the folder name | `↑` / `↓` (in path) | Pick a suggested folder |
| `Ctrl+T` | Open terminal here | Right click | Context menu |
| `Ctrl+D` | Bookmarks for local folders | | |

In the `~/.ssh/config` editor:

| Key | Action | Key | Action |
| --- | --- | --- | --- |
| `Ctrl+F` | Find | `Ctrl+H` | Find and replace |
| `F3` / `Ctrl+G` | Next match | `Shift+F3` / `Ctrl+Shift+G` | Previous match |
| `Enter` / `Shift+Enter` (in the find field) | Next / previous match | `Enter` (in the replace field) | Replace, then go to the next match |
| `Ctrl+I` | Go to line | `Esc` | Close the find bar; once more closes the editor |

## How it works

LinuxSCP does not reimplement SSH. Instead it spawns your system `ssh` and speaks the SFTP
protocol over its pipes:

- **Normal connections** run `ssh -s <host> sftp` — the SFTP subsystem, exactly like the
  `sftp` command.
- **Elevated connections** allocate a remote PTY, drive the `sudo`/`su` password prompt, put
  the PTY into raw mode, and then `exec sftp-server`. From that point the PTY carries the
  binary SFTP protocol as root. That `ssh` is ended when LinuxSCP goes away, however it
  goes: left to itself it would stay, and the root `sftp-server` with it.
- **Prompts** (passwords, key passphrases, host-key confirmations) are routed from OpenSSH
  back into GTK dialogs through a small `SSH_ASKPASS` helper and a private unix socket.

```mermaid
flowchart LR
    UI["GTK4 UI (main thread)"] <--> Session["Session actors (tokio)"]
    Session --> Sftp["russh-sftp client"]
    Sftp --> Ssh["ssh (system OpenSSH)"]
    Ssh --> Askpass["linuxscp-askpass"]
    Askpass --> UI
```

### SCP

A site whose file protocol is SCP has no SFTP server to talk to. LinuxSCP logs in once
(`ssh -M`, a connection that further `ssh` sessions share without logging in again) and
opens a small pool of remote shells on it. Each shell runs a loop that reads a command,
runs it and reports its exit status: `ls` for listings, `mv`, `rm`, `chmod` and the like
for file management, and the server's `scp -t` / `scp -f` for the contents of files. The
connection and its shells end with the session, or with LinuxSCP itself, however it goes
away.

Elevated sessions run the same loop under `sudo` or `su` on a PTY. Every shell has to get
past `sudo` or `su` by itself, so their password is asked for once and kept in memory until
the session closes; if it stops being accepted it is dropped and asked for again.

SCP is there for servers that offer nothing better, and has limits SFTP does not:

- The server needs `/bin/sh`, `ls` and `scp`.
- Transfers cannot be resumed. A file that was interrupted or cancelled starts over.
- File names containing a line break are not supported. Where the server's `ls` has no
  `-b` option (BusyBox), names with characters it will not print show a `?` in their place
  and cannot be opened.
- Several files move at once only if the server allows several sessions per connection
  (`MaxSessions` in `sshd_config`). Where it does not, everything takes turns, and with a
  single session a file cannot be copied from one folder of the server to another.

## Building from source

You need a Rust toolchain, the GTK4, libadwaita and libsecret development packages
(libsecret is the keyring client; the runtime library is already on every GNOME desktop),
and gettext, whose `msgfmt` compiles the translations for `make install` and `make deb`.

```bash
# Debian / Ubuntu
sudo apt install libgtk-4-dev libadwaita-1-dev libsecret-1-dev gettext build-essential

# Fedora
sudo dnf install gtk4-devel libadwaita-devel libsecret-devel gettext

# Arch
sudo pacman -S gtk4 libadwaita libsecret gettext

# Then build the app and askpass helper, then run
cargo build --workspace
cargo run -p linuxscp
```

The Rust toolchain has to be 1.87 or newer. Debian 13 packages 1.85, so on Debian 13 take
Rust from [backports](https://backports.debian.org/Instructions/)
(`sudo apt install -t trixie-backports rustc cargo`) or install it with
[rustup](https://rustup.rs).

Install system-wide (binary, desktop file, icon, metainfo):

```bash
sudo make install
```

## Building the packages yourself

The prebuilt packages are made by CI. The program is compiled once per architecture, on
Ubuntu 24.04, and every package format is put together from that one build, so they all
install the same files. To build one locally:

```bash
make deb       # target/deb/linuxscp_<version>_<arch>.deb                  needs dpkg-deb
make rpm       # target/rpm/linuxscp-<version>-1.<arch>.rpm                needs rpmbuild
make pacman    # target/pacman/linuxscp-<version>-1-x86_64.pkg.tar.zst     needs makepkg
```

Each of them starts with `scripts/stage.sh`, which builds in release mode and lays out
what a package installs: the binaries, the desktop entry, AppStream metainfo, the app
icon rendered at every hicolor size (16–512 px), the completion sound and the compiled
translations. The `.rpm` and the pacman package can also be made where there is no Rust,
from files staged elsewhere: `scripts/build-rpm.sh <stage dir>`.

`scripts/test-package.sh <package file>` installs a package with the system's package
manager, starts the app off-screen with the self-check described under
[Development & testing](#development--testing), and removes it again. It is meant for a
throwaway container, which is how CI runs it for every package on Debian 13, Ubuntu
24.04, Fedora, AlmaLinux 10, openSUSE Tumbleweed and Arch Linux.

A release is made by the Release workflow, from a `v*` tag. It builds and tests the
packages as above, attaches them to a draft release, and publishes the draft only when
every file is on it, so the download links never lead to a release that is missing one.
Then it downloads the published files and tests them once more. `scripts/release-files.sh`
is the list of what a release carries. A tag with a suffix, such as `v1.2.3-rc1`, is a
rehearsal: everything runs, and the release is left as a draft.

For the `.deb`, library dependencies are computed automatically with
`dpkg-shlibdeps`, and `openssh-client` is added since LinuxSCP drives the system
`ssh`. Install it with:

```bash
sudo apt install ./target/deb/linuxscp_*_amd64.deb   # resolves dependencies
# or
sudo dpkg -i ./target/deb/linuxscp_*_amd64.deb
```

The package's `postinst` refreshes the icon cache and desktop database, so the
penguin icon and "LinuxSCP" launcher show up in the app grid immediately.

## Flatpak

The Flatpak is the same app in a sandbox, for distributions that have no package of
their own [above](#install). Download the file from there and install it for your user:

```bash
flatpak install --user ./linuxscp_x86_64.flatpak
```

`flatpak` fetches the GNOME runtime the app needs from Flathub, and offers to set Flathub
up if it is not yet. To update, install the newer file the same way. To remove it:
`flatpak uninstall io.github.theflyingjay.LinuxSCP`.

It brings its own `ssh` (the one in the GNOME runtime) and is allowed to see your home
folder, your ssh agent, the network, and your desktop's keyring and sound. Nothing else
of your system: it cannot run the programs installed there.

Your `~/.ssh` is used as it is: `config` with its aliases, `ProxyJump` and
`IdentityFile`, your keys, and `known_hosts`. Keys held by your ssh agent work, and so
do the app's own prompts for a key's passphrase. Saved passwords stay behind your
desktop's keyring. SFTP and SCP sessions, transfers and elevation are the same, since
they happen between `ssh` and the server.

What is different from the other packages:

- **No "Open Terminal Here".** A Flatpak cannot start your system's terminal, so the
  button, the menu entry and `Ctrl+T` are not there.
- **Editing goes through your desktop.** Double-clicking a file asks your desktop to
  open it. The desktop uses the application it has for that kind of file, and asks you
  which one the first few times. The other packages always start your text editor.
  Saving uploads the file either way.
- **The local pane sees your home folder only.** Not `/mnt`, not `/media`, not an
  external drive. To let it see more, name the folder once:

  ```bash
  flatpak override --user --filesystem=/media --filesystem=/run/media io.github.theflyingjay.LinuxSCP
  ```

- **Its sites and settings are its own.** They are kept under
  `~/.var/app/io.github.theflyingjay.LinuxSCP`, apart from those of a LinuxSCP installed
  from another package.

What does not work in the Flatpak:

- A `ProxyCommand` or `Match exec` in `~/.ssh/config` that runs a program installed on
  your system. The sandbox does not have that program.
- Settings in your system's `/etc/ssh`. The sandbox has its own.
- A FIDO2 security key plugged into the computer: the sandbox has no access to USB
  devices.
- Kerberos (GSSAPI) logins: the runtime's `ssh` is built without them.

If one of these matters to you, use the package for your distribution or
[build from source](#building-from-source).

To build the Flatpak yourself, with `flatpak` and `flatpak-builder` installed:

```bash
make flatpak                                      # target/flatpak/linuxscp-<version>-<arch>.flatpak
flatpak install --user target/flatpak/linuxscp-*.flatpak
```

The app is compiled inside the GNOME SDK, which is downloaded from Flathub the first
time. The build itself runs offline: `build-aux/cargo-sources.json` pins every crate from
`Cargo.lock` so flatpak-builder can fetch them up front. After changing
dependencies, run `make flatpak-sources` to regenerate it — CI fails if it's stale.

`scripts/test-flatpak.sh <file>` is the Flatpak's counterpart of
`scripts/test-package.sh`: it installs the file for the current user, starts the app
off-screen with the self-check, and removes it again. CI runs it on x86-64 and ARM64.

## macOS (beta)

LinuxSCP is also a Mac app, for macOS 15 and newer on Apple Silicon. Download the disk
image from the [table above](#install), open it, and drag LinuxSCP to Applications. It
is signed with an Apple Developer ID and notarized by Apple, so macOS opens it like any
other download.

"Beta" is meant literally. The app is built and put through its paces on a Mac for
every change: the unit tests, the SFTP tests, and a scripted session that connects,
copies a file each way, edits a file on a server and opens a terminal. But that Mac is
GitHub's, and the session is a script. Nobody has used it by hand yet.

It is the same app. What is different on a Mac:

- **Everything it needs is inside it.** GTK, libadwaita and the other libraries come in
  the app, about 50 MB; nothing has to be installed first. It uses the `ssh` of macOS.
- **⌘ works like Ctrl** in the shortcuts [above](#keyboard-shortcuts); Ctrl works too. On a
  Mac keyboard the function keys (`F5` to copy, and so on) need `fn` held down, unless
  you have set them to act as function keys.
- **Saved passwords** go to your keychain.
- **"Open Terminal Here"** opens Terminal.
- **Editing** opens the file in your default text editor, which is TextEdit until you
  choose another.
- **Drawn without the graphics card.** On the Mac it was checked on, GTK's accelerated
  drawing left the window black, so the app uses GTK's plain one. `GSK_RENDERER=gl` in
  the environment switches it back.

To build it, on a Mac with [Homebrew](https://brew.sh) and Rust
([rustup](https://rustup.rs)):

```bash
brew install gtk4 libadwaita adwaita-icon-theme gettext pkgconf dylibbundler
scripts/build-macos-app.sh        # target/macos/LinuxSCP.app, and a disk image of it
open target/macos/LinuxSCP.app
```

The app built this way has an ad hoc signature: it runs on the Mac that built it, and
another Mac refuses it as a download. `SIGN_IDENTITY` and `scripts/notarize-macos.sh`
are for a Developer ID certificate; the Release workflow uses them, with the Apple
secrets of this repository, for the disk image it attaches to a release.
`scripts/apple-signing-secrets.sh` makes those secrets from the certificate, its key and
the notarization login.

`scripts/test-macos-app.sh` starts the built app the way a Mac that has nothing
installed would, and `scripts/test-macos-session.sh` is the scripted session. Both are
what CI runs, in the "macOS" workflow.

## Development & testing

Unit tests run anywhere. The end-to-end SFTP and SCP tests use a throwaway local sshd:

```bash
cargo test                                          # unit tests
./scripts/test-server.sh start                      # local sshd on 127.0.0.1:2299
cargo test -p linuxscp --test sftp_roundtrip --test scp_roundtrip --test connect_auth --test ppk_import -- --ignored --test-threads=1
./scripts/test-server.sh stop
```

The PuTTY key importer is tested against committed `.ppk` fixtures
(`linuxscp/src/ssh/testdata/ppk/`, throwaway keys made by `puttygen`), so those tests
need nothing installed; `ppk_import` additionally logs into the test sshd with the
converted keys.

`scripts/test-server.sh run` starts the test server and launches the app pointed at it
(host alias `testbox`; the fake `su` password is `secret123`).

`LINUXSCP_SELF_CHECK=1 linuxscp` is for testing an installed copy. The app starts as
usual, prints whether it found everything it needs (`ssh`, its askpass helper, the
translations, the sound, its icon) and where, and quits. The exit status is 0 only if
nothing is missing and the main window came up.

### Contributing

Pull requests are welcome. `main` only accepts changes through a pull request with a
green CI run, and CI is strict, so run the same checks locally before pushing:

```bash
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

`cargo test --lib` alone does not compile the integration tests under `linuxscp/tests/`,
so signature changes are easy to miss without `--all-targets`. Changes to `Cargo.lock`,
`linuxscp/src/ssh/`, or the CI and release workflows get extra scrutiny; please explain
them in the PR description.

### Translating

The interface is translated with gettext. The catalogs live in `po/`: `linuxscp.pot` is
the template holding every English message, and each language has a `.po` file named
after its locale, such as `zh_CN.po`. You need gettext's tools (`msginit`, `msgmerge`,
`msgfmt`) and a PO editor such as Poedit or GNOME's Translation Editor; a text editor
works too.

```bash
# Start a new language (German here; use your own locale code, for example pt_BR)
msginit --no-translator --locale=de --input=po/linuxscp.pot --output-file=po/de.po

# Or bring an existing translation up to date with the current messages
msgmerge --update --backup=none --no-fuzzy-matching po/zh_CN.po po/linuxscp.pot

# Check it: every catalog compiles and has kept its {} placeholders
make check-po

# Try it in the app without installing anything
mkdir -p /tmp/linuxscp-l10n/de/LC_MESSAGES
msgfmt -o /tmp/linuxscp-l10n/de/LC_MESSAGES/linuxscp.mo po/de.po
LANGUAGE=de LINUXSCP_LOCALEDIR=/tmp/linuxscp-l10n cargo run -p linuxscp
```

Things to know:

- Keep every `{}` of a message in its translation, wherever the sentence needs it: it
  stands for a file name, a number or the like. A message left empty is shown in
  English, so a partial translation is still useful.
- For the last step, leave the language in Preferences on *System default*, because a
  language picked there wins over `LANGUAGE`. `LANGUAGE` is also ignored while the
  session's locale is `C` or `C.UTF-8`.
- To list the language in Preferences, add it to `AVAILABLE` in `linuxscp/src/i18n.rs`,
  and add your name to the Translation credits in `show_about` (`linuxscp/src/app.rs`).
  If you would rather not touch Rust, send the `.po` file alone and say so in the pull
  request.
- Packaging needs no change: the `.deb`, the Flatpak and `make install` pick up every
  `po/*.po`.

After adding or changing text in the code, `make pot` regenerates the template.

## Contributors

LinuxSCP is maintained by [Jacob Petrosky](https://github.com/theflyingjay), with
contributions from:

- [Christopher Bonatto](https://github.com/clbonatto) — dropping files in from a file
  manager, tab names and site reordering, and fixes to remote editing
- [Ferenc Géczi](https://github.com/Ferenc-) — the offline Flatpak build
- [SkyBlue0404](https://github.com/SkyBlue0404) — translation support and the Simplified
  Chinese translation

Thanks also to everyone who has reported a bug or asked for a feature.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE). Free for everyone, forever.
