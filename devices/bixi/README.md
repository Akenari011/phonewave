# Xiaomi MIX Flip 2 (bixi)

Bring-up on the shared devices kernel (linux-perpetua). Stock HyperOS with
SukiSU root stays untouched on **slot B**; Denial Mobile targets **slot A**.
The phone keeps its stock Android boot chain (`android-gki`, boot header v4,
`boot` + `init_boot` + `vendor_boot`), and the kernel replaces the
bootloader's device tree via `ARM64_FDT_HANDOFF`.

## Partitions & Safety

- Audited on live device (`OS4.0.4.0.XOHCNXM`, Android 17, Linux 6.6.118):
  all A/B boot-chain partitions (`boot`, `init_boot`, `vendor_boot`, `dtbo`,
  `vbmeta`, `vbmeta_system`, `imagefv`, `abl`, `xbl`, `xbl_config`) are
  populated and non-zero on both slots.
- **Keep slot B stock and untouched** until slot A has booted reliably and
  USB fastboot recovery is verified on a workstation.
- Never flash `vbmeta`, `dtbo`, `vendor_boot`, `abl`, `xbl`, or `persist`.

## Hardware Summary (verified from live FDT)

- **SoC**: Qualcomm SM8750 (Snapdragon 8 Elite / Sun)
- **Inner display**: `o8 42 02 0a prim`, 1224x2912, 24-120 Hz DSC command mode (`synaptics,tcm-spi` S3910P)
- **Cover display**: `o8 42 02 0a sec`, 1208x1392, 60/120 Hz DSC command mode (`goodix,brl-d` Goodix Berlin D)
- **USB-C**: USB 2.0 High-Speed only (`dwc3@a600000` capped at `high-speed`; no DisplayPort alt mode)
- **Audio**: 3x `cirrus,cs35l43` on `i2c_hub_0` (`0x40` `B`, `0x41` `TF`, `0x42` `TB`); stock `wcd939x` is disabled (`qcom,wcd-disabled`)
- **Wi-Fi / BT**: WCN7860 (`peach_v2`, PCI `17cb:110e`)
- **Haptics**: `qcom-spmi-haptics` (`pmih0108`)
- **Battery**: Dual `bq27z561` (3900 + 1265 mAh)
- **Fingerprint**: Goodix GF3626 (Milan) side capacitive on the power key, on QTEE (TA `gfbixi` from stock modem; see Fingerprint)

## Boot & Shared Userspace Architecture (vs. `pudding`)

`pudding` was brought up before Phonewave extracted shared early-boot and rootfs scaffolding, so it still carries device-local `boot/package.py`, `pudding-usb` (`pudding-usb.service`, `10-pudding-usb.network`), and `pudding-denial.service`. On current Phonewave (`image/` and `phonewave-system`), those responsibilities are shared across devices:

- `image/initramfs/init` (`image/init-boot`) brings up USB ECM+ACM gadget networking (`usb0` at `10.77.71.2/30`) during early boot.
- `phonewave-system` ships `denial.service`, `10-phone-usb.network`, `70-phone-usb.conf`, `51-phone-audio.conf`, `70-phone-power-key.conf`, and `70-phone-lid.conf`.
- `hapticd` ships a generic `70-hapticd-builtin.rules`.
- `image/boot-tail` builds the kernel-coupled tail from `boot/tail/` (`phone.conf`, `stock-firmware.conf`, `stock-firmware.sha256`, device firmware, and kernel-side units).

Therefore, `bixi` does **not** duplicate `boot/package.py`, `pudding-usb`, or `pudding-denial.service`; once a kernel release and vault inputs exist, `bixi` will adopt `boot/build-boot.sh` + `boot/tail/` like `erhai`.

## Userspace Configuration Skeleton

