use crate::internal::hardware;
use crate::internal::install::install;
use crate::internal::kernels::KERNELS;
use crate::internal::packages;
use crate::internal::services::enable_services;
use log::{error, info};
use shared::args::{ExecMode, ExtendIntoString, OnFail, PackageManager};
use shared::encrypt::{find_target_root_luks, tpm2_available};
use shared::exec::{exec, exec_output};
use shared::files;
use shared::returncode_eval::{exec_eval, files_eval};
use std::{fs, path::Path, sync::OnceLock, thread};

const CHROOT: ExecMode<'static> = ExecMode::Chroot { root: "/mnt" };
const MKINITCPIO_CONF: &str = "/mnt/etc/mkinitcpio.conf";
const SECUREBOOT_KEY_DIR: &str = "/etc/secureboot/keys";

pub fn install_packages(mut packages: Vec<String>) -> i32 {
  let arch_base_pkg: Vec<String> = packages::to_strings(&[
    // Base Arch
    "pacman",
    "mkinitcpio",
    "glibc-locales", // Prebuilt locales to prevent locale warnings during pacstrap
    // Repositories
    "athena-mirrorlist",
    "blackarch-mirrorlist",
    "cachyos-mirrorlist",
    "cachyos-v3-mirrorlist",
    "chaotic-mirrorlist",
    "rate-mirrors",
    "archlinux-keyring",
    "athena-keyring",
    "blackarch-keyring",
    "cachyos-keyring",
    "chaotic-keyring",
  ]);

  packages.extend(
    KERNELS
      .iter()
      .flat_map(|k| [k.pkg.to_string(), k.headers()]),
  );

  if tpm2_available() {
    packages.push("tpm2-tools".into());
  }

  let (fstype, _fs_uuid) = root_fs_info();
  if fstype == "btrfs" {
    packages.push("btrfs-progs".into());
  }
  info!("Root partition is {fstype}");

  let (virt_packages, virt_services, virt_modules) = hardware::virt_check();
  packages.extend_into(virt_packages);
  packages.extend_into(hardware::cpu_check());
  packages.extend_into(hardware::gpu_check());

  // Keyrings must be initialised before installing the base package group,
  // otherwise pacstrap fails with keyring errors.
  init_keyrings_mirrors();
  // Must be done before installing any Osprey/Athena/CachyOS and Chaotic AUR package
  // so hooks running inside /mnt never hit missing mirrorlists in /mnt/etc/pacman.conf.
  copy_pacman_mirrorlists_and_osprey_keyring();
  files::copy_file("/etc/pacman.conf", "/mnt/etc/pacman.conf");

  // Installing mkinitcpio first lets us edit its config before the kernel
  // packages build their initramfs images.
  let code = install(PackageManager::Pacstrap, &arch_base_pkg);
  if code != 0 {
    error!("mkinitcpio installation failed with exit code {code}");
    return code;
  }

  // Re-copy after pacman-mirrorlist (in base) is installed so custom lists win.
  copy_pacman_mirrorlists_and_osprey_keyring();
  exec_eval(
    exec(CHROOT, "pacman-key", ["--init"], OnFail::Continue),
    "Initialize target pacman keyring",
  );
  exec_eval(
    exec(CHROOT, "pacman-key", ["--populate"], OnFail::Continue),
    "Populate target pacman keyring",
  );

  hardware::set_cores();
  files_eval(
    files::sed_file(
      MKINITCPIO_CONF,
      "(?m)^HOOKS=.*",
      "HOOKS=(base systemd autodetect modconf kms keyboard sd-vconsole block sd-encrypt lvm2 filesystems fsck)",
    ),
    "Set mkinitcpio hooks.",
  );
  files_eval(
    // systemd-stub (and therefore UKI) expects an initrd compressed with gzip
    files::sed_file(
      MKINITCPIO_CONF,
      "#COMPRESSION=\"lz4\"",
      "COMPRESSION=\"gzip\"",
    ),
    "Set compression algorithm.",
  );

  match sys_vendor() {
    Some(vendor) if vendor.to_lowercase().contains("apple") => {
      info!("Detected Apple hardware (sys_vendor='{vendor}'). Setting Mac-specific MODULES.");
      files_eval(
        hardware::add_mkinitcpio_modules(hardware::APPLE_MODULES),
        "Set mkinitcpio MODULES for Apple computer.",
      );
    }
    Some(_) => {}
    None => info!("Could not read /sys/class/dmi/id/sys_vendor. Leaving MODULES as default."),
  }
  for modules in virt_modules {
    files_eval(
      hardware::add_mkinitcpio_modules(modules),
      "Set mkinitcpio MODULES for hypervisor",
    );
  }

  // The kernel packages' hooks (rebuild-ukis) build UKIs with ukify, which
  // reads /etc/kernel/cmdline. Everything the cmdline needs is known now, so
  // write it before the kernels are installed instead of failing the hook.
  write_kernel_cmdline_file(&generate_kernel_cmdline());

  let code = install(PackageManager::Pacman, &packages);
  if code != 0 {
    error!("Package installation failed with exit code {code}");
    return code;
  }
  // Brand the installed system as Osprey OS (instead of Athena OS os-release).
  const OSPREY_OS_RELEASE: &str = "NAME=\"Osprey OS\"\n\
PRETTY_NAME=\"Osprey OS\"\n\
ID=osprey\n\
ID_LIKE=\"cachyos arch\"\n\
BUILD_ID=rolling\n\
ANSI_COLOR=\"38;2;0;180;216\"\n\
HOME_URL=\"https://osprey-os.github.io\"\n\
LOGO=osprey\n";
  files_eval(
    files::write_file("/mnt/usr/lib/os-release", OSPREY_OS_RELEASE),
    "Write Osprey OS /usr/lib/os-release",
  );
  // Copy Osprey OS logo assets from the Live ISO so KDE/GNOME About screens show Osprey branding.
  for rel in [
    "usr/share/pixmaps/osprey.png",
    "usr/share/pixmaps/osprey.svg",
    "usr/share/icons/hicolor/scalable/apps/osprey.svg",
    "usr/share/icons/hicolor/48x48/apps/osprey.png",
    "usr/share/icons/hicolor/64x64/apps/osprey.png",
    "usr/share/icons/hicolor/128x128/apps/osprey.png",
    "usr/share/icons/hicolor/256x256/apps/osprey.png",
    "usr/share/icons/hicolor/512x512/apps/osprey.png",
  ] {
    let src = format!("/{rel}");
    let dst = format!("/mnt/{rel}");
    if Path::new(&src).exists() {
      if let Some(parent) = Path::new(&dst).parent() {
        let _ = fs::create_dir_all(parent);
      }
      files::copy_file(&src, &dst);
    }
  }
  // Install Osprey OS fastfetch ASCII logo + system-wide and skel configs.
  const OSPREY_FASTFETCH_LOGO: &str = r#"$1  __                          __  
$1 /  \                        /  \ 
$1/ /\ \       $2.------.$1       / /\ \
$1\ \ \ \    $2.'  .--.  '.$1    / / / /
$1 \ \ \ \  $2/   $3(====)$2   \$1  / / / / 
$1  \ \ \ \ $2|   $3\____/$2   |$1 / / / /  
$1   \ \_\ \ $2'----------'$1 / /_/ /   
$1    '----'\   / || \   /'----'    
$1           \_/  ||  \_/           
$2              / || \              
$2             /__||__\             
$2              ' \/ '              
$1             Osprey OS            
"#;
  const OSPREY_FASTFETCH_CONFIG: &str = r#"{
  "$schema": "https://github.com/fastfetch-cli/fastfetch/raw/dev/doc/json_schema.json",
  "logo": {
    "type": "file",
    "source": "/usr/share/osprey/fastfetch/osprey-logo.txt",
    "color": {
      "1": "cyan",
      "2": "white",
      "3": "yellow"
    },
    "padding": {
      "top": 1,
      "left": 1,
      "right": 3
    }
  },
  "display": {
    "color": "cyan"
  },
  "modules": [
    "title",
    "separator",
    "os",
    "host",
    "kernel",
    "uptime",
    "packages",
    "shell",
    "display",
    "de",
    "wm",
    "terminal",
    "cpu",
    "gpu",
    "memory",
    "disk",
    "localip",
    "break",
    "colors"
  ]
}
"#;
  for (rel, fallback) in [
    ("usr/share/osprey/fastfetch/osprey-logo.txt", OSPREY_FASTFETCH_LOGO),
    ("etc/xdg/fastfetch/config.jsonc", OSPREY_FASTFETCH_CONFIG),
    ("etc/skel/.config/fastfetch/config.jsonc", OSPREY_FASTFETCH_CONFIG),
  ] {
    let src = format!("/{rel}");
    let dst = format!("/mnt/{rel}");
    if let Some(parent) = Path::new(&dst).parent() {
      let _ = fs::create_dir_all(parent);
    }
    if Path::new(&src).exists() {
      files::copy_file(&src, &dst);
    } else {
      files_eval(files::write_file(&dst, fallback), &format!("Write /{rel}"));
    }
  }
  files::copy_file("/etc/skel/.bashrc", "/mnt/etc/skel/.bashrc");

  enable_services(virt_services);

  files_eval(
    files::sed_file(
      "/mnt/etc/nsswitch.conf",
      "hosts:.*",
      // `myhostname` before `dns`: the machine's own name never goes to a DNS
      // server (which can take 5 s per timeout when the upstream drops
      // `<host>.localdomain`). `mdns_minimal` only answers `.local` names and
      // is skipped by glibc when nss-mdns is not installed.
      "hosts: mymachines resolve [!UNAVAIL=return] files myhostname mdns_minimal [NOTFOUND=return] dns wins",
    ),
    "Set nsswitch configuration",
  );
  code
}

