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
- **Audio**: `wcd939x` + 3x `cirrus,cs35l43` (`0x28`, `0x29`, `0x2a`)
- **Wi-Fi / BT**: WCN7860 (`peach_v2`, PCI `17cb:110e`)
- **Haptics**: `qcom-spmi-haptics` (`pmih0108`)
- **Battery**: Dual `bq27z561` (3900 + 1265 mAh)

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
- `audio/Xiaomi-MIX-Flip-2.m4`: AudioReach topology matching the two enabled DAI links in `sm8750-xiaomi-bixi.dts` (`hw,0` = `MultiMedia1` -> `SECONDARY_TDM_RX_0` for 3x CS35L43, capped stream gain `VOL_CTRL_MAX=8192`; `hw,1` = `MultiMedia2` <- `VA_CODEC_DMA_TX_0` for LPASS VA DMIC0..5; defaults to 4-slot 32-bit TDM `0x0f` on lane 1 `gpio124` per FDT `qcom,tdm-max-slots = <4>`, with `-D TDM_NSLOTS=8 -D TDM_SLOT_MASK=0xff` option). Paired with `services/audio/ucm/ucm2/conf.d/sm8750/Xiaomi-MIX-Flip-2.conf` and `Qualcomm/sm8750/Xiaomi-MIX-Flip-2/HiFi.conf`. Not yet compiled to `.bin` in this workspace because `m4` and `alsatplg` are not installed in the container.
- `boot/tail/phone.conf`: enables `sensors=adsp` (`hexagonrpcd@adsp.service`), `ufs-boot-lpm=on`, and `runtime-pm-auto=a600000.usb,88e3000.phy`.
- `boot/tail/stock-firmware.conf`: binds `adsp*`, `cdsp*`, and `soccp.mbn` read-only from the booted slot's `modem` (`vfat`, `image/`) partition into `qcom/sm8750/xiaomi/bixi`.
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

1. **Vault & firmware verification (`boot/tail/stock-firmware.sha256`)**: unpack `private-firmware-vault.tar.gz` on a Linux workstation into `$PHONEWAVE_VAULT/bixi/firmware/tail/` (mapping `peach/` -> `ath12k/WCN7860/hw2.0/`, `gng*` -> `qca/`, `gen80000_*` + `vpu35_4v.mbn` -> `qcom/`), copy stock `boot_a.img` to `$PHONEWAVE_VAULT/bixi/stock/boot-template.img`, and pin `stock-firmware.sha256` against the slot's `modem` partition (never commit proprietary blobs or per-unit `persist/audio/crus_calr.*` to git).
2. **Audio verification on hardware**: compile `audio/Xiaomi-MIX-Flip-2.m4` via `boot/build-boot.sh` on a Linux host with `m4` + `alsatplg`, verify TDM slot framing (`TDM_NSLOTS=4` vs `8`) and CS35L43 protection/calibration (`crus_calr.{bin,txt}` across `B`, `TF`, `TB`), and identify which physical microphones map to `DMIC0..5`.
3. **ADSP SSC hinge/lid bridge**: stock Android detects folding via ADSP sensor fusion (`lsm6dsv` + `lsm6dso` + `ak0991x_soft_hall_0` -> `oem_hinge_angle` / `sns_flip_status`) rather than an AP GPIO. Stock CIT hardware tests measured an asymmetric hysteresis curve: `~179°` fully open, inner -> cover on close at `~5°` (magnetic soft-hall trigger), cover -> inner on open at `90°`. Implement this `~5° / 90°` state machine in the `libssc` / sensor-to-`SW_LID` bridge feeding Denial's `output_policy.rs` dual-DSI switcher.
4. **Sensor axis orientation (`boot/tail/steinerd/top`)**: verify upright screen axes with `steinerctl raw accel 25` and add `steinerd/top` if different from `+y`.
