#!/usr/bin/env bash
# Bootstrap a disposable Fedora VM; never run this on the developer's desktop.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
[[ $(id -u) -ne 0 ]] || { echo 'Run as the non-root VM user.' >&2; exit 1; }
sudo dnf install -y \
    git gcc gcc-c++ make pkgconf-pkg-config cargo rust rustfmt clippy \
    gtk4-devel libadwaita-devel webkitgtk6.0-devel gtksourceview5-devel \
    libspelling-devel glib2-devel gettext desktop-file-utils appstream \
    weston dbus-daemon systemd-udev flatpak flatpak-builder ostree \
    xdg-utils shared-mime-info adwaita-icon-theme hicolor-icon-theme \
    fontconfig google-noto-sans-fonts dejavu-sans-fonts dejavu-sans-mono-fonts \
    abattis-cantarell-fonts hunspell-en-US glibc-all-langpacks \
    rpm-build rust-packaging python3 rsync tar gzip cpio procps-ng \
    mesa-dri-drivers mesa-libEGL mesa-libGL

# Ensure real user-session and coredump services exist for the containment/crash tests.
sudo loginctl enable-linger "$(id -un)"
export XDG_RUNTIME_DIR="/run/user/$(id -u)"
export DBUS_SESSION_BUS_ADDRESS="unix:path=${XDG_RUNTIME_DIR}/bus"
systemctl --user is-active dbus.socket
sudo systemctl restart systemd-sysctl

flatpak remote-add --user --if-not-exists flathub \
    https://dl.flathub.org/repo/flathub.flatpakrepo
# Builder resolves the Rust extension branch from the SDK's extension metadata.
flatpak-builder --user --install-deps-from=flathub --install-deps-only --assumeyes \
    build-aux/flatpak/build build-aux/flatpak/io.github.etf.axiomd.json
cargo fetch --locked
