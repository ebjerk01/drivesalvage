#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Install a drivesalvage .deb into a throwaway Ubuntu/Debian container (podman
# or docker: CONTAINER_ENGINE, default podman if installed, else docker),
# check it (the CLI, the desktop app drivesalvage-gui on a virtual X display
# and its headless screenshot harness, the helper, the desktop integration),
# then purge it and check that nothing is left. Never installs on the host.
#
# usage: scripts/release-container-test.sh <drivesalvage_*.deb> [image]
#   image: default docker.io/library/ubuntu:26.04 (also try debian:trixie)
set -euo pipefail
deb=$(realpath "${1:?usage: release-container-test.sh <deb> [image]}")
image=${2:-docker.io/library/ubuntu:26.04}
name=$(basename "$deb")
engine=${CONTAINER_ENGINE:-}
if [[ -z $engine ]]; then
  if command -v podman >/dev/null; then engine=podman; else engine=docker; fi
fi
command -v "$engine" >/dev/null || { echo "release-container-test.sh: needs podman or docker" >&2; exit 1; }

"$engine" run --rm -i -v "$(dirname "$deb"):/dist:ro" "$image" bash -s -- "$name" <<'EOF'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
name=$1
# Minimised images drop man pages and docs at unpack time; keep them.
rm -f /etc/dpkg/dpkg.cfg.d/excludes
apt-get update -qq
apt-get install -y -qq --no-install-recommends man-db desktop-file-utils appstream >/dev/null
# Ubuntu's minimised images divert man to a stub; restore the real one.
if [[ -e /usr/bin/man.REAL ]]; then
  rm -f /usr/bin/man
  dpkg-divert --quiet --local --rename --remove /usr/bin/man
fi

echo "== install"
apt-get install -y -qq --no-install-recommends "/dist/$name" >/tmp/install.log 2>&1 || { cat /tmp/install.log; exit 1; }
dpkg -s drivesalvage | grep -E '^(Status|Version):'
dpkg -L drivesalvage > /tmp/files

echo "== run"
drivesalvage --version
drivesalvage db list >/dev/null && echo "db list: ok"
if ldd /usr/bin/drivesalvage-gui | grep -q 'not found'; then
  echo "missing libraries"; ldd /usr/bin/drivesalvage-gui | grep 'not found'; exit 1
fi
echo "drivesalvage-gui: all linked libraries resolve"
drivesalvage-gui --version
drivesalvage-gui --help | grep -q -- '--screenshot'
# The libraries the app loads at run time (dlopen) must be installed by the
# package's dependencies.
for lib in libxkbcommon.so.0 libwayland-client.so.0 libwayland-egl.so.1 libX11.so.6 \
    libX11-xcb.so.1 libxcb.so.1 libXcursor.so.1 libXi.so.6 libXrender.so.1 \
    libxkbcommon-x11.so.0 libEGL.so.1 libGL.so.1; do
  ldconfig -p | grep -q "$lib" || { echo "drivesalvage-gui: $lib is not installed"; exit 1; }
done
echo "drivesalvage-gui: run-time libraries present"
# The app's own entry points that run without a window.
set +e
out=$(drivesalvage-gui vdrive list 2>&1); rc=$?
set -e
if (( rc == 0 )) || ! grep -q 'only `vdrive daemon` runs from the app' <<<"$out"; then
  echo "drivesalvage-gui vdrive: unexpected answer ($rc): $out"; exit 1
