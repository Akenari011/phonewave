#!/bin/sh
# Boot-time sensor check for Xiaomi MIX Flip 2 (bixi).
#
# Run by bixi-sensor-check.service once steinerd and hexagonrpcd are up, or
# by hand while Denial is booted. It only reads and claims sensors for a few
# seconds; the full report goes to /var/log/bixi-sensor-check.txt and a
# concise verdict to stdout, which systemd puts in the journal.
#
# Bixi's sensors need a few seconds after hexagonrpcd has served the stock
# configuration, so the check waits for the sensor core to list the sensors
# and for steinerd to publish them before testing. The user holds the phone
# upright and still while the check starts (raw accel tells which core axis
# points up), then covers the top of the screen and rotates the phone during
# the live capture.
#
# Environment knobs exist for testing: BIXI_CHECK_* below.

umask 022

OUT=${BIXI_CHECK_LOG:-/var/log/bixi-sensor-check.txt}
RUN=${BIXI_CHECK_RUN:-/run/hexagonrpcd}
PERSIST=${BIXI_CHECK_PERSIST:-/run/persist}
WINDOW=${BIXI_CHECK_WINDOW:-20}
READY_WAIT=${BIXI_CHECK_READY_WAIT:-60}
STATUS_WAIT=${BIXI_CHECK_STATUS_WAIT:-15}
TMP=${TMPDIR:-/tmp}/bixi-sensor-check.$$

failn=0
warnn=0
done=0

mkdir -p "$TMP" 2>/dev/null || TMP=/tmp/bixi-sensor-check.$$
: > "$TMP/summary" 2>/dev/null
: > "$TMP/json-missing" 2>/dev/null

on_exit() {
  rc=$?
  if [ "$done" != 1 ]; then
    msg="bixi-sensor-check: ABORTED before the end (rc=$rc)"
    echo "$msg" >> "$OUT" 2>/dev/null
    echo "$msg"
  fi
  if [ -n "${PM:-}" ]; then
    umount "$PM" 2>/dev/null
    rmdir "$PM" 2>/dev/null
  fi
  rm -rf "$TMP" 2>/dev/null
  sync
}
trap on_exit EXIT
trap 'exit 143' TERM INT HUP

# say: detail file and journal. note: detail file only.
say() { printf '%s\n' "$*" >> "$OUT"; printf '%s\n' "$*"; }
note() { printf '%s\n' "$*" >> "$OUT"; }
# pass/fail/warn/info collect into the summary, which is written to the
# report and to the journal at the end; the say lines mark the phases.
pass() { echo "PASS: $*" >> "$TMP/summary"; }
fail() { failn=$((failn + 1)); echo "FAIL: $*" >> "$TMP/summary"; }
warn() { warnn=$((warnn + 1)); echo "WARN: $*" >> "$TMP/summary"; }
info() { echo "INFO: $*" >> "$TMP/summary"; }

# to SECONDS CMD...: run with a timeout when timeout(1) is installed.
to() {
  secs=$1
  shift
  if command -v timeout >/dev/null 2>&1; then timeout "$secs" "$@"; else "$@"; fi
}

# capture FILE LABEL CMD...: run a command into FILE, append it to the report.
capture() {
  f=$1
  label=$2
  shift 2
  printf '\n--- %s ---\n' "$label" >> "$OUT"
  to 25 "$@" > "$f" 2>&1
  rc=$?
  cat "$f" >> "$OUT" 2>/dev/null
  printf '(exit %s)\n' "$rc" >> "$OUT"
  return "$rc"
}

finish() {
  line="RESULT: PASS ($warnn warnings)"
  if [ "$failn" -gt 0 ]; then
    line="RESULT: FAIL ($failn failed, $warnn warnings)"
  fi
  printf '\n=== summary ===\n' >> "$OUT" 2>/dev/null
  cat "$TMP/summary" >> "$OUT" 2>/dev/null
  echo "$line" >> "$OUT" 2>/dev/null
  echo "bixi-sensor-check: ==== summary ===="
  cat "$TMP/summary" 2>/dev/null
  echo "bixi-sensor-check: $line"
  done=1
  sync
  if [ "$failn" -gt 0 ]; then exit 1; else exit 0; fi
}