fn generate_kernel_cmdline() -> String {
  let (fstype, fs_uuid) = root_fs_info();
  let tpm = tpm2_available();
  let mut cmdline = String::new();

  if let Some(root) = find_target_root_luks() {
    // Encrypted root: use the *live* mapper name so rd.luks.name matches reality.
    cmdline.push_str(&format!(
      "rd.luks.name={}={} root=/dev/mapper/{} ",
      root.luks_uuid, root.mapper_dev, root.mapper_dev
    ));
    if tpm {
      cmdline.push_str("rd.luks.options=tpm2-device=auto ");
    }
  } else if !fs_uuid.is_empty() {
    cmdline.push_str(&format!("root=UUID={fs_uuid} "));
  } else {
    error!("Could not determine root UUID for unencrypted root");
  }

  if fstype == "btrfs" {
    cmdline.push_str("rootflags=subvol=@ ");
  }
  if tpm {
    cmdline.push_str("systemd-measure=yes ");
  }

  let mut params: Vec<&str> = vec![
    "lsm=landlock,lockdown,yama,integrity,apparmor,bpf",
    "quiet",
    "loglevel=3",
    "nvme_load=yes",
    "zswap.enabled=0",
    "nowatchdog",
  ];
  if hardware::is_hyperv_guest() {
    // 1920x1080 is the maximum: https://wiki.archlinux.org/title/Hyper-V#Setting_resolution
    params.push("video=hyperv_fb:1920x1080");
  }

  cmdline.push_str(&params.join(" "));
  cmdline
}

