#!/bin/bash
# Automated unit tests for bixi-speakers using a stateful mock amixer
# that emits real alsa-utils 1.2.9 "0x%02x" BYTES control values by default.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TARGET="$SCRIPT_DIR/bixi-speakers"
TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

MOCK_AMIXER="$TMPDIR/mock-amixer"
cat << 'MOCKEOF' > "$MOCK_AMIXER"
#!/usr/bin/env python3
import json
import os
import sys

state_path = os.environ["MOCK_AMIXER_STATE"]
log_path = os.environ["MOCK_AMIXER_LOG"]

if os.path.exists(state_path):
    with open(state_path, "r") as f:
        state = json.load(f)
else:
    state = {}

args = sys.argv[1:]
i = 0
card = None
while i < len(args):
    if args[i] == "-q":
        i += 1
    elif args[i] == "-c":
        card = args[i + 1]
        i += 2
    else:
        break

cmd = args[i]
rest = args[i + 1:]

if cmd == "cset":
    name_arg = rest[0]
    assert name_arg.startswith("name="), f"bad cset arg: {name_arg}"
    ctl = name_arg[len("name="):]
    val = rest[1]
    with open(log_path, "a") as lf:
        lf.write(f"cset|{card}|{ctl}|{val}\n")

    # Optional one-shot fault injection (e.g. fail TB AMP Enable Switch=on after B/TF armed).
    fail_ctl = os.environ.get("MOCK_FAIL_ONCE_CTL", "")
    fail_val = os.environ.get("MOCK_FAIL_ONCE_VAL", "")
    if fail_ctl and ctl == fail_ctl and (not fail_val or val == fail_val):
        if not state.get("_FAULT_INJECTED"):
            state["_FAULT_INJECTED"] = True
            with open(state_path, "w") as f:
                json.dump(state, f)
            print(f"amixer: injected EIO on {ctl}={val}", file=sys.stderr)
            sys.exit(1)

    state[ctl] = val

    # Simulate cs35l43_cal_data_put writing XM CAL_R / CAL_STATUS on DSP.
    if ctl.endswith(" CAL_DATA"):
        amp = ctl.split()[0]
        parts = [int(x) for x in val.split(",")]
        assert len(parts) == 20, f"expected 20 bytes in CAL_DATA, got {len(parts)}"
        ambient = parts[16]
        cal_status = parts[17]
        cal_r = parts[18] | (parts[19] << 8)
        fail_r_amp = os.environ.get("MOCK_FAIL_CAL_R_AMP", "")
        fail_st_amp = os.environ.get("MOCK_FAIL_CAL_STATUS_AMP", "")
        if amp == fail_r_amp:
            cal_r = cal_r ^ 0x55
        if amp == fail_st_amp:
            cal_status = 0
        state[f"{amp} DSP1 Protection 5f210 CAL_R_INT"] = cal_r
        state[f"{amp} DSP1 Protection 5f210 CAL_STATUS_INT"] = cal_status
        state[f"{amp} DSP1 Protection 5f210 CAL_AMBIENT_INT"] = ambient

    with open(state_path, "w") as f:
        json.dump(state, f)
    sys.exit(0)

if cmd == "cget":
    name_arg = rest[0]
    assert name_arg.startswith("name="), f"bad cget arg: {name_arg}"
    ctl = name_arg[len("name="):]
    with open(log_path, "a") as lf:
        lf.write(f"cget|{card}|{ctl}\n")
    if ctl.endswith(" CAL_AMBIENT"):
        v = int(state.get(f"{ctl}_INT", 25))
    elif ctl.endswith(" CAL_R"):
        v = int(state.get(f"{ctl}_INT", 0))
    elif ctl.endswith(" CAL_STATUS"):
        v = int(state.get(f"{ctl}_INT", 0))
    else:
        print(f"unknown cget control: {ctl}", file=sys.stderr)
        sys.exit(1)
    b0 = (v >> 24) & 0xff
    b1 = (v >> 16) & 0xff
    b2 = (v >> 8) & 0xff
    b3 = v & 0xff
    print(f"numid=1,iface=MIXER,name='{ctl}'")
    print("  ; type=BYTES,access=r-------,values=4")
    fmt = os.environ.get("MOCK_AMIXER_BYTES_FMT", "hex")
    if fmt == "dec":
        print(f"  : values={b0},{b1},{b2},{b3}")
    else:
        print(f"  : values=0x{b0:02x},0x{b1:02x},0x{b2:02x},0x{b3:02x}")
    sys.exit(0)

print(f"unsupported mock amixer command: {cmd}", file=sys.stderr)
sys.exit(1)
MOCKEOF
chmod 0755 "$MOCK_AMIXER"