: > "$OUT" 2>/dev/null || { echo "bixi-sensor-check: cannot write $OUT"; exit 1; }
say "bixi-sensor-check: start $(date '+%F %T %Z' 2>/dev/null)"
say "bixi-sensor-check: kernel $(uname -r 2>/dev/null)"
note "cmdline: $(cat /proc/cmdline 2>/dev/null)"
sync

command -v steinerctl >/dev/null 2>&1 || {
  fail "steinerctl not installed"
  finish
}

# ---------------------------------------------------------------------------
# 1. Services, mounts and the staged stock sensor files.
# ---------------------------------------------------------------------------
note ""
note "=== services and mounts ==="
printf '\n--- systemctl is-active steinerd hexagonrpcd@adsp ---\n' >> "$OUT"
to 15 systemctl is-active steinerd hexagonrpcd@adsp >> "$OUT" 2>&1
printf '(exit %s)\n' "$?" >> "$OUT"
printf '\n--- processes ---\n' >> "$OUT"
to 10 ps w 2>/dev/null | grep -E 'steinerd|hexagonrpcd|stock-sensors|adsprpc' >> "$OUT" 2>&1
printf '\n--- mounts (persist, odm, vendor, super) ---\n' >> "$OUT"
grep -E 'persist|odm|vendor|super' /proc/mounts >> "$OUT" 2>&1
printf '\n--- /dev fastrpc nodes ---\n' >> "$OUT"
ls -la /dev/fastrpc-* >> "$OUT" 2>&1

note ""
note "=== /run/hexagonrpcd (what hexagonrpcd serves the DSP) ==="
printf '\n--- ls -la %s ---\n' "$RUN" >> "$OUT"
ls -la "$RUN" >> "$OUT" 2>&1
printf '\n--- odm sensor config ---\n' >> "$OUT"
ls -la "$RUN/odm/sensors/config" >> "$OUT" 2>&1
printf '\n--- vendor sensor config ---\n' >> "$OUT"
ls -la "$RUN/sensors/config" >> "$OUT" 2>&1
printf '\n--- staged registry ---\n' >> "$OUT"
ls -la "$RUN/sensors/registry" >> "$OUT" 2>&1
printf '\n--- persist sensors ---\n' >> "$OUT"
if [ -d "$PERSIST/sensors" ]; then
  ls -la "$PERSIST/sensors" "$PERSIST/sensors/registry" >> "$OUT" 2>&1
  ls -la "$PERSIST/sensors/registry/factory_data" >> "$OUT" 2>&1
else
  # Denial does not mount persist at boot; stock-sensors mounted it only for
  # its own copy. Read it read-only for the listing, as stock-sensors does.
  PM=/tmp/bixi-sensor-check-persist.$$
  mkdir -p "$PM"
  if mount -o ro,noload /dev/disk/by-partlabel/persist "$PM" >> "$OUT" 2>&1; then
    ls -la "$PM/sensors" "$PM/sensors/registry" >> "$OUT" 2>&1
    ls -la "$PM/sensors/registry/factory_data" >> "$OUT" 2>&1
    umount "$PM" >> "$OUT" 2>&1
  else
    note "persist is not mounted and a read-only mount failed; the staged registry above is stock-sensors' copy"
  fi
  rmdir "$PM" 2>/dev/null || true
fi

# The configs bixi's own cores need. If one is absent, that driver is
# expected to be missing from steinerctl list.
ODM=$RUN/odm/sensors/config
core_missing=
for f in sns_oem_hinge_angle.json sns_flip_status.json \
  sm8750_lsm6dsv_0.json sm8750_lsm6dso_1.json \
  sm8750_ak991x_0.json sm8750_ak991x_1.json \
  sm8750_tcs3720_fb.json sm8750_spl07_0.json \
  sns_rotv.json sns_gyro_cal.json sns_mag_cal.json sns_amd.json sns_tilt.json; do
  [ -f "$ODM/$f" ] || core_missing="$core_missing $f"
done
if [ -n "$core_missing" ]; then
  fail "core sensor configs missing from $ODM:$core_missing"
else
  pass "core sensor configs staged in $ODM"
fi

