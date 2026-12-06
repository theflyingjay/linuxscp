# Packs files that scripts/stage.sh has already laid out; it compiles
# nothing. The binaries are the ones built and tested for every other
# package, so they go in as they are: not stripped, and without debuginfo.
# scripts/build-rpm.sh runs this:
#
#   rpmbuild -bb packaging/rpm/linuxscp.spec \
#       --define "linuxscp_version 0.8.0" \
#       --define "linuxscp_stage /path/to/stage" \
#       --define "linuxscp_license /path/to/LICENSE"
#
# One package serves Fedora, RHEL 10 and its rebuilds, and openSUSE. What
# makes that possible: rpm works out the libraries from the binaries and
# requires them by soname, which is the same everywhere, and ssh is required
# by its path, because its package is not named the same everywhere.

%global debug_package %{nil}
%global __os_install_post %{nil}
%global _build_id_links none

Name:           linuxscp
Version:        %{linuxscp_version}
Release:        1
Summary:        Commander-style SFTP client for GNOME
License:        GPL-3.0-or-later
URL:            https://github.com/theflyingjay/linuxscp
ExclusiveArch:  x86_64 aarch64

Requires:       /usr/bin/ssh
Requires:       hicolor-icon-theme
# A soname does not say how new the library has to be. Fedora and RHEL call
# these packages gtk4 and libadwaita, openSUSE libgtk-4-1 and libadwaita-1-0.
Requires:       (gtk4 >= 4.12 or libgtk-4-1 >= 4.12)
Requires:       (libadwaita >= 1.5 or libadwaita-1-0 >= 1.5)

%description
LinuxSCP is a native GTK4/libadwaita SFTP client with a dual-pane,
keyboard-driven layout for people moving from Windows and WinSCP to Linux.
It works directly with ~/.ssh/config by driving the system OpenSSH, supports
sudo/su elevation for root file management, and offers resumable transfers.

%prep

%build

%install
mkdir -p %{buildroot}
cp -a --no-preserve=ownership %{linuxscp_stage}/usr %{buildroot}/usr
install -Dm644 %{linuxscp_license} %{buildroot}%{_datadir}/licenses/%{name}/LICENSE

# Every staged file has to be listed here: rpmbuild stops at one that is
# not, which is how a file added to scripts/stage.sh cannot be forgotten.
%files
%defattr(-,root,root,-)
%license %{_datadir}/licenses/%{name}/LICENSE
%{_bindir}/linuxscp
%{_bindir}/linuxscp-askpass
%{_datadir}/applications/io.github.theflyingjay.LinuxSCP.desktop
%{_datadir}/metainfo/io.github.theflyingjay.LinuxSCP.metainfo.xml
%{_datadir}/icons/hicolor/*/apps/io.github.theflyingjay.LinuxSCP.png
%{_datadir}/linuxscp/
%{_datadir}/locale/*/LC_MESSAGES/linuxscp.mo
