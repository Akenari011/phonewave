#!/system/bin/sh
# Xiaomi MIX Flip 2 (bixi) fingerprint bring-up diagnostics.
# Run as root on the phone (e.g. from the stock slot's root shell / the
# bixi_cafe_diag workflow), then pull /sdcard/Download/bixi_fingerprint_diag.txt.
# It inspects the stock fingerprint firmware and, when the Denial rootfs is
# mounted, the last Denial boots' journal for qcomtee / tee-fp / gfbixi logs.
set -eu

[ "$(id -u)" = "0" ] || { echo "NOT_ROOT"; exit 1; }

OUT=/sdcard/Download/bixi_fingerprint_diag.txt
ROOT=/data/local/tmp/fpdiag
: > "$OUT"

say() { echo "$*" >> "$OUT"; }
run() { echo "\$ $*" >> "$OUT"; "$@" >> "$OUT" 2>&1 || echo "(exit $?)" >> "$OUT"; }

say "=== date / boot ==="
run date
run uname -a
run getprop ro.boot.slot_suffix
run getprop ro.build.display.id
run getprop ro.boot.verifiedbootstate

say ""
say "=== fingerprint devices on the running kernel ==="
for d in /dev/tee0 /dev/teepriv0 /dev/tee_fp /dev/xiaomi-fp /dev/mifp_id /dev/mitee-tui; do
  if [ -e "$d" ]; then
    say "present: $d"
    ls -lZ "$d" >> "$OUT" 2>&1 || true
  else
    say "absent:  $d"
  fi
done
for drv in qcomtee tee-fp mitee; do
  if [ -d "/sys/bus/platform/drivers/$drv" ]; then
    say "driver present: $drv"
    ls "/sys/bus/platform/drivers/$drv" >> "$OUT" 2>&1 || true
  else
    say "driver absent:  $drv"
  fi
done

say ""
say "=== stock firmware the worker reads (modem image + odm libgf_hal.so) ==="
run ls -l /vendor/firmware_mnt/image/gfbixi.mdt /vendor/firmware_mnt/image/gfbixi.b00 /vendor/firmware_mnt/image/gfbixi.b01 /vendor/firmware_mnt/image/gfbixi.b02 /vendor/firmware_mnt/image/gfbixi.b03 /vendor/firmware_mnt/image/gfbixi.b04 /vendor/firmware_mnt/image/gfbixi.b05 /vendor/firmware_mnt/image/gfbixi.b06 /vendor/firmware_mnt/image/gfbixi.b07 /vendor/firmware_mnt/image/gfbixi.b08
run ls -l /odm/lib64/libgf_hal.so /odm/lib64/hw/fingerprint.goodix.so /odm/bin/hw/mfp-daemon
run ls -l /odm/mitee/ta
run sha256sum /vendor/firmware_mnt/image/gfbixi.mdt /vendor/firmware_mnt/image/gfbixi.b00 /vendor/firmware_mnt/image/gfbixi.b01 /vendor/firmware_mnt/image/gfbixi.b02 /vendor/firmware_mnt/image/gfbixi.b03 /vendor/firmware_mnt/image/gfbixi.b04 /vendor/firmware_mnt/image/gfbixi.b05 /vendor/firmware_mnt/image/gfbixi.b06 /vendor/firmware_mnt/image/gfbixi.b07 /vendor/firmware_mnt/image/gfbixi.b08 /odm/lib64/libgf_hal.so
say "expected for OS4.0.4.0.XOHCNXM (devices/bixi/README.md):"
say "  gfbixi.mdt  c5490a348bde54c7bdf2552907c7cbe1da756beb2084ddb8cb1434b5156c03e9"
say "  gfbixi.b00  de5f420c5d307df084e99ad0ddfacc6b0c866326707f357d59b88e28888817db"
say "  gfbixi.b08  52436de554771736f12b4b53b25b84ff463a075637b09893da85bc2da56d21ed"
say "  libgf_hal.so 10f5d7d33967d3a0f20873ca91497a6b9fd4dc6c05dbcc8f914d41410bee333f"
for spec in   "c5490a348bde54c7bdf2552907c7cbe1da756beb2084ddb8cb1434b5156c03e9 /vendor/firmware_mnt/image/gfbixi.mdt gfbixi.mdt"   "de5f420c5d307df084e99ad0ddfacc6b0c866326707f357d59b88e28888817db /vendor/firmware_mnt/image/gfbixi.b00 gfbixi.b00"   "52436de554771736f12b4b53b25b84ff463a075637b09893da85bc2da56d21ed /vendor/firmware_mnt/image/gfbixi.b08 gfbixi.b08"   "10f5d7d33967d3a0f20873ca91497a6b9fd4dc6c05dbcc8f914d41410bee333f /odm/lib64/libgf_hal.so libgf_hal.so"; do
  set -- $spec
  got=$(sha256sum "$2" 2>/dev/null | cut -d' ' -f1 || true)
  if [ "$got" = "$1" ]; then say "hash MATCH: $3"; else say "hash MISMATCH/absent: $3 (got ${got:-none})"; fi
done