/// Write cmdline to /etc/kernel/cmdline inside the target system, so future
/// kernel/UKI regeneration tools know what to embed.
fn write_kernel_cmdline_file(cmdline: &str) {
  files_eval(
    files::create_directory("/mnt/etc/kernel"),
    "Create /mnt/etc/kernel",
  );
  files_eval(
    files::write_file("/mnt/etc/kernel/cmdline", &format!("{cmdline}\n")),
    "Write /etc/kernel/cmdline",
  );
}

/// TPM2 PCR signing key pairs embedded in the UKIs, paths inside the chroot.
///
/// Two policies, following the layout recommended by systemd's ukify(1):
///  * `initrd`: valid only while in the initrd (`enter-initrd`). This is the
///    key to enrol for LUKS auto-unlock (`systemd-cryptenroll --tpm2-public-key
///    … --tpm2-public-key-pcrs=11`): the volume key can be released only in
///    the initrd phase, never once the full system is running.
///  * `system`: valid for all later phases (after switch-root). Use it for
///    secrets that should stay available to the running system.
struct PcrKeyPair {
  name: &'static str,
  private: &'static str,
  public: &'static str,
  /// Comma-separated list of colon-separated phase paths (ukify syntax).
  phases: &'static str,
}

const PCR_KEYS: &[PcrKeyPair] = &[
  PcrKeyPair {
    name: "initrd",
    private: "/etc/systemd/tpm2-pcr-initrd-private-key.pem",
    public: "/etc/systemd/tpm2-pcr-initrd-public-key.pem",
    phases: "enter-initrd",
  },
  PcrKeyPair {
    name: "system",
    private: "/etc/systemd/tpm2-pcr-private-key-system.pem",
    public: "/etc/systemd/tpm2-pcr-public-key-system.pem",
    phases: "enter-initrd:leave-initrd,enter-initrd:leave-initrd:sysinit,enter-initrd:leave-initrd:sysinit:ready",
  },
];