- `rootfs/usr/lib/udev/rules.d/70-bixi-touchscreen.rules`: binds the inner panel (`DSI-1`, 1224x2912) to mainline `synaptics_tcm_spi.c` (`"synaptics_tcm_touch"`) and the cover panel (`DSI-2`, 1208x1392) to mainline `goodix_berlin_core.c` (`"Goodix Berlin Capacitive TouchScreen"`, vs. stock Android `"goodix_ts"` and legacy `goodix.c` `"Goodix Capacitive TouchScreen"`).
- `rootfs/usr/lib/udev/rules.d/70-hapticd-qcom-spmi-haptics.rules`: explicit `hapticd` rule matching mainline `qcom-spmi-haptics.c` (`"qcom-spmi-haptics"`, vs. stock Android `"qcom-hv-haptics"`).
- `rootfs/usr/lib/systemd/logind.conf.d/bixi.conf`: lexicographically overrides `phonewave-system`'s `70-phone-lid.conf` (`'b' > '7'`) with `HandleLidSwitch=ignore`, `HandleLidSwitchExternalPower=ignore`, and `HandleLidSwitchDocked=ignore`, plus `HandlePowerKey=ignore` and `HandlePowerKeyLongPress=ignore`. Stock Android `lid_capture.txt` currently exposes no `SW_LID` input device.
- `rootfs/etc/wireplumber/wireplumber.conf.d/51-bixi-audio.conf`: enables `api.alsa.soft-mixer = true` and sets `device.description = "Xiaomi MIX Flip 2"` for `alsa_card.platform-sound` and `alsa_card.Xiaomi-MIX-Flip-2`.
- `audio/Xiaomi-MIX-Flip-2.m4`: AudioReach topology matching the two enabled DAI links in `sm8750-xiaomi-bixi.dts` (`hw,0` = `MultiMedia1` -> `SECONDARY_TDM_RX_0` for 3x CS35L43, capped stream gain `VOL_CTRL_MAX=8192`; `hw,1` = `MultiMedia2` <- `VA_CODEC_DMA_TX_0` for LPASS VA DMIC0..5; defaults to 4-slot 32-bit TDM `0x0f` on lane 1 `gpio124` per FDT `qcom,tdm-max-slots = <4>`, with `-D TDM_NSLOTS=8 -D TDM_SLOT_MASK=0xff` option; the DTS `dai-tdm-slot-*` values must be changed to match, since the kernel overrides the TDM endpoint from DT). Paired with `services/audio/ucm/ucm2/conf.d/sm8750/Xiaomi-MIX-Flip-2.conf` and `Qualcomm/sm8750/Xiaomi-MIX-Flip-2/HiFi.conf`. Not yet compiled to `.bin` in this workspace because `m4` and `alsatplg` are not installed in the container.
- `boot/tail/phone.conf`: enables `modem=dmail` (`dmail.service`) and `sensors=adsp` (`hexagonrpcd@adsp.service`), `ufs-boot-lpm=on`, and `runtime-pm-auto=a600000.usb,88e3000.phy`.
- `boot/tail/stock-firmware.conf`: binds `modem`/`modemfirmware` (both `vfat`, `image/`) read-only: ADSP/CDSP/SOCCP/IPA firmware at `qcom/sm8750/xiaomi/bixi`, the modem image and `modem_pr/` at `qcom/sm8750/xiaomi/bixi-modem`. It also mounts stock `odm` (`super/odm$slot`) at `/run/stock-firmware/odm`, read-only, for the fingerprint model weights (`odm/lib64/libgf_hal.so`); nothing from stock is copied into the tail.
- `boot/tail/fingerprint/sensor.conf`: Goodix GF3626 side capacitive sensor with `Worker=gf3626-qtee`, `Contact=sensor` (no overlay mark). Reads stock `modem/image/gfbixi.b00..b08` and `odm/lib64/libgf_hal.so` through `stock-firmware`; see Fingerprint.
- `boot/tail/phone.conf`: also enables `secure-storage=qseecom` and `gatekeeper=qseecom` for the legacy QSEECOM keymaster64/gatekeeper64 listeners the fingerprint auth token (HAT) and native PIN use.
- `boot/tail/dmail/device.toml`: the modem's data path for dmail: embedded IPA endpoint 1, AP to modem 2, modem to AP 24, QMAPv5 (the IPA v5.5 endpoints as on SM8550/Kaanapali).
- `boot/build-boot.sh`: compiles `Xiaomi-MIX-Flip-2-tplg.bin`, stages required vault firmware (`ath12k/WCN7860/hw2.0/`, `qca/gng*`, `qcom/gen80000_*`, `qcom/sm8750/xiaomi/bixi/{gen80000_zap.mbn,vpu35_4v.mbn}`), runs `image/boot-tail`, and packs `boot-$NAME.img` via `android-gki boot` (using either `$PERPETUA_BUILD/releases/devices-$N-bixi` or `$RELEASE_DIR`, e.g. extracted from CI artifact `bixi-kernel-devices-2`).

