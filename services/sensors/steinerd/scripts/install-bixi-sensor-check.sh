#!/system/bin/sh
# Install the bixi boot-time sensor check into the Denial rootfs from HyperOS
# slot B: /usr/local/bin/bixi-sensor-check.sh and
# /etc/systemd/system/bixi-sensor-check.service, enabled for
# multi-user.target. Touches no boot partition; the check runs once per
# Denial boot and writes /var/log/bixi-sensor-check.txt.
#
#   su -c 'sh /sdcard/Download/install-bixi-sensor-check.sh'
#
# PHONEWAVE_REF picks the phonewave branch the two files are fetched from
# (default bixi-sensors).
set -eu

[ "$(id -u)" = "0" ] || { echo "NOT_ROOT"; exit 1; }

ROOT=/data/local/tmp/d
W=/data/local/tmp/bixi-sensor-check
REF=${PHONEWAVE_REF:-bixi-sensors}
BASE=${PHONEWAVE_RAW:-https://raw.githubusercontent.com/Akenari011/phonewave/$REF}
FALLBACK=${PHONEWAVE_RAW_FALLBACK:-https://github.com/Akenari011/phonewave/raw/$REF}

fetch() { # PATH-IN-REPO OUT-FILE
  curl -fsSL "$BASE/$1" -o "$2" || curl -fsSL "$FALLBACK/$1" -o "$2"
}

trap 'umount "$ROOT" 2>/dev/null || true' EXIT
umount "$ROOT" 2>/dev/null || true
mkdir -p "$ROOT"
mount -t ext4 -o rw /dev/block/by-name/denial "$ROOT" || { echo "MOUNT_FAILED"; exit 1; }

rm -rf "$W"; mkdir -p "$W"
fetch services/sensors/steinerd/scripts/bixi-sensor-check.sh "$W/bixi-sensor-check.sh" || { echo "DOWNLOAD_FAILED check script"; exit 1; }
fetch services/sensors/steinerd/packaging/bixi-sensor-check.service "$W/bixi-sensor-check.service" || { echo "DOWNLOAD_FAILED service unit"; exit 1; }
[ -s "$W/bixi-sensor-check.sh" ] || { echo "EMPTY_CHECK_SCRIPT"; exit 1; }
[ -s "$W/bixi-sensor-check.service" ] || { echo "EMPTY_UNIT"; exit 1; }
grep -q 'steinerctl' "$W/bixi-sensor-check.sh" || { echo "BAD_CHECK_SCRIPT"; exit 1; }
grep -q '^\[Unit\]' "$W/bixi-sensor-check.service" || { echo "BAD_UNIT"; exit 1; }

mkdir -p "$ROOT/usr/local/bin" "$ROOT/etc/systemd/system/multi-user.target.wants"
cp "$W/bixi-sensor-check.sh" "$ROOT/usr/local/bin/bixi-sensor-check.sh"
chmod 755 "$ROOT/usr/local/bin/bixi-sensor-check.sh"
cp "$W/bixi-sensor-check.service" "$ROOT/etc/systemd/system/bixi-sensor-check.service"
chmod 644 "$ROOT/etc/systemd/system/bixi-sensor-check.service"
ln -sf /etc/systemd/system/bixi-sensor-check.service "$ROOT/etc/systemd/system/multi-user.target.wants/bixi-sensor-check.service"
# A stale report from an earlier boot must not pass for this run's.
rm -f "$ROOT/var/log/bixi-sensor-check.txt"

# The old probe service, if anything is left of it, is replaced by this one.
rm -f "$ROOT/etc/systemd/system/multi-user.target.wants/bixi-sensor-probe.service"
rm -f "$ROOT/etc/systemd/system/bixi-sensor-probe.service"
rm -f "$ROOT/usr/local/bin/bixi-sensor-probe.sh"

sha256sum "$ROOT/usr/local/bin/bixi-sensor-check.sh" "$ROOT/etc/systemd/system/bixi-sensor-check.service"
sync
umount "$ROOT"
rm -rf "$W"
echo "INSTALL_BIXI_SENSOR_CHECK_OK"