fi
echo "drivesalvage-gui vdrive: dispatched"
# The headless screenshot harness (software renderer, no display).
mkdir /tmp/shots
env -u DISPLAY -u WAYLAND_DISPLAY drivesalvage-gui --screenshot /tmp/shots --only backup-idle >/dev/null
n=$(find /tmp/shots -name '*.png' -size +10k | wc -l)
(( n >= 1 )) || { echo "drivesalvage-gui --screenshot wrote no images"; ls -l /tmp/shots; exit 1; }
echo "drivesalvage-gui --screenshot: $n images"
# Start the app on a virtual X display for a few seconds: it must stay up
# (timeout's 124), not crash at start. Xvfb brings Mesa's software OpenGL,
# as a desktop has; then once more with Slint's software renderer (no GL).
apt-get install -y -qq --no-install-recommends xvfb xauth dbus >/dev/null
start_app() { # label [VAR=value...]
  local label=$1; shift
  set +e
  env HOME=/tmp/uihome "$@" timeout 10 dbus-run-session -- \
    xvfb-run -a -s '-screen 0 1280x800x24' drivesalvage-gui >/tmp/ui.log 2>&1
  local rc=$?
  set -e
  if (( rc != 124 )); then echo "drivesalvage-gui ($label) exited with $rc:"; cat /tmp/ui.log; exit 1; fi
  echo "drivesalvage-gui ($label): started and kept running on Xvfb"
  grep -iE 'critical|error|panic' /tmp/ui.log | head -5 || true
}
start_app "OpenGL"
start_app "software renderer" SLINT_BACKEND=winit-software
echo "== helper"
test -x /usr/libexec/drivesalvage/drivesalvage-helper
/usr/libexec/drivesalvage/drivesalvage-helper --version
test -f /usr/share/polkit-1/actions/org.drivesalvage.drive-state.policy
grep -q '>/usr/libexec/drivesalvage/drivesalvage-helper<' /usr/share/polkit-1/actions/org.drivesalvage.drive-state.policy
echo "helper and polkit action: installed"
# Upgrade guard: rc1 and rc2 shipped a GTK app (/usr/bin/drivesalvage-ui,
# removed after rc3); the package must not bring it or its libraries back.
test ! -e /usr/bin/drivesalvage-ui || { echo "the removed GTK app is packaged"; exit 1; }
if dpkg -s drivesalvage | grep -E '^Depends:' | grep -qE 'libgtk|libadwaita'; then
  echo "the package depends on GTK"; exit 1
fi
dpkg -s drivesalvage | grep -E '^(Depends|Recommends):'

echo "== validate"
desktop-file-validate /usr/share/applications/org.drivesalvage.Backup.desktop && echo "desktop-file-validate: ok"
appstreamcli validate --no-net /usr/share/metainfo/org.drivesalvage.Backup.metainfo.xml
MANWIDTH=80 man drivesalvage 2>&1 | head -12
MANWIDTH=80 man drivesalvage-gui 2>&1 | head -5
grep -q '^Exec=drivesalvage-gui$' /usr/share/applications/org.drivesalvage.Backup.desktop
test -f /usr/share/bash-completion/completions/drivesalvage
test -f /usr/lib/udev/rules.d/70-drivesalvage.rules
test -f /usr/lib/systemd/user/drivesalvage-vdrive.service
# The user unit is installed, not enabled: no wants/ symlink anywhere.
if find /etc/systemd /usr/lib/systemd -name 'drivesalvage-vdrive.service' -type l | grep -q .; then
  echo "user unit was enabled"; exit 1
fi
echo "user unit: installed, not enabled"
ls /var/lib/dpkg/info/drivesalvage.* | sed 's#.*/##' | tr '\n' ' '; echo

echo "== purge"
apt-get purge -y -qq drivesalvage >/dev/null
dpkg -s drivesalvage >/dev/null 2>&1 && { echo "still installed"; exit 1; }
left=0
while IFS= read -r f; do
  if [[ -e $f && ! -d $f ]]; then echo "left behind: $f"; left=1; fi
done < /tmp/files
for d in /usr/share/doc/drivesalvage /etc/drivesalvage /var/lib/drivesalvage; do
  if [[ -e $d ]]; then echo "left behind: $d"; left=1; fi
done
(( left == 0 )) || exit 1
echo "purge: none of the package's $(wc -l < /tmp/files) paths left behind"
EOF
echo "release-container-test: passed ($image, $engine)"