fn ensure_pcr_keys_in_chroot() {
  if !tpm2_available() {
    info!("TPM2 not available; skipping PCR key generation.");
    return;
  }
  fs::create_dir_all("/mnt/etc/systemd").expect("Failed to create /mnt/etc/systemd");

  for key in PCR_KEYS {
    let present = Path::new(&format!("/mnt{}", key.private)).exists()
      && Path::new(&format!("/mnt{}", key.public)).exists();
    if present {
      info!(
        "PCR {} keys already present; skipping ukify genkey.",
        key.name
      );
    } else {
      // ukify genkey requires that the outputs do not exist yet.
      exec_eval(
        exec(
          CHROOT,
          "ukify",
          [
            "genkey",
            "--pcr-private-key",
            key.private,
            "--pcr-public-key",
            key.public,
          ],
          OnFail::Error,
        ),
        &format!("Generate {} PCR signing keypair", key.name),
      );
    }
    let path = format!("/mnt{}", key.private);
    exec_eval(
      fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o400)),
      &format!("Restrict {} PCR private key", key.name),
    );
  }
}

/// Everything that is the same for every kernel's UKI; computed once.
struct UkiContext<'a> {
  /// ESP mount path inside the chroot, e.g. "/efi".
  esp: &'a str,
  cmdline: &'a str,
  ucode_initrd: Option<&'static str>,
  /// Secure Boot key dir inside the chroot, when signing is enabled.
  secureboot_key_dir: Option<&'a str>,
  measure_pcr: bool,
}

/// Build (and sign) one Unified Kernel Image per entry of [`KERNELS`] into
/// `<esp>/EFI/Osprey/`, and write `<esp>/limine.conf` with Limine v12
/// `protocol: efi` chainload entries (no systemd-boot).
fn build_and_sign_ukis(ctx: &UkiContext) {
  let osprey_dir = format!("/mnt{}/EFI/Osprey", ctx.esp);
  fs::create_dir_all(&osprey_dir).expect("Failed to create ESP/EFI/Osprey");

  let mut limine_conf = String::from("timeout: 5\ndefault_entry: 1\n\n");
  limine_conf.push_str("# BEGIN OSPREY UKI ENTRIES (managed by rebuild-ukis)\n");

  for k in KERNELS {
    let mut args: Vec<String> = vec![
      "build".into(),
      "--linux".into(),
      format!("/boot/vmlinuz-{}", k.pkg),
    ];
    // microcode first
    if let Some(ucode) = ctx.ucode_initrd {
      args.extend(["--initrd".into(), ucode.into()]);
    }
    args.extend([
      "--initrd".into(),
      format!("/boot/initramfs-{}.img", k.pkg),
      "--cmdline".into(),
      ctx.cmdline.into(),
      "--os-release".into(),
      "/usr/lib/os-release".into(),
      "--uname".into(),
      k.pkg.into(),
    ]);
    if let Some(dir) = ctx.secureboot_key_dir {
      args.extend([
        "--signtool=sbsign".into(),
        "--secureboot-private-key".into(),
        format!("{dir}/MOK.key"),
        "--secureboot-certificate".into(),
        format!("{dir}/MOK.crt"),
      ]);
    }
    if ctx.measure_pcr {
      args.push("--measure".into());
      for key in PCR_KEYS {
        args.extend([
          "--pcr-private-key".into(),
          key.private.into(),
          "--pcr-public-key".into(),
          key.public.into(),
          "--phases".into(),
          key.phases.into(),
        ]);
      }
    }
    let uki_out = format!("{}/EFI/Osprey/{}", ctx.esp, k.uki_name());
    args.extend(["--output".into(), uki_out.clone()]);

    exec_eval(
      exec(CHROOT, "ukify", &args, OnFail::Error),
      &format!("Create+sign UKI for {}", k.pkg),
    );

    limine_conf.push_str(&format!(
      "/Osprey OS ({} UKI)\n    protocol: efi\n    path: boot():/EFI/Osprey/{}\n",
      k.title,
      k.uki_name()
    ));
    info!("UKI for {} created at {uki_out}", k.pkg);
  }

  limine_conf.push_str("# END OSPREY UKI ENTRIES\n");

  let limine_conf_path = format!("/mnt{}/limine.conf", ctx.esp);
  files_eval(
    files::write_file(&limine_conf_path, &limine_conf),
    "Write Limine configuration",
  );
  info!("Wrote Limine UKI configuration to {limine_conf_path}");
}

