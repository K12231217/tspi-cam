#!/usr/bin/env bash
# Install tspi-cam on the Taishan Pi. Run on the board as root:
#   sudo ./deploy/install.sh
# Never overwrites /etc/tspi-cam/actiond.toml.
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=${VERSION:-0.1.0}
RELEASE=/opt/tspi-cam/releases/$VERSION

install -d "$RELEASE/bin"
for bin in actiond actionctl tspi-cam-ui actioncal; do
    install -m 0755 "build/bin/$bin" "$RELEASE/bin/$bin"
done
install -m 0755 deploy/bin/display-setup "$RELEASE/bin/display-setup"

ln -sfn "$RELEASE" /opt/tspi-cam/current.tmp
mv -Tf /opt/tspi-cam/current.tmp /opt/tspi-cam/current

install -d /etc/tspi-cam
if [ ! -f /etc/tspi-cam/actiond.toml ]; then
    install -m 0644 config/actiond.toml /etc/tspi-cam/actiond.toml
    echo "installed config template: /etc/tspi-cam/actiond.toml"
else
    echo "config exists, not overwritten: /etc/tspi-cam/actiond.toml"
fi

install -d /etc/systemd/system /etc/udev/rules.d /etc/tmpfiles.d /etc/sysusers.d
install -m 0644 deploy/systemd/actiond.service /etc/systemd/system/actiond.service
install -m 0644 deploy/systemd/mnt-rec.mount /etc/systemd/system/mnt-rec.mount
install -m 0644 deploy/systemd/tspi-cam-storage.service /etc/systemd/system/tspi-cam-storage.service
install -m 0644 deploy/systemd/tspi-cam-xorg.service /etc/systemd/system/tspi-cam-xorg.service
install -m 0644 deploy/systemd/tspi-cam-ui.service /etc/systemd/system/tspi-cam-ui.service
install -m 0644 deploy/systemd/tspi-cam.tmpfiles /etc/tmpfiles.d/tspi-cam.conf
install -m 0644 deploy/systemd/tspi-cam.sysusers /etc/sysusers.d/tspi-cam.conf
install -m 0644 deploy/udev/70-tspi-cam.rules /etc/udev/rules.d/70-tspi-cam.rules
install -m 0644 deploy/udev/99-waveshare-touch.rules /etc/udev/rules.d/99-waveshare-touch.rules

if ! dpkg-query -W -f='${Version}' camera-engine-rkaiq 2>/dev/null | grep -q '^2\.0x60\.1'; then
    echo "WARNING: camera-engine-rkaiq is not the RK3566 2.0x60.1 build." >&2
    echo "         Install camera_engine_rkaiq_rk3566.deb before enabling the camera." >&2
    echo "         The RK3588 3.0x8.5 build core dumps and produces green video." >&2
fi

systemd-sysusers /etc/sysusers.d/tspi-cam.conf || true
systemd-tmpfiles --create /etc/tmpfiles.d/tspi-cam.conf || true
udevadm control --reload-rules
udevadm trigger
systemctl daemon-reload
if systemctl list-unit-files rkaiq_3A.service >/dev/null 2>&1; then
    systemctl enable --now rkaiq_3A.service || true
fi
systemctl enable mnt-rec.mount tspi-cam-storage.service actiond.service \
    tspi-cam-xorg.service tspi-cam-ui.service

echo "installed $VERSION -> /opt/tspi-cam/current"
echo "start with: sudo systemctl start tspi-cam-ui.service"
echo "logs: journalctl -u actiond -u tspi-cam-ui -u tspi-cam-xorg"