make_fw_dir() {
    local d="$1"
    rm -rf "$d"
    mkdir -p "$d"
    printf "WMFW" > "$d/cs35l43-dsp1-spk-prot-xiaomi-bixi.wmfw"
    printf "BINB" > "$d/cs35l43-dsp1-spk-prot-xiaomi-bixi-b.bin"
    printf "BINTF" > "$d/cs35l43-dsp1-spk-prot-xiaomi-bixi-tf.bin"
    printf "BINTB" > "$d/cs35l43-dsp1-spk-prot-xiaomi-bixi-tb.bin"
}

write_u32_le() {
    python3 -c 'import struct, sys; open(sys.argv[1], "wb").write(struct.pack("<" + "I" * (len(sys.argv) - 2), *[int(x) for x in sys.argv[2:]]))' "$@"
}

assert_all_muted() {
    local state_file="$1"
    python3 - "$state_file" << 'PYEOF'
import json, sys
s = json.load(open(sys.argv[1]))
for a in ("B", "TF", "TB"):
    assert s.get(f"{a} AMP Enable Switch") == "off", f"{a} not muted: {s}"
    assert s.get(f"{a} PCM Source") == "Zero", f"{a} PCM Source not Zero: {s}"
PYEOF
}

assert_no_dsp_firmware_touched() {
    local log_file="$1"
    if grep -q "DSP1 Firmware" "$log_file"; then
        echo "FAIL: DSP1 Firmware was touched despite invalid config!" >&2
        cat "$log_file" >&2
        exit 1
    fi
}

TOTAL=0
run_case() {
    local name="$1"
    local expect_rc="$2"
    shift 2
    local case_dir="$TMPDIR/$name"
    mkdir -p "$case_dir"
    local state_file="$case_dir/state.json"
    local log_file="$case_dir/amixer.log"
    rm -f "$state_file" "$log_file"

    set +e
    MOCK_AMIXER_STATE="$state_file" \
    MOCK_AMIXER_LOG="$log_file" \
    BIXI_SPEAKERS_AMIXER="$MOCK_AMIXER" \
    BIXI_SPEAKERS_CONF="$case_dir/no-conf" \
    "$@" "$TARGET" >"$case_dir/out.log" 2>"$case_dir/err.log"
    local rc=$?
    set -e

    if [[ "$expect_rc" == "0" && "$rc" != "0" ]]; then
        echo "FAIL [$name]: expected rc=0, got rc=$rc" >&2
        cat "$case_dir/err.log" >&2
        exit 1
    fi
    if [[ "$expect_rc" != "0" && "$rc" == "0" ]]; then
        echo "FAIL [$name]: expected non-zero rc, got rc=0" >&2
        exit 1
    fi
    if [[ "$expect_rc" != "0" && -f "$state_file" ]]; then
        assert_all_muted "$state_file"
    fi
    TOTAL=$((TOTAL + 1))
    echo "PASS [$name] (rc=$rc)"
}

FW_OK="$TMPDIR/fw_ok"
make_fw_dir "$FW_OK"
CAL_OK="$TMPDIR/cal_ok.bin"
write_u32_le "$CAL_OK" 8123 9234 7345

# 1a. Normal 12-byte 3-amp flow (default real alsa-utils 0x%02x hex BYTES format)
run_case normal_3amp_hex 0 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK"

python3 - "$TMPDIR/normal_3amp_hex/state.json" "$TMPDIR/normal_3amp_hex/amixer.log" << 'PYEOF'
import json, sys
s = json.load(open(sys.argv[1]))
log = open(sys.argv[2]).read().splitlines()
assert log[0] == "cset|Xiaomi-MIX-Flip-2|B AMP Enable Switch|off"
assert log[1] == "cset|Xiaomi-MIX-Flip-2|B PCM Source|Zero"
assert log[2] == "cset|Xiaomi-MIX-Flip-2|TF AMP Enable Switch|off"
assert log[3] == "cset|Xiaomi-MIX-Flip-2|TF PCM Source|Zero"
assert log[4] == "cset|Xiaomi-MIX-Flip-2|TB AMP Enable Switch|off"
assert log[5] == "cset|Xiaomi-MIX-Flip-2|TB PCM Source|Zero"
expected_r = {"B": 8123, "TF": 9234, "TB": 7345}
for a, r in expected_r.items():
    assert s[f"{a} DSP1 Firmware"] == "Protection"
    assert s[f"{a} DSP1 Preload Switch"] == "on"
    assert s[f"{a} DSP1 Protection 5f210 CAL_R_INT"] == r
    assert s[f"{a} DSP1 Protection 5f210 CAL_STATUS_INT"] == 1
    assert s[f"{a} DSP RX1 Source"] == "ASPRX1"
    assert s[f"{a} DSP RX2 Source"] == "ASPRX1"
    assert int(s[f"{a} Amp Gain"]) == 18
    assert int(s[f"{a} Digital PCM Volume"]) == 409
    assert s[f"{a} PCM Source"] == "DSP"
    assert s[f"{a} AMP Enable Switch"] == "on"