/// Configure Limine + Athena-style signed UKIs (+ shim MOK when Secure Boot is
/// supported) in `esp`. Adapted for Osprey OS (never installs systemd-boot).
pub fn configure_bootloader_limine_uki(esp: &str) {
  info!("Configuring Limine + signed UKI + shim Secure Boot in {esp}");

  let sb_supported = secure_boot_supported();

  ensure_pcr_keys_in_chroot();

  let cmdline = generate_kernel_cmdline();
  write_kernel_cmdline_file(&cmdline);

  let limine_efi_dir = format!("/mnt{esp}/EFI/Limine");
  let boot_efi_dir = format!("/mnt{esp}/EFI/BOOT");
  fs::create_dir_all(&limine_efi_dir).expect("Failed to create ESP/EFI/Limine directory");
  fs::create_dir_all(&boot_efi_dir).expect("Failed to create ESP/EFI/BOOT directory");

  let limine_dst = format!("{esp}/EFI/Limine/BOOTX64.EFI");
  files::copy_file(
    "/mnt/usr/share/limine/BOOTX64.EFI",
    &format!("/mnt{limine_dst}"),
  );

  if sb_supported {
    generate_secure_boot_mok_keys();
  }

  let ctx = UkiContext {
    esp,
    cmdline: &cmdline,
    ucode_initrd: hardware::cpu_vendor().ucode_initrd(),
    secureboot_key_dir: sb_supported.then_some(SECUREBOOT_KEY_DIR),
    measure_pcr: tpm2_available(),
  };
  build_and_sign_ukis(&ctx);

  let limine_defaults = format!(
    "ESP_PATH=\"{esp}\"\nKERNEL_CMDLINE[default]=\"quiet nowatchdog rw\"\nKERNEL_CMDLINE[fallback]=\"rw\"\nBOOT_ORDER=\"*, *lts, *fallback, Snapshots\"\nMAX_SNAPSHOT_ENTRIES=8\nLIMIT_USAGE_PERCENT=85\nENABLE_ENROLL_LIMINE_CONFIG=yes\n"
  );
  files_eval(
    files::create_directory("/mnt/etc/default"),
    "Create /mnt/etc/default",
  );
  files_eval(
    files::write_file("/mnt/etc/default/limine", &limine_defaults),
    "Write /etc/default/limine",
  );

  if sb_supported {
    // Embed the BLAKE2B checksum of limine.conf BEFORE sbsign so signing
    // covers the enrolled config hash instead of being invalidated by it.
    enroll_limine_config_hash(esp, &limine_dst);
    sign_and_install_shim_limine(esp, &limine_dst);
  } else {
    files::copy_file(
      &format!("/mnt{limine_dst}"),
      &format!("/mnt{esp}/EFI/BOOT/BOOTX64.EFI"),
    );
  }
}