say ""
say "=== kernel messages for the TEE and fingerprint ==="
run dmesg
if [ -r /proc/last_kmsg ]; then
  say "--- /proc/last_kmsg matches ---"
  grep -iE 'qcomtee|QTEE|tee-fp|tee_fp|fingerprint|gfbixi|mitee|stock-firmware' /proc/last_kmsg >> "$OUT" 2>&1 || true
fi
# Filter the dmesg dump we already captured.
say "--- filtered (qcomtee|QTEE|tee-fp|tee_fp|fingerprint|gfbixi|mitee|stock-firmware) ---"
dmesg | grep -iE 'qcomtee|QTEE|tee-fp|tee_fp|fingerprint|gfbixi|mitee|stock-firmware' >> "$OUT" 2>&1 || true

say ""
say "=== Denial rootfs and its journals ==="
umount "$ROOT/sys" 2>/dev/null || true
umount "$ROOT/proc" 2>/dev/null || true
umount "$ROOT/dev" 2>/dev/null || true
umount "$ROOT" 2>/dev/null || true
mkdir -p "$ROOT"
if mount -t ext4 -o ro /dev/block/by-name/denial "$ROOT" 2>/dev/null; then
  say "mounted denial rootfs at $ROOT"
  run ls -l "$ROOT/usr/lib/phonewave-fingerprint/gf3626-qtee-worker" "$ROOT/usr/lib/phonewave-fingerprint/gf3626-worker" "$ROOT/usr/lib/systemd/system/gf3626-qtee-resident.service" "$ROOT/usr/lib/systemd/system/gf3626-resident.service" "$ROOT/usr/lib/systemd/system/multi-user.target.wants/gf3626-qtee-resident.service"
  say "--- sensor.conf / tail firmware from the last boot, if visible ---"
  for f in "$ROOT"/usr/lib/modules/*/fingerprint/sensor.conf "$ROOT"/usr/lib/modules/*/stock-firmware.conf; do
    [ -e "$f" ] || continue
    say "--- $f"
    cat "$f" >> "$OUT" 2>&1 || true
  done
  mkdir -p "$ROOT/dev" "$ROOT/proc" "$ROOT/sys"
  mount --bind /dev "$ROOT/dev" 2>/dev/null || true
  mount --bind /proc "$ROOT/proc" 2>/dev/null || true
  mount --bind /sys "$ROOT/sys" 2>/dev/null || true
  if [ -x "$ROOT/usr/bin/journalctl" ]; then
    say "--- boots ---"
    timeout 15 chroot "$ROOT" /usr/bin/journalctl -D /var/log/journal --list-boots --no-pager >> "$OUT" 2>&1 || true
    for B in '' -1 -2 -3; do
      say "--- journal boot ${B:-current}: qcomtee/tee-fp/fingerprint/gf3626/gfbixi/stock-firmware ---"
      if [ -z "$B" ]; then
        J=$(chroot "$ROOT" /usr/bin/journalctl -D /var/log/journal -o short-precise --no-pager 2>&1 || true)
      else
        J=$(chroot "$ROOT" /usr/bin/journalctl -D /var/log/journal -b "$B" -o short-precise --no-pager 2>&1 || true)
      fi
      echo "$J" | grep -iE 'qcomtee|QTEE|tee-fp|tee_fp|fingerprint|gf3626|gfbixi|mitee|stock-firmware|detect_sensor|init_finished|set_active_group|invoke cmd|load gfbixi|QSEEComCompat' >> "$OUT" || true
      if [ -z "$B" ]; then
        echo "$J" | grep -iE 'gf3626-qtee-resident|gf3626-worker' >> "$OUT" || true
      fi
    done
  else
    say "NO_JOURNALCTL_IN_DENIAL_ROOTFS"
  fi
  # If this script runs on a Denial kernel (qcomtee + tee-fp present), probe
  # the TA through the resident worker once; on the stock slot this is skipped.
  if [ -d /sys/bus/platform/drivers/qcomtee ] && [ -e /dev/tee0 ] && [ -e /dev/tee_fp ]; then
    say "--- live probe on this kernel ---"
    for P in 0 2; do
      say "--- gf3626-qtee-worker probe GF3626_PROFILE=$P ---"
      timeout 40 chroot "$ROOT" /usr/bin/env GF3626_PROFILE=$P /usr/lib/phonewave-fingerprint/gf3626-qtee-worker probe >> "$OUT" 2>&1 || echo "(exit $?)" >> "$OUT"
    done
  else
    say "not running a Denial kernel with qcomtee + tee-fp; skipped live probe"
  fi
  umount "$ROOT/sys" 2>/dev/null || true
  umount "$ROOT/proc" 2>/dev/null || true
  umount "$ROOT/dev" 2>/dev/null || true
  umount "$ROOT" 2>/dev/null || true
else
  say "could not mount /dev/block/by-name/denial"
fi

say ""
say "=== pstore files (last Denial crashes/console) ==="
for f in /sys/fs/pstore/*; do
  [ -e "$f" ] || continue
  say "--- $f"
  cat "$f" >> "$OUT" 2>&1 || true
done

say ""
say "=== done; pull /sdcard/Download/bixi_fingerprint_diag.txt ==="
echo "WROTE $OUT"