# json.lst: what the ODM names, and what the DSP asks for that it does not
# ship. The ADSP opens a fixed superset of configs; missing ones are logged
# by hexagonrpcd as "Could not open /odm/etc/sensors/config/...".
listed=0
missing=0
misslist=
if [ -f "$ODM/json.lst" ]; then
  while IFS= read -r name || [ -n "$name" ]; do
    name=$(printf '%s' "$name" | tr -d '\r' | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')
    [ -n "$name" ] || continue
    case $name in \#*) continue ;; esac
    listed=$((listed + 1))
    if [ ! -e "$ODM/$name" ]; then
      missing=$((missing + 1))
      echo "$name" >> "$TMP/json-missing"
      misslist="$misslist $name"
    fi
  done < "$ODM/json.lst"
  note ""
  note "json.lst: names $listed configs; $missing not in odm"
  if [ "$missing" -gt 0 ]; then
    note "json.lst names not shipped by odm:$misslist"
    warn "odm json.lst names $missing configs that are not in the stock odm:$misslist"
  else
    pass "odm json.lst: all $listed named configs are staged"
  fi
else
  info "no json.lst in $ODM"
fi

if [ -d "$RUN/sensors/registry/factory_data" ]; then
  n=$(ls "$RUN/sensors/registry/factory_data" 2>/dev/null | wc -l | tr -d ' ')
  pass "factory_data staged ($n files)"
else
  info "factory_data not staged: persist has no sensors/registry/factory_data; proximity, light and pressure use driver defaults"
fi

# What hexagonrpcd itself reported missing this boot.
if command -v journalctl >/dev/null 2>&1; then
  journalctl -b -u hexagonrpcd@adsp.service -o cat --no-pager 2>/dev/null |
    grep 'Could not open' |
    sed 's/^Could not open //; s/: .*//' | sort -u > "$TMP/dsp-missing"
  dspn=$(grep -c . "$TMP/dsp-missing" 2>/dev/null || true)
  dspn=${dspn:-0}
  if [ "$dspn" -gt 0 ]; then
    dspjson=$(grep -c '\.json$' "$TMP/dsp-missing" 2>/dev/null || true)
    dsplib=$(grep -c '\.so$' "$TMP/dsp-missing" 2>/dev/null || true)
    dspjson=${dspjson:-0}
    dsplib=${dsplib:-0}
    note ""
    note "hexagonrpcd could not open $dspn paths ($dspjson json, $dsplib .so):"
    sed 's/^/  /' "$TMP/dsp-missing" >> "$OUT"
    inlist=0
    notinlist=
    while IFS= read -r p; do
      b=${p##*/}
      case $b in
        *.json)
          if grep -qx "$b" "$TMP/json-missing" 2>/dev/null; then
            inlist=$((inlist + 1))
          else
            notinlist="$notinlist $b"
          fi
          ;;
      esac
    done < "$TMP/dsp-missing"
    if [ "$inlist" -gt 0 ]; then
      warn "DSP asked for $inlist json configs that json.lst names but odm does not ship"
    fi
    if [ -n "$notinlist" ]; then
      info "DSP also probed configs not in json.lst or odm (optional drivers):$notinlist"
    fi
    if [ "$inlist" -eq 0 ]; then
      pass "every json config the DSP asked for outside json.lst is absent from stock odm (expected superset; no core config missing)"
    fi
  else
    info "hexagonrpcd reported no failed opens this boot"
  fi
fi

# ---------------------------------------------------------------------------
# 2. Wait until the sensor core lists the sensors and steinerd has them.
# ---------------------------------------------------------------------------
note ""
note "=== waiting for the sensor core and steinerd ==="
deadline=$(( $(date +%s) + READY_WAIT ))
ready=0
while [ "$(date +%s)" -lt "$deadline" ]; do
  to 15 steinerctl list accel rotv > "$TMP/ready" 2>&1
  if grep -q '^accel: [0-9a-f]' "$TMP/ready" && grep -q '^rotv: [0-9a-f]' "$TMP/ready"; then
    ready=1
    break
  fi
  sleep 2
done
if [ "$ready" = 1 ]; then
  note "sensor core lists accel and rotv (last probe:)"
  sed 's/^/  /' "$TMP/ready" >> "$OUT"
  deadline=$(( $(date +%s) + STATUS_WAIT ))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    to 15 steinerctl status > "$TMP/status-wait" 2>&1
    if grep -q '^HasOrientation=true$' "$TMP/status-wait" &&
       grep -q '^HasAccel=true$' "$TMP/status-wait" &&
       grep -q '^HasGyro=true$' "$TMP/status-wait" &&
       grep -q '^HasCompass=true$' "$TMP/status-wait" &&
       grep -q '^HasLight=true$' "$TMP/status-wait" &&
       grep -q '^HasProximity=true$' "$TMP/status-wait"; then
      break
    fi
    sleep 1
  done
else
  note "sensor core did not list accel and rotv within ${READY_WAIT}s; last probe:"
  sed 's/^/  /' "$TMP/ready" >> "$OUT"
  fail "sensor core did not list accel and rotv within ${READY_WAIT}s"
fi

# ---------------------------------------------------------------------------
# 3. steinerd's inventory: status properties and what the core offers.
# ---------------------------------------------------------------------------
capture "$TMP/status" "steinerctl status" steinerctl status
sv() { sed -n "s/^$1=//p" "$TMP/status" 2>/dev/null | head -n 1; }
sval() { v=$(sv "$1"); if [ -n "$v" ]; then printf '%s' "$v"; else printf '%s' "-"; fi; }

for p in HasOrientation HasAccel HasGyro HasCompass HasLight HasProximity; do
  v=$(sv "$p")
  case $v in
    true) pass "steinerd $p=true" ;;
    *) fail "steinerd $p=${v:-missing}" ;;
  esac