PYEOF

# 1b. Decimal BYTES compatibility case
run_case decimal_bytes_compat 0 env \
    MOCK_AMIXER_BYTES_FMT="dec" \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK"

# 1c. Custom valid slot mapping via env (TF:0,TB:1,B:2)
run_case custom_slot_map 0 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    BIXI_SPEAKERS_CAL_MAP="TF:0,TB:1,B:2" \
    BIXI_SPEAKERS_AMP_GAIN="16" \
    BIXI_SPEAKERS_PCM_VOL="400"

python3 - "$TMPDIR/custom_slot_map/state.json" << 'PYEOF'
import json, sys
s = json.load(open(sys.argv[1]))
assert s["TF DSP1 Protection 5f210 CAL_R_INT"] == 8123
assert s["TB DSP1 Protection 5f210 CAL_R_INT"] == 9234
assert s["B DSP1 Protection 5f210 CAL_R_INT"] == 7345
assert int(s["B Amp Gain"]) == 16
assert int(s["B Digital PCM Volume"]) == 400
PYEOF

# 2a. Missing firmware file -> fail-closed muted
FW_MISSING="$TMPDIR/fw_missing"
make_fw_dir "$FW_MISSING"
rm -f "$FW_MISSING/cs35l43-dsp1-spk-prot-xiaomi-bixi-tb.bin"
run_case missing_firmware 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_MISSING" \
    BIXI_SPEAKERS_CAL="$CAL_OK"

# 2b. Dangling firmware symlink -> fail-closed muted
FW_DANGLING="$TMPDIR/fw_dangling"
make_fw_dir "$FW_DANGLING"
rm -f "$FW_DANGLING/cs35l43-dsp1-spk-prot-xiaomi-bixi.wmfw"
ln -s "$TMPDIR/does-not-exist.wmfw" "$FW_DANGLING/cs35l43-dsp1-spk-prot-xiaomi-bixi.wmfw"
run_case dangling_fw_symlink 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_DANGLING" \
    BIXI_SPEAKERS_CAL="$CAL_OK"

# 3a. Short calibration file (8 bytes) -> fail-closed muted
CAL_SHORT="$TMPDIR/cal_short.bin"
write_u32_le "$CAL_SHORT" 8123 9234
run_case short_cal_8b 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_SHORT"

# 3b. Oversized calibration file (16 bytes) -> fail-closed muted
CAL_LONG="$TMPDIR/cal_long.bin"
write_u32_le "$CAL_LONG" 8123 9234 7345 6456
run_case long_cal_16b 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_LONG"

# 3c. All-zero 12-byte calibration file -> fail-closed muted
CAL_ZERO="$TMPDIR/cal_zero.bin"
write_u32_le "$CAL_ZERO" 0 0 0
run_case zero_cal_12b 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_ZERO"

# 3d. Out-of-u16-range calibration value -> fail-closed muted
CAL_OOB="$TMPDIR/cal_oob.bin"
write_u32_le "$CAL_OOB" 8123 70000 7345
run_case oob_cal_u16 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OOB"

# 3e. Symlink calibration file -> fail-closed muted
CAL_SYMLINK="$TMPDIR/cal_symlink.bin"
ln -s "$CAL_OK" "$CAL_SYMLINK"
run_case symlink_cal 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_SYMLINK"

# 4a. Readback CAL_R mismatch on TF -> fail-closed muted
run_case readback_cal_r_mismatch 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    MOCK_FAIL_CAL_R_AMP="TF"

# 4b. Readback CAL_STATUS != 1 on TB -> fail-closed muted
run_case readback_cal_status_fail 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    MOCK_FAIL_CAL_STATUS_AMP="TB"

# 4c. One-shot failure on TB AMP Enable Switch=on after B/TF armed -> EXIT trap re-mutes all 3
run_case oneshot_tb_arm_fail_remute 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    MOCK_FAIL_ONCE_CTL="TB AMP Enable Switch" \
    MOCK_FAIL_ONCE_VAL="on"

python3 - "$TMPDIR/oneshot_tb_arm_fail_remute/amixer.log" "$TMPDIR/oneshot_tb_arm_fail_remute/state.json" << 'PYEOF'
import json, sys
log = open(sys.argv[1]).read().splitlines()
s = json.load(open(sys.argv[2]))
assert "cset|Xiaomi-MIX-Flip-2|B AMP Enable Switch|on" in log
assert "cset|Xiaomi-MIX-Flip-2|TF AMP Enable Switch|on" in log
assert "cset|Xiaomi-MIX-Flip-2|TB AMP Enable Switch|on" in log
for a in ("B", "TF", "TB"):
    assert s[f"{a} AMP Enable Switch"] == "off", f"{a} not re-muted: {s}"
    assert s[f"{a} PCM Source"] == "Zero", f"{a} PCM Source not Zero: {s}"