## Verified Stock Firmware Inventory

Audited from the live device survey (`/tmp/bixi-survey/share/fw_lists/` and `/proc/mounts`):

| Location / Partition | Verified Files |
|---|---|
| `/vendor/firmware_mnt/image/` (`modem_a/b`) | `adsp.mdt`, `adsp.b00`..`adsp.b56` (no `b27`/`b55`), `adsp_dtb.mdt`, `adsp_dtb.b00`..`b02`, `adspr.jsn`, `adsps.jsn`, `adspua.jsn`; `cdsp.mdt`, `cdsp.b00`..`cdsp.b15` (no `b14`), `cdsp_dtb.mdt`, `cdsp_dtb.b00`..`b02`, `cdspr.jsn`; `soccp.mbn`; `ipa_fws.mdt`, `ipa_fws.b00`..`b04`, `fw_ipa_gsi_5.5_p.elf`; `peach/` WLAN (`amss.bin`, `amss20.bin`, `aux_ucode*.elf`, `phy_ucode*.elf`, `bdwlan.elf`, `bdwlan.e01`..`.e40`, `bd_o8.elf`, `bd_o8gl.elf`, `regdb.bin`, `regdb_xiaomi.bin`, `Data.msc`, `Data20.msc`, `qdss_trace_config_v*.cfg`) |
| `/vendor/firmware/` | `gen80000_aqe.fw`, `gen80000_gmu.bin`, `gen80000_sqe.fw`; `wlan/qca_cld/peach_v2/{WCNSS_qcom_cfg.ini,wlan_mac.bin}` symlinks |
| `/odm/firmware/` | `cs35l43-dsp1-spk-prot.wmfw`, `{B,TF,TB}-cs35l43-dsp1-spk-prot.bin` (and `-delta-{handset,music,voice}{,-fold}-spk-prot.bin` variants); `gen80000_zap.mbn`, `vpu35_4v.mbn`, `vpu30_2v.mbn`, `evass.{mdt,mbn,b00..b19}`, `CAMERA_ICP*`; `goodix_firmware_bixi.bin`, `goodix_cfg_group_bixi.bin`, `o8/synaptics_spi_bixi.img` |
| `/vendor/etc/` | `wifi/peach_v2/WCNSS_qcom_cfg.ini`, `wifi/peach/WCNSS_qcom_cfg.ini`, `sensors/sns_reg_config`, `sensors/config/chre_dynamic_sensors.json`, `acdbdata/sun_mtp/MTP_acdb_cal.acdb`, `audio/sku_sun/` |

Additional locations audited via live survey (`extra_fw_and_sensors.txt`):
- `/vendor/bt_firmware/image/` (`bluetooth_a/b`): `brhbtfw{10,20}.{tlv,mbn,ver}`, `brhbtnv{10,20}.*`, `brhperifw*`, `gngbtfw{10,20}.*`, `gngbtnv{10,20}.*`, `gnguwbfw*`
- `/vendor/modem_firmware/image/` (`modemfirmware_a/b`): `modem.mdt` + `.b00`..`.b42`, `modem_dtb.mdt` + `.b00`..`.b02`, `modemr.jsn`, `modemuo.jsn`, `qdsp6m.qdb`, `modem_pr/mcfg/` & `modem_pr/so/`
- `/odm/etc/`: `acdbdata/Mi/Mi_acdb_cal.acdb`, `audio/sku_sun/mixer_paths_sun_mtp.xml`, `audio/audio_module_config_primary.xml`, `sensors/config/{sns_flip_status,sns_oem_hinge_angle,sm8750_default_sensors,sns_ccd_v6_0_sensors}.json`
- `/mnt/vendor/persist/`: `audio/crus_calr.bin` & `audio/crus_calr.txt` (CS35L43 speaker factory calibration), plus sensor calibration/registry (`sm8750_ak991x_1.json.ak0991x_soft_hall_0*`, `sm8750_lsm6dsv_0*`, `sm8750_lsm6dso_1*`, `sns_oem_hinge_angle*`, `sns_flip_status*`)