done
v=$(sv HasPressure)
case $v in
  true) pass "steinerd HasPressure=true" ;;
  *) warn "steinerd HasPressure=${v:-missing} (needs the steinerd build with SSC pressure; false on the old binary)" ;;
esac
info "steinerd values: Orientation=$(sval Orientation) Light=$(sval Light) Near=$(sval Near) Heading=$(sval Heading) HeadingAccuracy=$(sval HeadingAccuracy) Pressure=$(sval Pressure)"
info "steinerd USF-only properties: HasSteps=$(sval HasSteps) HasPickup=$(sval HasPickup) HasDoubleTwist=$(sval HasDoubleTwist) HasSignificantMotion=$(sval HasSignificantMotion) (false on a Qualcomm core is expected)"

capture "$TMP/list" "steinerctl list" steinerctl list
list_has() { grep -q "^$1: [0-9a-f]" "$TMP/list" 2>/dev/null; }
list_line() { sed -n "s/^$1: //p" "$TMP/list" 2>/dev/null | head -n 1; }
for t in accel gyro mag rotv ambient_light proximity; do
  if list_has "$t"; then
    pass "core offers $t: $(list_line "$t")"
  else
    fail "core does not offer $t"
  fi
done
for t in gyro_cal mag_cal pressure; do
  if list_has "$t"; then
    info "core offers $t: $(list_line "$t")"
  else
    warn "core does not offer $t"
  fi
done

capture "$TMP/hinge" "steinerctl list hinge_angle flip_status pressure" \
  steinerctl list hinge_angle flip_status pressure
lid=
grep -q '^hinge_angle: [0-9a-f]' "$TMP/hinge" && lid=hinge_angle
[ -n "$lid" ] || { grep -q '^flip_status: [0-9a-f]' "$TMP/hinge" && lid=flip_status; }
if [ -n "$lid" ]; then
  pass "core offers lid sensor $lid: $(sed -n "s/^$lid: //p" "$TMP/hinge" | head -n 1)"
else
  fail "core offers neither hinge_angle nor flip_status"
fi

