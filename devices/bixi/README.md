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