## Pending Bring-up & Verification (once PC + slot A testing are available)

1. **Vault & firmware verification (`boot/tail/stock-firmware.sha256`)**: unpack `private-firmware-vault.tar.gz` on a Linux workstation into `$PHONEWAVE_VAULT/bixi/firmware/tail/` (mapping `peach/` -> `ath12k/WCN7860/hw2.0/`, `gng*` -> `qca/`, `gen80000_*` + `vpu35_4v.mbn` -> `qcom/`), copy stock `boot_a.img` to `$PHONEWAVE_VAULT/bixi/stock/boot-template.img`, and pin `stock-firmware.sha256` against the slot's `modem` and `modemfirmware` partitions (paths relative to `firmware/`; never commit proprietary blobs or per-unit `persist/audio/crus_calr.*` to git).
2. **Audio verification on hardware**: compile `audio/Xiaomi-MIX-Flip-2.m4` via `boot/build-boot.sh` on a Linux host with `m4` + `alsatplg`, verify TDM slot framing (`TDM_NSLOTS=4` vs `8`) and CS35L43 protection/calibration (`crus_calr.{bin,txt}` across `B`, `TF`, `TB`), and identify which physical microphones map to `DMIC0..5`.
3. **ADSP SSC hinge/lid bridge**: stock Android detects folding via ADSP sensor fusion (`lsm6dsv` + `lsm6dso` + `ak0991x_soft_hall_0` -> `oem_hinge_angle` / `sns_flip_status`) rather than an AP GPIO. Stock CIT hardware tests measured an asymmetric hysteresis curve: `~179°` fully open, inner -> cover on close at `~5°` (magnetic soft-hall trigger), cover -> inner on open at `90°`. Implement this `~5° / 90°` state machine in the `libssc` / sensor-to-`SW_LID` bridge feeding Denial's `output_policy.rs` dual-DSI switcher.
4. **Sensor axis orientation (`boot/tail/steinerd/top`)**: verify upright screen axes with `steinerctl raw accel 25` and add `steinerd/top` if different from `+y`.

## Modem

Baseband is not up on devices-18, for three separate missing pieces:

1. **Kernel DT (`linux-perpetua`, outside this repo).** `sm8750.dtsi` leaves
   `&remoteproc_mpss` `status = "disabled"` and has no `qcom,rmtfs-mem`
   reservation; the board tree never overrides them. The boot log shows only
   `remoteproc0..2` (`adsp`, `cdsp`, `soccp`), no `modem` remoteproc, no
   `/dev/qcom_rmtfs_mem1` and no IPA. The driver already has
   `qcom,sm8750-mpss-pas`/`sm8750_mpss_resource` (auto_boot off, firmware
   `modem.mdt`/`modem_dtb.mdt`), and the kernel config builds the needed
   modules (`QCOM_Q6V5_PAS=m`, `QCOM_RMTFS_MEM=y`, `QRTR`, `QRTR_SMD=m`,
   `RPMSG_QCOM_GLINK_SMEM=m`), so only DT changes are required: enable
   `&remoteproc_mpss` with the firmware names below, and reserve a 4 MiB
   `qcom,rmtfs-mem` region (0xd7c00000, client-id 1, `QCOM_SCM_VMID_MSS_MSA`;
   free between `hwfence-shmem` and `tz_merged@d8000000` in the stock FDT).
   Mobile data additionally needs an IPA node (`qcom,sm8750-ipa` falling back
   to the SM8550 IPA v5.5 data for now, at the stock `0x3f40000` registers /
   `0x3e04000` GSI, `ipa_fws.mdt` and an IMEM slice at `0x14683000`). Bring
   baseband up first; the exact DT diff is in the bring-up hand-off.
