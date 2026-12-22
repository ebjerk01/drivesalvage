#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Install a drivesalvage .deb into a throwaway Ubuntu/Debian container (podman),
# check it, then purge it and check that nothing is left. Never installs on
# the host.
#
# usage: scripts/release-container-test.sh <drivesalvage_*.deb> [image]
#   image: default docker.io/library/ubuntu:26.04 (also try debian:trixie)
set -euo pipefail
deb=$(realpath "${1:?usage: release-container-test.sh <deb> [image]}")
image=${2:-docker.io/library/ubuntu:26.04}
name=$(basename "$deb")

podman run --rm -i -v "$(dirname "$deb"):/dist:ro" "$image" bash -s -- "$name" <<'EOF'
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
ldd /usr/bin/drivesalvage-ui | grep -q 'not found' && { echo "missing libraries"; ldd /usr/bin/drivesalvage-ui | grep 'not found'; exit 1; }
echo "drivesalvage-ui: all shared libraries resolve"
# Start the app on a virtual X display for a few seconds: it must stay up
# (timeout's 124), not crash at start.
apt-get install -y -qq --no-install-recommends xvfb xauth dbus >/dev/null
set +e
HOME=/tmp/uihome timeout 8 dbus-run-session -- xvfb-run -a drivesalvage-ui >/tmp/ui.log 2>&1
rc=$?
set -e
if (( rc != 124 )); then echo "drivesalvage-ui exited with $rc:"; cat /tmp/ui.log; exit 1; fi
echo "drivesalvage-ui: started and kept running on Xvfb"
grep -iE 'critical|error|panic' /tmp/ui.log | head -5 || true

echo "== validate"
desktop-file-validate /usr/share/applications/org.drivesalvage.Backup.desktop && echo "desktop-file-validate: ok"
appstreamcli validate --no-net /usr/share/metainfo/org.drivesalvage.Backup.metainfo.xml
MANWIDTH=80 man drivesalvage 2>&1 | head -12
MANWIDTH=80 man drivesalvage-ui 2>&1 | head -5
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
echo "release-container-test: passed ($image)"