/// Generate the Osprey MOK keypair (used to sign both UKIs and Limine).
fn generate_secure_boot_mok_keys() {
  let dir = SECUREBOOT_KEY_DIR;
  let key = format!("{dir}/MOK.key");
  let crt = format!("{dir}/MOK.crt");
  let cer = format!("{dir}/MOK.cer");
  fs::create_dir_all(format!("/mnt{dir}")).expect("Failed to create secureboot key dir");

  exec_eval(
    exec(
      CHROOT,
      "openssl",
      [
        "req",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        &key,
        "-new",
        "-x509",
        "-sha256",
        "-days",
        "3650",
        "-subj",
        "/CN=Osprey OS Secure Boot Key/",
        "-out",
        &crt,
      ],
      OnFail::Error,
    ),
    "Generate Osprey Secure Boot keypair",
  );
  exec_eval(
    fs::set_permissions(
      format!("/mnt{key}"),
      std::os::unix::fs::PermissionsExt::from_mode(0o400),
    ),
    "Restrict Secure Boot private key permissions",
  );
  exec_eval(
    exec(
      CHROOT,
      "openssl",
      ["x509", "-outform", "DER", "-in", &crt, "-out", &cer],
      OnFail::Error,
    ),
    "Generate DER (.cer) version of Osprey Secure Boot cert",
  );
}

/// Enroll the BLAKE2B checksum of `<esp>/limine.conf` into the Limine EFI
/// binary using `limine enroll-config` (provided by the `limine` package).
/// Must run BEFORE signing the binary with `sbsign`.
fn enroll_limine_config_hash(esp: &str, limine_efi: &str) {
  let conf_path = format!("/mnt{esp}/limine.conf");
  match exec_output("b2sum", [conf_path.as_str()]) {
    Ok(out) => {
      let stdout = String::from_utf8_lossy(&out.stdout);
      if let Some(hash) = stdout.split_whitespace().next() {
        if hash.len() == 128 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
          exec_eval(
            exec(
              CHROOT,
              "limine",
              ["enroll-config", limine_efi, hash],
              OnFail::Continue,
            ),
            "Enroll Limine config BLAKE2B checksum",
          );
          return;
        }
      }
      error!("Unexpected b2sum output for {conf_path}: {stdout}");
    }
    Err(e) => error!("Failed to run b2sum on {conf_path}: {e}"),
  }
}

/// Sign Limine with the Osprey MOK key and install shim as stage 0 so Secure
/// Boot works out of the box: firmware runs shim (Microsoft-signed), shim
/// loads our signed Limine under the name `grubx64.efi`, and MOK Manager asks
/// the user to enroll the Osprey cert on first boot.
fn sign_and_install_shim_limine(esp: &str, limine_efi: &str) {
  let dir = SECUREBOOT_KEY_DIR;
  let key = format!("{dir}/MOK.key");
  let crt = format!("{dir}/MOK.crt");
  let cer = format!("{dir}/MOK.cer");

  exec_eval(
    exec(
      CHROOT,
      "sbsign",
      [
        "--key",
        &key,
        "--cert",
        &crt,
        "--output",
        limine_efi,
        limine_efi,
      ],
      OnFail::Error,
    ),
    "Sign Limine EFI binary with Osprey key",
  );

  //   ESP/EFI/BOOT/BOOTX64.EFI  <- shimx64.efi (MS-signed, from shim-signed pkg)
  //   ESP/EFI/BOOT/grubx64.efi  <- signed Limine BOOTX64.EFI
  //   ESP/EFI/BOOT/mmx64.efi    <- MokManager so shim can start enrolment UI
  files::copy_file(
    "/mnt/usr/share/shim-signed/shimx64.efi",
    &format!("/mnt{esp}/EFI/BOOT/BOOTX64.EFI"),
  );
  files::copy_file(
    "/mnt/usr/share/shim-signed/mmx64.efi",
    &format!("/mnt{esp}/EFI/BOOT/mmx64.efi"),
  );
  files::copy_file(
    &format!("/mnt{limine_efi}"),
    &format!("/mnt{esp}/EFI/BOOT/grubx64.efi"),
  );

  fs::create_dir_all(format!("/mnt{esp}/EFI/Osprey"))
    .expect("Failed to create ESP/EFI/Osprey directory");
  files::copy_file(
    &format!("/mnt{cer}"),
    &format!("/mnt{esp}/EFI/Osprey/OspreySecureBoot.cer"),
  );
  exec_eval(
    exec(CHROOT, "mokutil", ["--import", &cer, "-P"], OnFail::Error),
    "Schedule OspreySecureBoot.cer enrollment in MOK Manager at first boot",
  );

  info!(
    "Limine + UKI + shim configured. On first boot, MOK Manager will ask to enroll OspreySecureBoot.cer."
  );
}

