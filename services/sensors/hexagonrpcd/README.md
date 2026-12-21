# hexagonrpcd

linux-msm's [hexagonrpc](https://github.com/linux-msm/hexagonrpc), the
FastRPC server that hands the sensor drivers on the ADSP (or the SLPI)
their configuration when that DSP starts, built for the phones with
Phonewave's patches. steinerd needs it running from boot on every phone
whose sensors live on a Qualcomm DSP.

## Patches

| Patch | Why |
| --- | --- |
| `0001-rpcd-Serve-the-sensor-configuration-from-odm-too.patch` | Xiaomi's ADSP firmware reads its sensor JSON files from `/odm/etc/sensors/config`. hexagonrpcd serves that from `odm/sensors/config/` under its `-R` directory, and an empty directory where that is missing, so phones without it see no change. |
| `0002-rpcd-Serve-odm-etc-sensor-config-too.patch` | OnePlus's ADSP firmware reads them from `/odm/etc/sensor/config`, without the s: served from `odm/sensor/config/` the same way. |
| `0003-rpcd-Open-the-non-secure-node-when-the-secure-one-is-missing.patch` | The kernel gives a DSP one FastRPC node: `/dev/fastrpc-adsp` where the device tree marks the ADSP's domain non-secure, as SM8550's does, else `/dev/fastrpc-adsp-secure`. Asked for the secure node where it is missing, hexagonrpcd opens the other, so the unit is the same on every phone. |
| `0004-rpcd-Answer-a-call-it-cannot-take-with-its-error.patch` | Motorola's ADSP opens an apps-side `sns_registry` interface, which Android serves from a vendor library, and calls the handle even when the open fails. Upstream ends the listener, and hexagonrpcd with it, on any call it cannot take, so the sensors never came up. The call gets its error, and hexagonrpcd keeps serving. |
| `0005-hexagonfs-refuse-fd-numbers-that-alias-an-assigned-descriptor.patch` | A path walk can land back on a descriptor that already has an fd number (a trailing `..` at the session root, or a `..` out of a session dirfd). It was handed a second fd number, so closing one number freed the descriptor under the other and the next open read freed memory. The walk is refused with `-EBADF`, and `openat()` no longer aliases its out-parameter. Pixel 5a's sensor process hit this within seconds of attaching. |
| `0006-apps_std-hand-back-defined-handles-never-close-the-root-fd.patch` | `opendir` and `fopen_with_env` returned failure without writing the out-parameter, leaving stale RPC-buffer contents (zero on a session's first request). The ADSP closes the handle unconditionally, so a failed open became `close(0)` (fd 0 is the session root), and every later open walked into freed memory. Failure paths write an invalid handle, and the closers refuse fd 0. |
| `0007-hexagonrpcd-serve-factory_data-to-the-sensor-PD.patch` | The sensor process reads its per-device factory calibration from `/mnt/vendor/persist/sensors/registry/factory_data` (proximity, ambient light and pressure, written at the factory). The served tree had no mapping for it, so the sensors came up uncalibrated. It is mapped beside the registry entries. |

## On the phones

`image/recipes/hexagonrpcd` builds upstream `da7a374` with the patches and
`sscregistrygen` from its `tools/`. A phone names the DSP its sensors run
on in its boot tail's `phone.conf`, `sensors=adsp` or `sensors=sdsp` (on the
SLPI), and `tail-units` turns on `hexagonrpcd@adsp.service` or
`hexagonrpcd@sdsp.service`. Before each start,
`hexagonrpcd-stock-sensors@.service` runs `stock-sensors --dsp` for it, which
copies what the DSP reads from the phone's own partitions, read-only, into
`/run/hexagonrpcd`, the folder hexagonrpcd serves: the booted slot's vendor
(`etc/sensors/config`, `etc/sensors/sns_reg_config`) and odm
(`etc/sensors/config` or `etc/sensor/config`, where the phone has one)
inside super, and persist (`sensors/registry/registry` and
`sensors/registry/factory_data`, where it has one), read where it is already
mounted (`run-persist.mount`). The files are the phone's own and never
enter this repo. The DSP reads them only when it starts.

Then `stock-sensors` waits, up to 30 s, for that DSP's FastRPC node,
secure or not. The kernel makes the node only once that DSP is up, which on
some phones comes after this step (the Pixel 5a's ADSP starts after the
modem), and hexagonrpcd's sandbox takes `/dev` as it is when the unit
starts: a node made later stays out of its reach until it restarts. So no
phone orders hexagonrpcd on its node in its tail. With no node after 30 s
`stock-sensors` goes on, and hexagonrpcd's restarts find it.

The tail can say more about the phone, under `hexagonrpcd/`:

- `registry.conf` with `platform=` and `soc_id=` makes `stock-sensors`
  generate the registry from the vendor's sensor JSONs with
  `sscregistrygen` instead of copying persist's. A phone whose sensor process
  compiles the JSONs itself must not be served persist's registry: it
  asserts in `SNS_REG_INIT`. Other phones keep the copy.
- `socinfo/` holds the platform attributes the ADSP expects beyond the
  kernel's `soc_id` and `revision`, which `stock-sensors` writes from
  `/sys/devices/soc0`; the tail's files are laid over them.

`sscregistrygen` links `json-c`, so the package depends on it.

## What the DSP's missing-file warnings mean

The sensor process opens a fixed superset of configuration files and
optional helper libraries when it starts. A phone's vendor and odm
partitions ship only what its hardware uses, so hexagonrpcd logs
`Could not open /odm/etc/sensors/config/<name>.json: No such file or
directory` and `Could not open <name>.so: No such file or directory` for
files that are not on the phone at all. The drivers the phone has load
fine; `stock-sensors` stages exactly what the partitions hold and does not
invent the rest.

On bixi the DSP asks for 23 `/odm/etc/sensors/config/*.json` files Xiaomi's
odm does not ship. None is the config of a sensor bixi has: all the
`sm8750_lsm6dsv_0`, `sm8750_ak991x_{0,1}`, `sm8750_tcs3720_fb`,
`sm8750_spl07_0`, `sns_rotv`, `sns_gyro_cal`, `sns_mag_cal`,
`sns_oem_hinge_angle` and `sns_flip_status` files are present. The missing
names are optional or alternative configurations (heart rate, wrist
pedometer, bring-to-ear, BLE camera `qsh_ble`, older CCD/AMD/tilt variants,
legacy mag_cal/fmv). `oemconfig.so`, `sns_tppe.so`, `chre_qsh_shim.so` and
`libeai_service.so`, and the `Unsupported method: 36` calls that precede
some of them, are the DSP probing optional libraries it does not need.
`Tried to open ... for writing` for the registry or the camera dump is the
DSP asking to write to the read-only served tree, which is expected too.
`services/sensors/steinerd/scripts/bixi-sensor-check.sh` compares the names
the DSP asked for with the ODM's `json.lst` and the staged directory.

A phone whose persist has no `sensors/registry/factory_data` (bixi does not)
has no directory on `/mnt/vendor/persist/sensors/registry/factory_data` to
stage, so proximity, ambient light and pressure come up on driver defaults.

## License

GPL-3.0-or-later, as hexagonrpc.