PYEOF

# 5a. Invalid duplicate slot mapping -> fail-closed muted
run_case invalid_dup_slot_map 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    BIXI_SPEAKERS_CAL_MAP="B:0,TF:0,TB:2"

# 5b. Invalid out-of-range slot mapping -> fail-closed muted
run_case invalid_oob_slot_map 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    BIXI_SPEAKERS_CAL_MAP="B:0,TF:1,TB:3"

# 5c. Excessive Amp Gain (>18) -> fail-closed muted
run_case excessive_amp_gain 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    BIXI_SPEAKERS_AMP_GAIN="19"

# 5d. Excessive Digital PCM Volume (>409) -> fail-closed muted
run_case excessive_pcm_vol 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    BIXI_SPEAKERS_PCM_VOL="410"

# 6a. Leading-zero octal fail-open regression: AMP_GAIN=099 & DIGITAL_PCM_VOLUME=0458
CONF_OCTAL="$TMPDIR/octal_099_0458.conf"
cat << 'EOF' > "$CONF_OCTAL"
AMP_GAIN=099
DIGITAL_PCM_VOLUME=0458
EOF
chmod 0644 "$CONF_OCTAL"
run_case octal_bypass_099_0458 1 env \
    BIXI_SPEAKERS_CONF="$CONF_OCTAL" \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK"
assert_no_dsp_firmware_touched "$TMPDIR/octal_bypass_099_0458/amixer.log"

# 6b. Leading-zero AMP_GAIN=08 -> fail-closed before DSP1 Firmware
run_case octal_amp_gain_08 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    BIXI_SPEAKERS_AMP_GAIN="08"
assert_no_dsp_firmware_touched "$TMPDIR/octal_amp_gain_08/amixer.log"

# 6c. Leading-zero AMP_GAIN=020 -> fail-closed before DSP1 Firmware
run_case octal_amp_gain_020 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    BIXI_SPEAKERS_AMP_GAIN="020"
assert_no_dsp_firmware_touched "$TMPDIR/octal_amp_gain_020/amixer.log"

# 6d. Leading-zero DIGITAL_PCM_VOLUME=09 -> fail-closed before DSP1 Firmware
run_case octal_pcm_vol_09 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    BIXI_SPEAKERS_PCM_VOL="09"
assert_no_dsp_firmware_touched "$TMPDIR/octal_pcm_vol_09/amixer.log"

# 7a. Invalid CARD characters -> fail-closed without calling amixer with unsafe card
run_case invalid_card_chars 1 env \
    BIXI_SPEAKERS_CARD='bad;id' \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK"
if [[ -f "$TMPDIR/invalid_card_chars/amixer.log" ]]; then
    echo "FAIL [invalid_card_chars]: amixer was invoked with unsafe CARD!" >&2
    exit 1
fi

# 7b. Group-writable config file -> fail-closed
CONF_GW="$TMPDIR/group_writable.conf"
printf 'AMP_GAIN=16\n' > "$CONF_GW"
chmod 0664 "$CONF_GW"
run_case group_writable_conf 1 env \
    BIXI_SPEAKERS_CONF="$CONF_GW" \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK"
assert_no_dsp_firmware_touched "$TMPDIR/group_writable_conf/amixer.log"

# 8a. 64-bit integer wrap-around regression via config file (2^64+18 and 2^64+1)
CONF_U64="$TMPDIR/u64_wrap.conf"
cat << 'EOF' > "$CONF_U64"
AMP_GAIN=18446744073709551634
DIGITAL_PCM_VOLUME=18446744073709551617
EOF
chmod 0644 "$CONF_U64"
run_case u64_wrap_amp_gain_and_pcm_vol_conf 1 env \
    BIXI_SPEAKERS_CONF="$CONF_U64" \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK"
assert_no_dsp_firmware_touched "$TMPDIR/u64_wrap_amp_gain_and_pcm_vol_conf/amixer.log"

# 8b. 64-bit integer wrap-around regression via environment variables
run_case u64_wrap_amp_gain_and_pcm_vol_env 1 env \
    BIXI_SPEAKERS_FW_DIR="$FW_OK" \
    BIXI_SPEAKERS_CAL="$CAL_OK" \
    BIXI_SPEAKERS_AMP_GAIN="18446744073709551634" \
    BIXI_SPEAKERS_PCM_VOL="18446744073709551617"
assert_no_dsp_firmware_touched "$TMPDIR/u64_wrap_amp_gain_and_pcm_vol_env/amixer.log"

echo "ALL bixi-speakers tests passed ($TOTAL/$TOTAL)"