2. **Firmware in the tail (`boot/tail/stock-firmware.conf`, `image/stock-firmware`).**
   `modem` holds only the DSP/IPA images; `modem.mdt` + `modem.b00..b42`,
   `modem_dtb.*`, `modem_pr/` and `modem_oem/` are in the separate
   `modemfirmware` vfat partition. `mounts` now mounts both and binds each
   `image/` to its own firmware directory (`overlayfs` cannot stack two vfat
   lowerdirs); `modem_pr/` must sit beside the modem's firmware because
   tqftpserv resolves `/readonly/firmware/image/modem_pr/` from the modem
   remoteproc's `firmware` path.
3. **Userspace path (`services/modem`).** `dmail.service` is only turned on
   when `phone.conf` has `modem=dmail`, and dmail stays off the bus without a
   device file. Both are now in the tail. `modem-setup` starts rmtfs (the
   phone's own `modemst1`, `modemst2`, `fsg`, `fsc`, read-only through
   `/dev/qcom_rmtfs_mem1`) and tqftpserv, waits for the IPA driver where the
   device tree describes one, then starts the modem. The generic packages
   already in the image carry dmail, qrtr, rmtfs and tqftpserv; only
   `/usr/lib/dmail/modem-setup` needs the updated script.

Bring-up checks on the phone (after a boot image with the kernel DT and tail):

```sh
# Slot A firmware must be present before rebooting into it.
adb shell su -c 'blockdev --getsize64 /dev/block/by-name/modem_a; blockdev --getsize64 /dev/block/by-name/modemfirmware_a'

# On Denial, as root (SSH): firmware, remoteproc, rmtfs, QRTR, dmail.
ls /usr/lib/modules/$(uname -r)/firmware/qcom/sm8750/xiaomi/bixi-modem/modem.mdt
ls -l /etc/dmail/device.toml 2>/dev/null || true   # must be absent, or the tail's file
grep -q ipa_expected /usr/lib/dmail/modem-setup && echo modem-setup-new || echo modem-setup-old
cat /sys/class/remoteproc/remoteproc*/name /sys/class/remoteproc/remoteproc*/state
ls -l /dev/qcom_rmtfs_mem1
systemctl status rmtfs tqftpserv dmail --no-pager
journalctl -u dmail -u rmtfs -u tqftpserv -b --no-pager
qrtr-lookup
dmailctl services
dmailctl status
```

`dmailctl data up APN` exercises the IPA/rmnet path once `rmnet_ipa0` appears;
without the IPA DT node, SIM/registration/SMS can still be tested but mobile
data cannot.

## Fingerprint

The MIX Flip 2's side (power-key) fingerprint sensor is a **Goodix GF3626
("Milan")** capacitive sensor. Stock bixi does not use Beanpod or MiTEE for
it: `/odm/bin/hw/mfp-daemon` loads Goodix's HAL (`/odm/lib64/hw/fingerprint.goodix.so`,
`libgf_hal.so`, `libgf_ca.so`), and `libgf_ca.so` starts the signed `gfbixi`
trustlet from stock modem (`/vendor/firmware_mnt/image/gfbixi.b00..b08`,
`QSEECom_start_app("/vendor/firmware_mnt/image", "gfbixi")`) and sends
`QSEECom_send_modified_cmd` commands. That is QTEE, not MiTEE: stock's
`mitee_dlkm` is an OP-TEE-derived TEE (`/dev/tee0`, `/odm/mitee/ta/*.ta`,
`tee-supplicant`) for TUI/other services. Linux only owns the 3.3 V rail,
reset and IRQ (stock `xiaomi-fp`/`mi_fp`: reset TLMM 111 active low, IRQ
TLMM 85 pull-down rising edge, supply `pm_humu_l9` 3.3 V); the sensor's SPI
bus belongs to QTEE.