/// Copy all active mirrorlists and the Osprey public keyring into `/mnt` so
/// `/mnt/etc/pacman.conf` parses cleanly both during `pacstrap` hooks and
/// during the subsequent chroot `pacman -Syyu`.
fn copy_pacman_mirrorlists_and_osprey_keyring() {
  files_eval(
    files::create_directory("/mnt/etc/pacman.d"),
    "Create /mnt/etc/pacman.d",
  );
  for list in [
    "mirrorlist",
    "athena-mirrorlist",
    "blackarch-mirrorlist",
    "chaotic-mirrorlist",
    "cachyos-mirrorlist",
    "cachyos-v3-mirrorlist",
    "osprey-mirrorlist",
  ] {
    let src = format!("/etc/pacman.d/{list}");
    if Path::new(&src).exists() {
      files::copy_file(&src, &format!("/mnt/etc/pacman.d/{list}"));
    }
  }

  files_eval(
    files::create_directory("/mnt/usr/share/pacman/keyrings"),
    "Create /mnt/usr/share/pacman/keyrings",
  );
  for keyfile in ["osprey.gpg", "osprey-trusted"] {
    let src = format!("/usr/share/pacman/keyrings/{keyfile}");
    if Path::new(&src).exists() {
      files::copy_file(&src, &format!("/mnt/usr/share/pacman/keyrings/{keyfile}"));
    }
  }
}

/// Rank mirrors for the three repositories in parallel (independent output
/// files on the live system; they are copied into the target afterwards), then
/// rebuild the host keyring.
fn init_keyrings_mirrors() {
  info!("Getting fastest mirrors for your location");
  let jobs: [(&str, &str); 3] = [
    ("arch", "/etc/pacman.d/mirrorlist"),
    ("blackarch", "/etc/pacman.d/blackarch-mirrorlist"),
    ("chaotic-aur", "/etc/pacman.d/chaotic-mirrorlist"),
  ];
  thread::scope(|s| {
    for (repo, out) in jobs {
      s.spawn(move || {
        exec_eval(
          exec(
            ExecMode::Direct,
            "rate-mirrors",
            [
              "--concurrency",
              "40",
              "--disable-comments",
              "--allow-root",
              "--save",
              out,
              repo,
            ],
            OnFail::Continue,
          ),
          &format!("Set fastest {repo} mirrors on the host"),
        );
      });
    }
  });

  info!("Upgrade keyrings on the host");
  if Path::new("/etc/pacman.d/gnupg").exists() {
    exec_eval(fs::remove_dir_all("/etc/pacman.d/gnupg"), "Removing keys");
  }
  exec_eval(
    exec(ExecMode::Direct, "pacman-key", ["--init"], OnFail::Error),
    "Initialize keys",
  );
  exec_eval(
    exec(
      ExecMode::Direct,
      "pacman-key",
      ["--populate"],
      OnFail::Error,
    ),
    "Populate keys",
  );
}

pub fn genfstab() {
  let out = exec_eval(exec_output("genfstab", ["-U", "/mnt"]), "Generate fstab");
  files_eval(
    files::append_file(
      "/mnt/etc/fstab",
      String::from_utf8_lossy(&out.stdout).trim_end(),
    ),
    "Write /mnt/etc/fstab",
  );
}