# ---------------------------------------------------------------------------
# 4. Streams from the sensor core: raw accel and raw pressure (10 s each,
#    side by side). The phone should be upright and still here.
# ---------------------------------------------------------------------------
if [ "$ready" = 1 ]; then
  say "bixi-sensor-check: raw capture 10s: hold the phone upright and still"
  note ""
  note "=== raw accel 25 and raw pressure 1 (10 s each, side by side) ==="
  ( to 25 steinerctl raw accel 25 > "$TMP/raw-accel" 2>&1 ) &
  ap=$!
  ( to 25 steinerctl raw pressure 1 > "$TMP/raw-pressure" 2>&1 ) &
  pp=$!
  wait "$ap"
  wait "$pp"
  printf '\n--- raw accel 25 ---\n' >> "$OUT"
  cat "$TMP/raw-accel" >> "$OUT" 2>/dev/null
  printf '\n--- raw pressure 1 ---\n' >> "$OUT"
  cat "$TMP/raw-pressure" >> "$OUT" 2>/dev/null

  raw_events() { grep -c 'msg=' "$1" 2>/dev/null || true; }
  raw_floats() { grep 'msg=1025' "$1" 2>/dev/null | sed -n 's/.*1=\[\([^]]*\)\].*/\1/p' | tr ',' ' '; }

  an=$(raw_events "$TMP/raw-accel")
  an=${an:-0}
  if [ "$an" -gt 0 ]; then
    accel_sum=$(raw_floats "$TMP/raw-accel" | awk '
      { n++; x = $1 + 0; y = $2 + 0; z = $3 + 0; sx += x; sy += y; sz += z; lx = x; ly = y; lz = z }
      END {
        if (n == 0) { print "samples=0"; exit }
        mx = sx / n; my = sy / n; mz = sz / n
        ax = mx < 0 ? -mx : mx; ay = my < 0 ? -my : my; az = mz < 0 ? -mz : mz
        if (ay >= ax && ay >= az) d = (my >= 0 ? "+y" : "-y")
        else if (ax >= ay && ax >= az) d = (mx >= 0 ? "+x" : "-x")
        else d = (mz >= 0 ? "+z" : "-z")
        printf "samples=%d mean=%.2f,%.2f,%.2f last=%.2f,%.2f,%.2f dominant=%s\n", n, mx, my, mz, lx, ly, lz, d
      }')
    note "raw accel summary: $accel_sum"
    asamp=$(printf '%s' "$accel_sum" | sed -n 's/.*samples=\([0-9]*\).*/\1/p')
    adom=$(printf '%s' "$accel_sum" | sed -n 's/.*dominant=\([^ ]*\).*/\1/p')
    if [ "${asamp:-0}" -gt 0 ]; then
      pass "raw accel: $an events; $accel_sum"
      if [ "$adom" = "+y" ]; then
        pass "raw accel dominant axis +y: steinerd/top default (+y) matches an upright portrait phone"
      else
        warn "raw accel dominant axis $adom: if the phone was upright in portrait, the boot tail needs steinerd/top=$adom (currently +y by default)"
      fi
    else
      fail "raw accel: $an events but none is a msg=1025 float event"
    fi
  else
    fail "raw accel 25 produced no events"
    sed 's/^/  /' "$TMP/raw-accel" >> "$OUT"
  fi

  pn=$(raw_events "$TMP/raw-pressure")
  pn=${pn:-0}
  if [ "$pn" -gt 0 ]; then
    psum=$(raw_floats "$TMP/raw-pressure" | awk '
      { n++; v = $1 + 0; last = v }
      END { if (n == 0) print "samples=0"; else printf "samples=%d last=%.2f hPa\n", n, last }')
    psamp=$(printf '%s' "$psum" | sed -n 's/.*samples=\([0-9]*\).*/\1/p')
    note "raw pressure summary: $psum"
    if [ "${psamp:-0}" -gt 0 ]; then
      pass "raw pressure: $pn events; $psum"
      if raw_floats "$TMP/raw-pressure" | awk '{ v = $1 + 0; if (v < 700 || v > 1150) bad = 1 } END { exit bad }'; then
        pass "raw pressure value is in the plausible 700-1150 hPa range"
      else
        warn "raw pressure value is outside 700-1150 hPa; check the event's units/field"
      fi
    else
      warn "raw pressure: $pn events but none is a msg=1025 float event (inspect the raw output below)"
    fi
  else
    warn "raw pressure 1 produced no events (the core lists no working barometer?)"
    sed 's/^/  /' "$TMP/raw-pressure" >> "$OUT"
  fi

  # -------------------------------------------------------------------------
  # 5. Live D-Bus claims: orientation, acceleration, rotation rate, compass,
  #    light, proximity and pressure, while the phone is moved and covered.
  # -------------------------------------------------------------------------
  say "bixi-sensor-check: live capture ${WINDOW}s: cover/uncover the top of the screen and rotate the phone"
  note ""
  note "=== live capture (${WINDOW}s): watch orientation accel gyro compass light proximity pressure"
  note "=== and raw ambient_light / raw proximity side by side ==="
  if command -v timeout >/dev/null 2>&1; then
    timeout "$WINDOW" steinerctl watch orientation accel gyro compass light proximity pressure > "$TMP/watch" 2>&1 &
    wp=$!
    using_timeout=1
  else
    steinerctl watch orientation accel gyro compass light proximity pressure > "$TMP/watch" 2>&1 &
    wp=$!
    using_timeout=0
  fi
  sleep 2
  ( to 20 steinerctl raw ambient_light > "$TMP/raw-ambient" 2>&1 ) &
  lp=$!
  ( to 20 steinerctl raw proximity > "$TMP/raw-prox" 2>&1 ) &
  rp=$!
  wait "$lp"
  wait "$rp"
  if [ "$using_timeout" = 1 ]; then
    wait "$wp" 2>/dev/null
  else
    rest=$((WINDOW - 12))
    [ "$rest" -gt 0 ] || rest=1
    sleep "$rest"
    kill "$wp" 2>/dev/null || true
    wait "$wp" 2>/dev/null || true
  fi
  wn=$(grep -c '=' "$TMP/watch" 2>/dev/null || true)
  wn=${wn:-0}
  note "watch produced $wn property-change lines"
  if [ "$wn" -gt 0 ]; then
    awk '
      {
        for (i = 1; i <= NF; i++) {
          eq = index($i, "=")
          if (eq == 0) continue
          k = substr($i, 1, eq - 1)
          v = substr($i, eq + 1)
          if (k == "Orientation") { n_or++; if (!(v in seen_o)) { os = os (os == "" ? "" : ",") v; seen_o[v] = 1 } }
          else if (k == "Acceleration") { acc = v; n_acc++ }
          else if (k == "RotationRate") {
            rot = v; n_rot++
            n = split(v, r, ",")
            for (j = 1; j <= n; j++) { x = r[j] + 0; if (x < 0) x = -x; if (x > rotmax) rotmax = x }
          }
          else if (k == "Heading") { hd = v; n_hd++ }
          else if (k == "HeadingAccuracy") { ha = v; n_ha++ }
          else if (k == "Light") {
            lt = v; n_lt++
            if (!(v in seen_l)) { nl++; if (nl <= 8) ls = ls (ls == "" ? "" : ",") v; seen_l[v] = 1 }
          }
          else if (k == "Near") {
            nr = v; n_nr++
            if (!(v in seen_n)) { ns = ns (ns == "" ? "" : ",") v; seen_n[v] = 1 }
          }
          else if (k == "Pressure") { pr = v; n_pr++ }
        }
      }
      END {
        if (nl > 8) ls = ls ",..."
        printf "orientation_values=%s\n", (os == "" ? "-" : os)
        printf "orientation_changes=%d\n", n_or + 0
        printf "accel_count=%d\n", n_acc + 0
        printf "accel_last=%s\n", (acc == "" ? "-" : acc)
        printf "gyro_count=%d\n", n_rot + 0
        printf "gyro_last=%s\n", (rot == "" ? "-" : rot)
        printf "gyro_max_component=%.3f\n", rotmax + 0
        printf "heading_count=%d\n", n_hd + 0
        printf "heading_last=%s\n", (hd == "" ? "-" : hd)
        printf "heading_accuracy=%s\n", (ha == "" ? "-" : ha)
        printf "light_count=%d\n", n_lt + 0
        printf "light_last=%s\n", (lt == "" ? "-" : lt)
        printf "light_values=%s\n", (ls == "" ? "-" : ls)
        printf "near_count=%d\n", n_nr + 0
        printf "near_last=%s\n", (nr == "" ? "-" : nr)
        printf "near_values=%s\n", (ns == "" ? "-" : ns)
        printf "pressure_count=%d\n", n_pr + 0
        printf "pressure_last=%s\n", (pr == "" ? "-" : pr)
      }' "$TMP/watch" > "$TMP/watch-summary"
    cat "$TMP/watch-summary" >> "$OUT"
    wv() { sed -n "s/^$1=//p" "$TMP/watch-summary" 2>/dev/null | head -n 1; }
    wval() { v=$(wv "$1"); if [ -n "$v" ]; then printf '%s' "$v"; else printf '%s' "-"; fi; }
    n=$(wv accel_count)
    if [ "${n:-0}" -gt 0 ]; then
      pass "D-Bus orientation/accel: $n Acceleration updates, last $(wval accel_last); orientation seen: $(wval orientation_values)"
    else
      fail "D-Bus orientation/accel: no Acceleration updates while claimed"
    fi
    n=$(wv gyro_count)
    if [ "${n:-0}" -gt 0 ]; then
      if awk -v m="$(wval gyro_max_component)" 'BEGIN { exit !(m + 0 > 0.2) }'; then
        pass "D-Bus gyro: $n RotationRate updates, moved (max component $(wval gyro_max_component) rad/s)"
      else
        warn "D-Bus gyro: $n RotationRate updates but no rotation seen (max component $(wval gyro_max_component) rad/s); phone was still"
      fi
    else
      fail "D-Bus gyro: no RotationRate updates while claimed"
    fi
    n=$(wv heading_count)
    if [ "${n:-0}" -gt 0 ]; then
      pass "D-Bus compass: $n Heading updates, last $(wval heading_last) deg, accuracy $(wval heading_accuracy)"
    else
      warn "D-Bus compass: no Heading changes (the phone was still or heading did not change); rotate the phone in the capture window"
    fi
    lv=$(wval light_values)
    case "$lv" in
      -|"") warn "D-Bus light: no Light changes (on-change sensor; cover the top of the screen during the capture)" ;;
      *,*) pass "D-Bus light: values $lv lux" ;;
      *) warn "D-Bus light: only $lv lux seen; cover and uncover the top of the screen during the capture" ;;
    esac
    nv=$(wval near_values)
    case "$nv" in
      true,false|false,true) pass "D-Bus proximity: Near toggled ($nv)" ;;
      -|"") warn "D-Bus proximity: no Near changes (cover and uncover the top of the screen during the capture)" ;;
      *) warn "D-Bus proximity: only Near=$nv seen; cover and uncover the top of the screen during the capture" ;;
    esac
    n=$(wv pressure_count)
    if [ "${n:-0}" -gt 0 ]; then
      pass "D-Bus pressure: $n Pressure updates, last $(wval pressure_last) hPa"
    elif [ "$(sv HasPressure)" = "true" ]; then
      warn "D-Bus pressure: claimed but no Pressure updates (expected one per second)"
    else
      warn "D-Bus pressure: not delivered (HasPressure=false: old steinerd without SSC pressure, or no barometer)"
    fi
  else
    warn "steinerctl watch produced no output; see journal for steinerd errors"
    sed 's/^/  /' "$TMP/watch" >> "$OUT"
  fi

  printf '\n--- raw ambient_light (on-change, 10 s) ---\n' >> "$OUT"
  cat "$TMP/raw-ambient" >> "$OUT" 2>/dev/null
  printf '\n--- raw proximity (on-change, 10 s) ---\n' >> "$OUT"
  cat "$TMP/raw-prox" >> "$OUT" 2>/dev/null
  la=$(grep -c 'msg=' "$TMP/raw-ambient" 2>/dev/null || true)
  la=${la:-0}
  if [ "$la" -gt 0 ]; then
    lal=$(grep 'msg=1025' "$TMP/raw-ambient" | tail -n 1)
    pass "raw ambient_light: $la events; last: $lal"
  else
    warn "raw ambient_light: no events (on-change; cover the sensor during the capture window)"
  fi
  pa=$(grep -c 'msg=' "$TMP/raw-prox" 2>/dev/null || true)
  pa=${pa:-0}
  if [ "$pa" -gt 0 ]; then
    pv=$(grep 'msg=769' "$TMP/raw-prox" | sed -n 's/.* 1=\([0-9]*\).*/\1/p' | sort -u | tr '\n' ' ')
    case "$pv" in
      *0*1*|*1*0*) pass "raw proximity: $pa events; values seen: $pv" ;;
      *) warn "raw proximity: $pa events, only value(s) $pv; cover and uncover the sensor" ;;
    esac
  else
    warn "raw proximity: no events (on-change; cover the sensor during the capture window)"
  fi
else
  note "live captures skipped: the sensor core is not ready"
fi

# ---------------------------------------------------------------------------
# 6. The services' own logs, then the summary.
# ---------------------------------------------------------------------------
if command -v journalctl >/dev/null 2>&1; then
  note ""
  note "=== journal: hexagonrpcd@adsp and steinerd (last 40 lines) ==="
  to 20 journalctl -b -u hexagonrpcd@adsp.service -u steinerd.service \
    -o short-precise --no-pager -n 40 >> "$OUT" 2>&1
fi
finish