Stock FDT evidence (`xiaomi_fingerprint`, `compatible = "xiaomi,xiaomi-fp"`,
`xiaomi,vendor_names = "O8_n1_141"`): `xiaomi,gpio_irq = <&tlmm 85>`,
pinctrl `fingerprint_reset_high/low` on gpio111, `fingerprint_irq_default` on
gpio85, `fp_3v3_vreg-supply` = `pm_humu_l9` (0x325aa0 = 3300000 uV, HPM).
Model weights in stock `odm/lib64/libgf_hal.so`: `__asp_Cap_A_5_bin`,
`__asp_Cap_B_3_bin`, `__asp_Cap_A_Retry_1_bin`, `__asp_Cap_B_Retry_1_bin`,
`DLWeightLightGF3626_4_0_0_2MisTouch` (tb373fu's older libgf_hal has
`A_4/B_2` + `DubaiB4`; the worker tries bixi's symbols first).

### Kernel (linux-perpetua, branch `bixi-fingerprint-kernel`, commit b49b1a583)

- `sm8750-xiaomi-bixi.dts`: root `fingerprint { compatible = "goodix,gf3626";
  reset-gpios = <&tlmm 111 GPIO_ACTIVE_LOW>; interrupt-gpios = <&tlmm 85
  GPIO_ACTIVE_HIGH>; vdd-supply = <&vreg_l9b_3p3>; pinctrl-0 =
  <&fingerprint_reset_default>, <&fingerprint_irq_default>; }`; PM8550 LDO9
  as `vreg_l9b_3p3` under `&apps_rsc regulators-0` (stock `rpmh-regulator-ldob9`/
  `pm_humu_l9`; no ldo9 existed in the bixi board tree); TLMM states on
  gpio111 (gpio, drive 2 mA, bias-disable) and gpio85 (gpio, drive 2 mA,
  bias-pull-down). `drivers/misc/tee-fp.c` already matches `goodix,gf3626`
  (5 ms settle after the 10 ms reset pulse) and exposes `/dev/tee_fp`.
- `devices/bixi/kernel.config`: `CONFIG_TEE_FP=y` and
  `CONFIG_QCOM_QSEECOM_APP=y` (legacy `/dev/qseecom_app` for keymaster64 /
  gatekeeper64 / RPMB+GPFS listeners). `CONFIG_QCOMTEE=y` is already in
  `qcom.config`; `qcom_scm` registers the `qcomtee` platform device
  (`/dev/tee0`) when QTEE answers the smcinvoke probe.

### Phonewave

- `services/fingerprint/gf3626/gf3626-qtee-worker.c` (built from
  `gf3626-worker.c` with `GF3626_QTEE`; `gf3626-ta.h` assembles the TA):
  loads `gfbixi` through `IQSEEComCompatAppLoader` on qcomtee `/dev/tee0`
  from stock `modem/image/gfbixi.b00..b08` assembled in memory, drives power/
  reset/IRQ via `/dev/tee_fp`, uploads the bixi model weights from stock
  `odm/lib64/libgf_hal.so`, and authorizes enrollment through Denial's root
  Gatekeeper broker. `GF3626_PROFILE=0` (default) sends the QSEECom
  modified-command header layout read from stock `libgf_ca.so` (seq, target,
  timestamp, command id and payload length; payload = 0x60-byte GF TA header
  + data in the shared buffer; status in response[0], errno in response[1]);
  `GF3626_PROFILE=2` sends the NX809J GUM5228-style QSEEComCompatApp
  envelope (CA header + payload in the memory object). If
  `GF_CMD_DETECT_SENSOR` fails on profile 0, `gf_ensure_init` retries once
  with profile 2 and logs which answered. `GF3626_TA_DIR` / `GF3626_HAL_SO`
  override the TA segment directory / model library path.
- `gf3626-qtee-resident.service`: keeps `gfbixi` loaded and the sensor
  initialized at boot (Type=notify, watchdog 30 s); `tail-units` enables it
  for `Worker=gf3626-qtee`. The helper still runs the worker one-shot when no
  resident socket is available.
- `boot/tail/fingerprint/sensor.conf`: `Worker=gf3626-qtee`,
  `Templates=5`, `Contact=sensor` (side capacitive; no mark, no
  `denial/fingerprint.json`).
- `image/recipes/fingerprint-phonewave/PKGBUILD`: builds/installs
  `gf3626-qtee-worker` and its unit; host tests now include
  `test-gf3626-assemble` (`test-assemble.c`, synthetic split ELF plus a real
  `gfbixi` when `GF3626_TEST_TA_DIR` is set).
- `stock-firmware.conf`: one-token addition to the modem layout,
  `odm=super/odm$slot`, for `libgf_hal.so`. `gfbixi` is read in place from
  `/run/stock-firmware/modem/image/`; no proprietary TA/firmware/model blob
  is committed or copied into the tail. (Branch `bixi-fingerprint` merges
  `bixi-modem`; the net diff against `bixi-modem` is this mount plus the
  files above and the README section.)
- Expected hashes for OS4.0.4.0.XOHCNXM (stock modem + odm, not committed):

  | File | SHA-256 |
  |---|---|
  | `gfbixi.mdt` | `c5490a348bde54c7bdf2552907c7cbe1da756beb2084ddb8cb1434b5156c03e9` |
  | `gfbixi.b00` | `de5f420c5d307df084e99ad0ddfacc6b0c866326707f357d59b88e28888817db` |
  | `gfbixi.b08` | `52436de554771736f12b4b53b25b84ff463a075637b09893da85bc2da56d21ed` |
  | `odm/lib64/libgf_hal.so` | `10f5d7d33967d3a0f20873ca91497a6b9fd4dc6c05dbcc8f914d41410bee333f` |

  Assembled `gfbixi.elf` from those segments is 9,867,352 bytes (checked by
  `test-gf3626-assemble`).

### Device test (no interactive SSH)

1. Boot Denial slot A once (the resident unit starts at boot; if
   `/dev/tee0` or `/dev/tee_fp` is absent the unit is skipped, which the
   journal records).
2. From a root shell on the phone (stock slot B root / `bixi_cafe_diag` flow),
   copy and run `devices/bixi/fingerprint-diag.sh`:
   `sh /data/local/tmp/bixi_fingerprint_diag.sh`, then pull
   `/sdcard/Download/bixi_fingerprint_diag.txt`.
   The script checks stock firmware presence/hashes, the running kernel's
   devices/drivers, mounts the Denial rootfs read-only and filters the last
   four Denial journals for `qcomtee|QTEE|tee-fp|tee_fp|gf3626|gfbixi|
   detect_sensor|init_finished|invoke cmd|stock-firmware`; it also lists the
   installed worker/unit. On a Denial kernel (qcomtee + tee-fp present) it
   runs `gf3626-qtee-worker probe` with both profiles.
3. Boot-time success looks like `qcomtee: QTEE version ...` (or
   `qcomtee QTEE version`) and
   `GF3626 resident session ready after ... ms` with no
   `gf3626-worker:` errors. Failure names the stage: `detect_sensor failed`
   (QSEEComCompatApp request/response layout: compare profile 0 vs 2),
   `init failed`, `model chunk N failed` (symbols/paths), `init_finished`,
   or `set_active_group`.
4. Functional check once the session is ready: `fprintd`/Settings enroll and
   unlock (or from a Denial root shell `gf3626-qtee-worker list` /
   `enroll`). `journalctl -u gf3626-qtee-resident -b` shows the worker's
   stderr.

### Unverified on device (first bring-up hypotheses)

- The exact QSEEComCompatApp request/response layout `gfbixi` expects
  (profile 0 derived from `libgf_ca.so` vs profile 2 from the GUM5228
  worker); `dmesg`/`journal` logs from step 2 decide it.
- Whether `gfbixi` alone suffices or the `fpapp`/`secauth` trustlets are
  also required by stock's `mfp-daemon` flow.
- Template storage: `gfbixi` uses Goodix's TEE storage
  (`gf_tee_storage`, names under `/data/vendor_de/0/fpdata/`). If
  `SAVE`/`ENUMERATE`/`AUTHENTICATE` return `GF_ERROR_OPEN_SECURE_OBJECT_FAILED`
  / `GF_ERROR_FILE_*`, add the QSEECOM storage listeners
  (`qseecom-secure-storage`, already enabled by `secure-storage=qseecom`)
  and/or a qcomtee file-service listener as the goodix worker uses.
- Reset settle: `tee-fp` uses 5 ms for `goodix,gf3626`; stock `mi_fp`
  defaults to 10 ms low/high. If detection is flaky, add a bixi-specific
  settle to `tee-fp`.
- HAT/enrollment needs `gatekeeper=qseecom` (and stock QTEE keymaster) in
  place before the first enrollment; verification of an existing template
  does not need the HAT.