pub fn install_nix_config(device: &str) {
  info!("Set nix channels.");
  // nixos-unstable (not nixpkgs-unstable) has the extra tests that ensure
  // kernel and bootloaders actually work.
  exec_eval(
    exec(
      ExecMode::Direct,
      "nix-channel",
      [
        "--add",
        "https://nixos.org/channels/nixos-unstable",
        "nixpkgs",
      ],
      OnFail::Error,
    ),
    "Set nixpkgs nix channel on the host",
  );
  exec_eval(
    exec(ExecMode::Direct, "nix-channel", ["--update"], OnFail::Error),
    "Update nix channels on the host",
  );
  fs::create_dir_all("/mnt/etc/nixos").expect("Failed to create /mnt/etc/nixos");
  info!("Generate hardware configuration.");
  exec_eval(
    exec(
      ExecMode::Direct,
      "nix-shell",
      [
        "-p",
        "nixos-install-tools",
        "--command",
        "nixos-generate-config --root /mnt",
      ],
      OnFail::Error,
    ),
    "Run nixos-generate-config",
  );
  info!("Download latest Osprey OS configuration.");
  exec_eval(
    exec(
      ExecMode::Direct,
      "curl",
      [
        "-fsSL",
        "-o",
        "/tmp/athena-nix.zip",
        "https://codeload.github.com/Athena-OS/athena-nix/zip/refs/heads/main",
      ],
      OnFail::Error,
    ),
    "Getting latest Osprey OS configuration.",
  );
  exec_eval(
    exec(
      ExecMode::Direct,
      "unzip",
      ["-o", "/tmp/athena-nix.zip", "-d", "/tmp/"],
      OnFail::Error,
    ),
    "Extract Osprey OS configuration archive.",
  );
  info!("Install Osprey OS configuration.");
  exec_eval(
    exec(
      ExecMode::Direct,
      "cp",
      [
        "-rf",
        "/tmp/athena-nix-main/nixos/home-manager",
        "/tmp/athena-nix-main/nixos/hosts",
        "/tmp/athena-nix-main/nixos/modules",
        "/tmp/athena-nix-main/nixos/pkgs",
        "/tmp/athena-nix-main/nixos/configuration.nix",
        "/tmp/athena-nix-main/nixos/default.nix",
        "/mnt/etc/nixos/",
      ],
      OnFail::Error,
    ),
    "Move Osprey OS configuration to /mnt/etc/nixos/.",
  );
  files_eval(
    files::sed_file(
      "/mnt/etc/nixos/configuration.nix",
      "/etc/nixos/hardware-configuration.nix",
      "./hardware-configuration.nix",
    ),
    "Set hardware-configuration path",
  );
  files_eval(
    files::sed_file(
      "/mnt/etc/nixos/modules/boot/grub/default.nix",
      "/dev/sda",
      device,
    ),
    "Set bootloader device",
  );
  hardware::cpu_check();
  hardware::gpu_check_nix();
  hardware::virt_check();
}

/// (fstype, UUID) of the filesystem mounted at /mnt. Cached: both callers run
/// after the root has been mounted and before it is unmounted.
fn root_fs_info() -> (String, String) {
  static INFO: OnceLock<(String, String)> = OnceLock::new();
  INFO
    .get_or_init(|| {
      let output = exec_eval(
        exec_output("findmnt", ["-n", "-o", "FSTYPE,UUID", "/mnt"]),
        "Detect filesystem type and UUID for /mnt",
      );
      let stdout = String::from_utf8_lossy(&output.stdout);
      let mut parts = stdout.split_whitespace();
      let fstype = parts.next().unwrap_or("").to_string();
      let uuid = parts.next().unwrap_or("").to_string();
      if fstype.is_empty() {
        error!("Failed to detect filesystem type for /mnt");
      }
      if uuid.is_empty() {
        error!("Failed to detect filesystem UUID for /mnt");
      }
      (fstype, uuid)
    })
    .clone()
}

/// Whether the firmware implements Secure Boot, judged by the presence of the
/// `SecureBoot` EFI variable under the global vendor GUID. No efivar crate
/// needed: efivarfs exposes it as a plain file.
fn secure_boot_supported() -> bool {
  if !Path::new("/sys/firmware/efi").exists() {
    info!("No /sys/firmware/efi; treating Secure Boot as unsupported.");
    return false;
  }
  let var = Path::new("/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c");
  match fs::read(var) {
    // 4 bytes of attributes followed by the value byte.
    Ok(data) => {
      let enabled = data.get(4).copied().unwrap_or(0) == 1;
      info!(
        "SecureBoot supported (currently {}).",
        if enabled { "enabled" } else { "disabled" }
      );
      true
    }
    Err(e) => {
      info!("SecureBoot EFI variable not readable ({e}); treating Secure Boot as unsupported.");
      false
    }
  }
}

fn sys_vendor() -> Option<String> {
  fs::read_to_string("/sys/class/dmi/id/sys_vendor")
    .ok()
    .map(|v| v.trim().to_string())
    .filter(|v| !v.is_empty())
}

pub fn enable_system_services() {
  enable_services([
    "ananicy",
    "apparmor",
    "auditd",
    "bluetooth",
    "cronie",
    "docker",
    "irqbalance",
    "NetworkManager",
    "podman",
    "scx_loader",
    "systemd-timesyncd",
    "vnstat",
  ]);
}
