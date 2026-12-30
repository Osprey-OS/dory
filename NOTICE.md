# Modification Notice — Osprey OS Fork of `dory`

This repository is a modified fork of
[`Athena-OS/dory`](https://github.com/Athena-OS/dory), licensed under the
**MIT License** (see [LICENSE](LICENSE)). The original copyright notice
(`Copyright (c) 2025 Kyler Clay`) is preserved intact.

## Summary of Modifications — Jack Stevens (Osprey OS)

- **2026-12-29:** Replaced `systemd-boot` (`bootctl install`) with **Limine v12 +
  signed UKIs (+ `shim` MOK)** in `core/src/functions/base.rs`,
  `core/src/internal/config.rs`, `core/src/internal/packages.rs`,
  `core/src/internal/kernels.rs`, and `dory/src/installer/mod.rs`. Removed
  `athena-uki` from `COMMON` to avoid conflicting with Osprey's Limine-aware
  `rebuild-ukis`. Preserved all 16 Athena OS desktop environments in
  `core/src/functions/desktops.rs`.
- **2026-12-30:** Rebranded user-facing UI strings, headers, prompts, and
  generated config filenames from `Athena` / `Athena OS` to `Osprey` /
  `Osprey OS` across `core/`, `dory/`, and `shared/`, keeping upstream package
  names and URLs intact so installations resolve cleanly.
- **2026-12-30:** Fixed `pacstrap` ordering in `core/src/functions/base.rs` to
  copy all mirrorlists (including `osprey-mirrorlist` and `cachyos-*`) and the
  Osprey public keyring before `pacstrap`, added `cachyos-*` keyrings/mirrorlists
  to `arch_base_pkg`, and initialized/populated the target `/mnt` pacman keyring.
