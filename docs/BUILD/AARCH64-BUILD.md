# embraOS — aarch64 Apple Silicon Build Guide

> **Target:** QEMU-bootable ARM64 disk image running natively on Apple Silicon via HVF —
> near-native speed, no 5–10× TCG software-emulation penalty.
>
> **Host:** macOS on Apple Silicon (M1/M2/M3/M4).
>
> Which build hosts have built an image, and what the aarch64 image has drivers for, is in
> [VALIDATION-STATUS.md](../VALIDATION-STATUS.md). embra-guardian-v1 is an
> **experimental** feature project-wide, not on aarch64 alone.
>
> **The build runs in a Linux container.** The image's programs link against
> its own glibc with the toolchain Buildroot builds first, so cargo runs where
> Buildroot runs: on a Mac `scripts/build-image-aarch64.sh` builds the web console's
> bundle with trunk and hands the rest of the build to Docker's
> `linux/arm64` `ubuntu:24.04` container, with what was asked on its command line. Four named volumes keep what the build
> writes on the Docker VM's own filesystem (the Buildroot tree, cargo's target
> directory, cargo's and rustup's homes): building the Buildroot tree on the
> bind mount exhausts the Docker runtime's macOS-side file provider (`Too many
> open files`; see
> [Troubleshooting — Step 4](#troubleshooting--step-4-buildroot-in-docker)). A
> checkout that is a git worktree gets its repository's directory mounted too, at
> its own path, so that the release stamp names its commit.
>
> **A kernel line to expect.** `PCI: OF: of_root node is NULL, cannot create PCI
> host bridge node` is the arm64 base configuration's Raspberry Pi RP1 driver
> selecting `PCI_DYNAMIC_OF_NODES`, printed under an ACPI boot where there is no
> device tree: expected and harmless.

---

## Quick Start

Builds a QEMU-bootable ARM64 embraOS image that runs natively on Apple Silicon via HVF.
The web console's bundle (Step 0.5) is built on the Mac; the rest of the build runs in
a `linux/arm64` Docker container, which the script starts itself (`scripts/lib/mac-container.sh`).

> **Default UI is the browser console.** `run-qemu-aarch64.sh` boots the
> **embra-web** console by default, served over HTTPS at
> **https://localhost:3345/embraOS** — open it from the URL embraOS prints at boot, which
> carries the console's access token (`?token=…`; accept the embraOS-CA cert on first
> visit; the token stays the same across boots, and `/web-token rotate` makes a new one). Set
> **`EMBRA_TUI=1`** before `run-qemu-aarch64.sh` to boot the serial TUI on this
> terminal instead — no image rebuild needed. The serial TUI is functional but is
> preferred for debugging; the web console is the primary interface. The disk
> boots itself: the edk2 firmware Homebrew's qemu ships, then GRUB's menu on the
> EFI System Partition (`EMBRA_BOOT=uefi`, the default). `EMBRA_BOOT=direct` boots the kernel and the
> initramfs from the host as before, no firmware and no menu.

> **zsh paste gotcha:** macOS's default `zsh` doesn't treat `#` as a comment in
> interactive shells — pasting a multi-line code block from this guide makes
> any `#`-prefixed (or inline `… # comment`) line fail with `command not found`
> or `no matches found`. Run once per session (or add to `~/.zshrc`):
> ```bash
> setopt interactive_comments
> ```

### 1. Prerequisites (macOS, Apple Silicon)

```bash
# Rust via rustup — NOT Homebrew (brew uninstall rust first if present).
# The checkout pins its compiler in rust-toolchain.toml; rustup installs
# that version on the first cargo run inside the repository. On the Mac it
# builds the web console's bundle (Step 0.5); the container has its own.
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source ~/.cargo/env
rustup target add wasm32-unknown-unknown         # embra-web frontend (Step 0.5)
cargo install trunk --locked --version 0.21.14   # Step 0.5 takes this version alone
```

```bash
# QEMU (Homebrew)
brew install qemu

# Docker runtime — OrbStack recommended (faster/lighter than Docker Desktop on
# Apple Silicon; both default to linux/arm64 containers, no Rosetta overhead)
brew install orbstack
```

### 2. Clone & build the image

Clone embraOS and build. WardSONDB is vendored in-tree at `crates/wardsondb` —
no sibling repo is needed. The aarch64 scripts ship committed in-tree, so there
is nothing to place. Everything runs from the embraOS repo root.

```bash
# Clone into ~/projects (keeps source + build artifacts across reboots).
mkdir -p ~/projects && cd ~/projects
git clone https://github.com/Ward-Software-Defined-Systems/embraOS.git
cd ~/projects/embraOS

# The aarch64 scripts (scripts/build-image-aarch64.sh, run-qemu-aarch64.sh,
# create_initramfs.sh, embraos-backup-mac.sh) and
# buildroot/configs/embraos_aarch64_defconfig ship committed in-tree — a fresh
# clone already has them; there is nothing to copy.

# The web console's bundle on the Mac (Step 0.5), then the build in Docker's
# linux/arm64 ubuntu:24.04 container: Buildroot's toolchain (Step 0.7), the
# Rust programs linked with it (Step 1), the initramfs (Step 3), the in-OS
# Rust toolchain and the embedding model (Steps 3.5, 3.6) and Buildroot (Step
# 4). No per-arch patching: the Buildroot tree is arch-parameterized; the
# aarch64 defconfig (BR2_aarch64=y) drives the .mk paths + kernel name. The
# images land in output/images.
./scripts/build-image-aarch64.sh --storage-engine rocksdb     # or: fjall
```

### 3. Boot

```bash
./scripts/run-qemu-aarch64.sh                  # web console (default) — the URL printed at boot (https://localhost:3345/embraOS?token=…)
EMBRA_TUI=1 ./scripts/run-qemu-aarch64.sh      # serial TUI on this terminal: functional, preferred for debugging
EMBRA_DB_VERBOSE=1 ./scripts/run-qemu-aarch64.sh   # opt-in per-request WardSONDB log lines
EMBRA_LOG_LEVEL=info,kg::traversal=debug ./scripts/run-qemu-aarch64.sh   # the brain's log filter (read back with system_logs)
EMBRA_TUI=1 EMBRA_GRAPHICS=sixel ./scripts/run-qemu-aarch64.sh   # the serial TUI's image protocol: halfblocks | sixel | kitty | iterm2 | auto | off
EMBRA_NTP=off ./scripts/run-qemu-aarch64.sh    # the time server the OS asks in this boot: none, or EMBRA_NTP=<host>[:<port>] (QUICK-START.md, The clock)
EMBRA_VNC=1 ./scripts/run-qemu-aarch64.sh      # the display on a VNC server at 127.0.0.1:5900, password embraos: a virtio-gpu, a USB keyboard and a USB tablet
EMBRA_VNC=1 EMBRA_KBD=de EMBRA_KIOSK_MODE=1280x800 ./scripts/run-qemu-aarch64.sh   # the display console's knobs, as on x86_64 (QUICK-START.md); EMBRA_KIOSK=0 boots without it
EMBRA_VGPU=gl ./scripts/run-qemu-aarch64.sh    # on a Linux host: that virtio-gpu draws through the host's GPU, and the display console through it
# EMBRA_VGPU_RENDERNODE=<node> names the host's render node for it (/dev/dri/renderD128)
EMBRA_PCI_HOST=0000:01:00.0 ./scripts/run-qemu-aarch64.sh   # an aarch64 Linux host with KVM: a PCI device of this host in the VM through VFIO (scripts/lib/vfio.sh)
# EMBRA_FW_CODE=<code.fd> EMBRA_FW_VARS=<vars.fd> name another firmware pair than the host's edk2
EMBRA_BOOT=direct ./scripts/run-qemu-aarch64.sh    # kernel + initramfs from the host: no firmware, no GRUB menu
EMBRA_DHCP_START=10.0.2.200 ./scripts/run-qemu-aarch64.sh   # QEMU's DHCP leases this address: the banner's second URL
EMBRA_USB_HOST=0bda:c811 ./scripts/run-qemu-aarch64.sh      # hand a USB device of this host to the VM (a Wi-Fi adapter)
EMBRA_MEMORY=12G EMBRA_CPUS=8 ./scripts/run-qemu-aarch64.sh # the VM's memory (4G) and processors (4); EMBRA_CPU=<model> names another processor model
EMBRA_INSTANCE=1 EMBRA_SWARM_NET=1 ./scripts/run-qemu-aarch64.sh   # a second VM beside the first, on a disk of its own, with a card on a segment the instances share (QUICK-START.md)
EMBRA_ISO=output/images/embraos.iso ./scripts/run-qemu-aarch64.sh disk.qcow2   # boot the installer onto a blank qemu-img disk
EMBRA_ISO_AS=usb EMBRA_DISK_IF=nvme ...            # the medium as a USB stick, the target on NVMe (a DVD on virtio-scsi and
                                                   # virtio-blk by default; EMBRA_DISK_IF=scsi is virtio-scsi)
EMBRA_DISK_IF=nvme ./scripts/run-qemu-aarch64.sh disk.qcow2   # a disk on that bus without the medium (*.qcow2 is opened as qcow2)
```

> **Installing from the ISO.** The build
> writes `output/images/embraos.iso`, the installer medium of
> [QUICK-START.md](QUICK-START.md) for aarch64: GRUB's arm64 loader at
> `EFI/BOOT/BOOTAA64.EFI`, the same menu and the same installer, a DVD through El
> Torito or a USB stick through its GPT. Under QEMU:
> ```bash
> qemu-img create -f qcow2 disk.qcow2 40G
> EMBRA_ISO=output/images/embraos.iso ./scripts/run-qemu-aarch64.sh disk.qcow2   # GRUB's menu, then the installer on this terminal
> ./scripts/run-qemu-aarch64.sh disk.qcow2                                       # the installed disk on its own
> ```
> The medium is a virtual DVD on a virtio-scsi controller of its own
> (`EMBRA_ISO_AS=usb`: a USB stick on xHCI) and the disk is virtio-blk
> (`EMBRA_DISK_IF=nvme` or `scsi`, with the medium and without it). The medium
> stays first in the boot order, so after the installer's reboot its menu is
> back: leave QEMU with `Ctrl-A X` and start the disk alone. A hypervisor takes
> the ISO as a new VM's DVD drive, with a blank disk beside it. A release carries
> the medium as `embraos-<tag>-aarch64-<engine>.iso` with its checksum line and
> signature ([UPDATES-AND-BACKUPS.md](../OPERATIONS/UPDATES-AND-BACKUPS.md)).

> **Display window and a bridged network.**
> `EMBRA_VNC=1` gives the VM a display on a VNC server, as the x86_64 launcher
> does, with the display console's knobs (`EMBRA_KIOSK`, `EMBRA_KBD`,
> `EMBRA_KIOSK_MODE`). The launcher opens no window of its own. To see the console on a
> window — the boot log and then the display console, the web console with keyboard
> and mouse — run QEMU by hand with a virtio-gpu device and a USB keyboard and tablet
> on xHCI (the `virt` machine has no keyboard or pointer of its own):
> ```bash
> cp "$(brew --prefix)/share/qemu/edk2-arm-vars.fd" /tmp/embraos-vars.fd
> qemu-system-aarch64 -machine virt -accel hvf -cpu host -m 4G -smp 4 \
>   -drive if=pflash,format=raw,readonly=on,file="$(brew --prefix)/share/qemu/edk2-aarch64-code.fd" \
>   -drive if=pflash,format=raw,file=/tmp/embraos-vars.fd \
>   -drive file=output/images/embraos.img,format=raw,if=virtio \
>   -smbios "type=11,value=embra.cols=$(tput cols) embra.rows=$(tput lines)" \
>   -device virtio-gpu-pci -display cocoa -serial mon:stdio \
>   -device qemu-xhci -device usb-kbd -device usb-tablet \
>   -nic user,hostfwd=tcp:127.0.0.1:8443-:8443,hostfwd=tcp::3345-:3345,hostfwd=tcp::3346-:3346,hostfwd=tcp::3347-:3347,hostfwd=tcp::3348-:3348
> ```
> `-device ramfb` in place of `-device virtio-gpu-pci` gives the firmware's own
> framebuffer, which the kernel's `simpledrm` takes over: it shows GRUB's menu, the boot
> log, the banner with the URL and the display console. The display is
> 800x600 there: edk2's `ramfb` driver (`OvmfPkg/QemuRamfbDxe`) offers 640x480,
> 800x600 and 1024x768 and starts in the second, so the request for 1920x1080
> leaves it as it is.
>
> For a lease from the LAN instead of QEMU's user network, replace the `-nic user,…`
> line with `-nic vmnet-bridged,ifname=en0,model=virtio-net-pci` (`en0`, or the
> interface `route -n get default` names) and run the command under `sudo`:
> Apple's vmnet framework wants an entitlement Homebrew's QEMU lacks. There are no
> port forwards in that mode; the banner's second URL, on the leased address, is the
> one to open, from this Mac or from another machine on the LAN (the certificate
> names that address; the browser warns about the machine's own CA until its
> certificate is imported once, `/api/ca.crt`: QUICK-START.md, The web console's certificate).

Press `Ctrl-A X` to exit QEMU. On first boot the Config Wizard runs (the licence's question, the console passphrase, the name, the providers reached directly, through the gateway or not at all with a native model (experimental), LLM provider
+ credentials, timezone), then Learning Mode forms and seals the soul.
Once the soul is sealed, run `/embeddings backfill` once: the seed knowledge packs
load before the wizard writes a configuration, so their nodes have no vectors until
backfilled (see `docs/BUILD/QUICK-START.md`).

> **Upgrading from the pre-volume flow? Delete the stale Mac-side `buildroot-src/`.**
> `run-qemu-aarch64.sh` prefers `buildroot-src/output/images/` over `output/images/`
> (where Step 5 copies the volume build's image + kernel), so a leftover
> `buildroot-src/` from the old bind-mount flow shadows every freshly built image
> with a stale one. Delete it — this also returns ~60 GB of disk:
> ```bash
> rm -rf buildroot-src
> ```
> Fresh clones never have a Mac-side `buildroot-src/` (the tree lives in the named
> volume), so this is one-time migration cleanup only.
> An explicit image outranks both locations: `./scripts/run-qemu-aarch64.sh /path/to/embraos.img`, or `EMBRAOS_IMAGE=/path/to/embraos.img ./scripts/run-qemu-aarch64.sh` (argument → `$EMBRAOS_IMAGE` → `buildroot-src/output/images/` → `output/images/`).

> **Storage engine:** `--storage-engine rocksdb` (battle-tested) or `fjall` (pure
> Rust) is required and is baked into the `embrad` binary at build time. WardSONDB
> locks the choice into the DATA partition on first boot via a `.engine` marker —
> switching later requires wiping DATA. `--buildroot-only` ignores the flag (Rust is
> not rebuilt there). Back up before switching.

> **Buildroot version:** `2026.02.3`, held by its commit, and the tree builds on that
> release alone ([QUICK-START.md](QUICK-START.md), Buildroot version). A `buildroot-src`
> checked out at another release is taken to it by the script, which **wipes
> `buildroot-src/output/`** (one long full rebuild). A `buildroot-src` with a changed or
> an added file stops the build: take the change out ([Troubleshooting](#error-buildroot-src-differs-from-buildroots-own-tree-nothing-is-built)).

> **Build memory / parallel jobs (`JOBS`):** the Docker pass runs Buildroot at `nproc`
> jobs per package. Two phases want memory: the toolchain's bootstrap (GCC and glibc),
> and WPE WebKit's compile, the heaviest phase of the build: measured on the x86_64 build of the same
> WebKit 2.50.5 (GCC 14.3.0, `-O2 -g0`), a WebCore unified-source bundle compiles in a
> 3 GiB process, the heaviest in 5 GiB, and the link of libWPEWebKit takes 1.1 GiB.
> The script runs WebKit's ninja at `JOBS`, every core by default, so plan about
> 3.5 GiB of VM memory per job: 56 GiB at 16 jobs, 14 GiB at 4. Give the VM the memory
> (OrbStack: `orb config set memory_mib 61440 && orb restart`; Docker Desktop:
> Settings, Resources) or cap the jobs with `JOBS`, which the script passes
> into the container: the script hands it to the make-based packages through make's jobserver, to
> the cmake ones (WebKit, LLVM) as `BR2_JLEVEL` and to cargo as `CARGO_BUILD_JOBS`. `JOBS` defaults to all cores; set it
> only when the VM is smaller than the jobs want. Too little memory shows as `Killed
> signal terminated program cc1plus`
> ([troubleshooting](#killed-signal-terminated-program-cc1plus-oom-compiling-webkit)).
> ```bash
> JOBS=4 ./scripts/build-image-aarch64.sh --storage-engine rocksdb
> ```
> On a Linux host (no Docker), just prefix: `JOBS=4 ./scripts/build-image-aarch64.sh
> --storage-engine rocksdb`.

> **In-OS Rust toolchain (Guardian):** Step 3.5 downloads a SHA-256-verified Rust
> toolchain — host `rust-1.98.1-aarch64-unknown-linux-gnu` + arch-agnostic
> `rust-std-1.98.1-wasm32-unknown-unknown` — into `vendor/rust-toolchain`, baked into
> the rootfs at `/opt/rust` for embra-guardian-v1. It is staged in the container;
> `vendor/rust-toolchain` rides the `-v "$PWD":/work` bind mount. First build needs network for this. CUDA's
> libraries, the firmware and the toolchain are the three largest items in the image: about 515 MiB,
> about 375 MiB, NVIDIA's included, and about 180 MiB of a root filesystem of about 1570 MiB, as
> compressed in the SquashFS (the model server with its backends is about 180 MiB more). The pin moves with its hash lines in
> `scripts/rust-toolchain.sha256` ([QUICK-START.md](QUICK-START.md));
> `RUST_TOOLCHAIN_VERSION` alone stops the build at the download check. An
> image with a different pin leaves the operator's own Guardian tools unloaded until the
> operator runs `/guardian rebuild --all`; the shipped tools, unless edited, are built
> again at boot.

> **Embedding model (Step 3.6):** Downloads `BAAI/bge-small-en-v1.5` (~133 MB, SHA-256-verified) into
> `vendor/embedding-model` and bakes it into the rootfs for in-process semantic KG retrieval.
> Architecture-independent — the same bytes serve x86_64 and aarch64 — and, like Step 3.5, on a
> Mac it runs in the container with the rest of the build. The build fails if the model is
> missing from the rootfs rather than shipping keyword-only retrieval.

> **Port forwarding:** QEMU forwards 8443 (REST) on the host's loopback only (the gRPC ports, 50000 to 50004, the database's, 8090, and the API of the ledger's database, 8092, bind the machine's loopback and are not forwarded),
> and 3345 (HTTPS — https://localhost:3345/embraOS, behind the console's access token) on every host interface, in both UI modes, with the swarm's three ports beside it (embraOS-Epoch-Swarm, experimental: 3346 for its page, 3347 for the links between the machines of an epoch, 3348 for the ledger's database);
> other machines on the host's network reach the web console, only with the URL embraOS printed at boot, and those three ports, and nothing else. apid's REST port answers `/health`
> to any caller, and nothing else (the version and the brain's status, the LLM provider's
> probe among it, are on the web console's status strip). Test:
> ```bash
> curl http://localhost:8443/health
> ```

> **Backup & restore:** macOS can't loop-mount the image natively, so
> `embraos-backup-mac.sh` runs the Linux backup script inside a privileged Docker
> container. Stop the VM first (`/reboot halt` in a session).
> ```bash
> ./scripts/embraos-backup-mac.sh backup --label pre-rebuild
> ./scripts/embraos-backup-mac.sh restore            # latest; restore <name> for a specific one (asks y/N, then replaces STATE + DATA)
> ./scripts/embraos-backup-mac.sh list
> ./scripts/embraos-backup-mac.sh verify
> ./scripts/embraos-backup-mac.sh --image ~/images/embraos.img verify   # an image outside the project
> ```
> Backups live in `~/embraOS_BACKUPS/` (override `EMBRAOS_BACKUP_DIR`) and are
> interchangeable with Ubuntu backups.

---

## The Gory Details

Everything below is reference: the build pipeline explained step by step, the in-OS
Rust toolchain, what differs from x86_64, backup internals, and
troubleshooting for when the happy path breaks.

### Why this build

Running an x86_64 guest under QEMU on Apple Silicon falls back to TCG software
emulation — 5–10× slower. An ARM64 guest runs through **HVF** (Hypervisor.framework)
with `-cpu host` on the `virt` machine at near-native speed. This guide produces that
ARM64 image and boots it under `qemu-system-aarch64 -accel hvf`.

### macOS prerequisites — deep dive

**Rust via rustup, not Homebrew.** If Rust was installed via Homebrew, remove it first
to avoid PATH conflicts:

```bash
brew uninstall rust
```

**Docker (OrbStack recommended).** Used for the image build (all of it but the web
console's bundle) and the backup/restore workflow (both need Linux-only tooling). Docker Desktop also works;
OrbStack is faster and lighter on Apple Silicon. Both default to `linux/arm64`
containers on Apple Silicon — host tools run natively, Buildroot cross-compiles the
kernel and packages for aarch64.

### The build pipeline, step by step

`build-image-aarch64.sh` is `build-image.sh --arch aarch64`: one script builds both
architectures, and a table at its head holds what differs between them. It runs the
whole pipeline on Linux. On a Mac it builds the web console's bundle (Step 0.5) and
runs itself again in Docker's `linux/arm64` container, which takes the bundle as built
(`EMBRA_WEB_UI_BUILT=1`).

- **Step 0.5 — embra-web frontend (Trunk → WASM).** Builds `crates/embra-web-ui` with
  Trunk so `embra-web` can embed `dist/` via `rust-embed`. wasm32 output is
  host-arch-agnostic — identical on x86_64 and aarch64 hosts. Aborts unless `trunk` is
  there at the pinned version. Runs only when not `--buildroot-only`.
- **Step 0.7 — Buildroot's tree and toolchain.** Linux-only. Clones Buildroot (into an
  existing-but-empty `buildroot-src` too — the named-volume mountpoint case), ensures it
  is at the pinned commit with no other file in it (`take_buildroot`), removes an
  output built for another C library, dircleans the embraOS + upstream packages, stages
  the pinned kernel tarball (Step 4a, verified against `scripts/linux-kernel.sha256`:
  the toolchain's kernel headers are its), configures `embraos_aarch64_defconfig`, and
  builds the toolchain alone (`make toolchain`: GCC 14.3 and glibc 2.42).
- **Step 1 — Rust binaries, linked by that toolchain.** `export_image_toolchain`
  (`scripts/lib/image-common.sh`) hands cargo the toolchain's C and C++ compilers, its
  linker and its sysroot, so the programs link against the image's own glibc and
  libstdc++; then `cargo build --release --locked --target aarch64-unknown-linux-gnu
  --workspace --exclude embra-init`, and `embra-init` alone, static (`-C
  target-feature=+crt-static`: the initramfs carries no loader). Builds all 16
  workspace members including `wardsondb` (vendored at `crates/wardsondb` — no
  sibling repository).
- **Step 3 — initramfs.** `create_initramfs.sh` (RUST_TARGET-aware) packs `embra-init`
  as `/init` into `initramfs.cpio.gz`, which `post_build.sh` places in the slot's
  `/boot` beside the kernel. This step and the next two run under `--buildroot-only` too.
- **Step 3.5 — in-OS Rust toolchain.** See [In-OS Rust toolchain](#in-os-rust-toolchain-embra-guardian-v1)
  below.
- **Step 3.6 — embedding model.** Stages `BAAI/bge-small-en-v1.5` into
  `vendor/embedding-model`, verified against its pinned hashes (the Embedding model
  note above).
- **Step 4 — Buildroot.** Builds the rest of the configuration: the kernel (`Image`,
  installed into the rootfs at `/boot`) + GRUB (`BOOTAA64.EFI`) + SquashFS rootfs +
  `embraos.img`. On a Mac, the script mounts the named volume
  `embraos-br-aarch64` at `buildroot-src` (and `embraos-target-aarch64` at `target`),
  keeping the tree and all build output on the Docker VM's native filesystem instead of
  the bind mount.
- **Step 5 — copy outputs.** `embraos.img`, `Image` (the direct boot path) and
  `rootfs.squashfs` (the slot image an OS update ships) → `output/images/` (copied
  out of the volume onto the host tree), then the same disk converted for the other
  hypervisors with `qemu-img`, a folder each under `output/images/`:
  `vmware/embraos.vmdk` (a disk for Fusion and VirtualBox), `hyper-v/embraos.vhdx`
  (Hyper-V generation 2, Secure Boot off) and `vmware/embraos.ova` (VMware
  Fusion on Apple Silicon; hardware version 20, guest type "Other 6.x or later Linux
  (64-bit)", the disk on an NVMe controller, a VMXNET3 adapter and a USB 3
  controller for the keyboard and the pointer: the kernel builds VMware's
  paravirtual SCSI driver for x86 alone, so the aarch64 descriptor does not
  declare the controller the x86_64 one does). Each is checked against the raw
  image's size. `parallels/` holds `embraos.vmx` beside a copy of the VMDK: the
  machine Parallels Desktop imports on an Intel Mac
  ([QUICK-START.md](QUICK-START.md)), written here with VMware's Arm guest type
  (`arm-other6xlinux-64`) and the disk on SATA. Parallels' list of what Apple silicon Macs do not support
  ([KB 128914](https://kb.parallels.com/en/128914)) names
  the import of VMware machines and NVMe disks, so the import may be refused
  there and the installer medium may be the one way in. Beside the raw image
  `embraos.iso`, the installer medium for aarch64
  (`write_installer_iso`: xorriso and GRUB's arm64 modules, both built by
  Buildroot inside the Docker pass; [Boot](#3-boot)).

> **The bindgen-based crate:** the in-tree `wardsondb` crate pulls in
> `rust-librocksdb-sys`, the one crate of the lock that runs `bindgen`; both storage
> engines are compiled into every build, so it is built whichever engine the image
> uses. `export_image_toolchain` points it at the toolchain's sysroot
> (`BINDGEN_EXTRA_CLANG_ARGS_<triple>`), and every C library a crate builds is built
> from the crate's own source and linked in (pkg-config finds nothing for the image's
> triple).

### In-OS Rust toolchain (embra-guardian-v1)

embra-guardian-v1 compiles dynamic tools — whether an operator pastes the Rust module
or the intelligence proposes one, both soul-checked first (intelligence proposals are
also operator-approved) — to WebAssembly **with a Rust toolchain inside the image**, then
runs them in a `wasmtime` sandbox. Step 3.5 stages that toolchain.

- **What it downloads:** host `rust-1.98.1-aarch64-unknown-linux-gnu` (aarch64 because
  it runs *inside* the aarch64 guest, and built for glibc like the image;
  `aarch64-unknown-linux-gnu` is a Tier-1 target with host tools, so a prebuilt
  `rustc`/`cargo` exists) + arch-agnostic
  `rust-std-1.98.1-wasm32-unknown-unknown`. Both are SHA-256-verified against the
  pins in `scripts/rust-toolchain.sha256` (the `xz_hash` values of the signed channel
  manifest), never against a checksum fetched beside the download.
- **Where it goes:** staged into `vendor/rust-toolchain`, installed read-only at
  `/opt/rust` in the rootfs by the `embra-rust-toolchain` Buildroot package. `rustc`
  resolves its sysroot relative to its own binary, so the staged tree is
  position-independent under the prefix.
- **Where it runs:** on the Linux host, or in the container on a Mac.
  `vendor/rust-toolchain` rides the `-v "$PWD":/work` bind mount, so it persists to the
  host tree. A stage of the pinned version for the image's triple is kept (`in-OS Rust toolchain already staged (<version> for <triple>) —
  skipping`); another version, or another triple, is staged again
  (`stage_rust_toolchain`, `scripts/lib/image-common.sh`).
- **Arch parameterization (no sed):** the Buildroot tree builds either arch from one
  committed copy. `buildroot/external.mk` derives
  `EMBRAOS_RUST_TARGET = $(if $(BR2_aarch64),aarch64-unknown-linux-gnu,x86_64-unknown-linux-gnu)`,
  and every package `.mk` (`embrad`, `embra-web`, `wardsondb`, …) uses
  `target/$(EMBRAOS_RUST_TARGET)/release` in its `_SITE`. `embra-rust-toolchain.mk` is
  arch-agnostic (it copies `vendor/rust-toolchain`, no target triple). The kernel
  filename is resolved by `post_image.sh` from the build's output (`Image` or `bzImage`
  in `BINARIES_DIR`). Selecting the arch is
  entirely the defconfig's job (`embraos_aarch64_defconfig` sets `BR2_aarch64=y`).

### What Changed from x86_64

#### aarch64-specific files (committed in-tree)

| File | Purpose |
|---|---|
| `buildroot/configs/embraos_aarch64_defconfig` | ARM64 Buildroot configuration |
| `buildroot/board/embraos/linux-aarch64.fragment` | The kernel options of aarch64 alone, merged after the shared `linux.fragment` |
| `scripts/build-image-aarch64.sh` | A one-line shim: `build-image.sh --arch aarch64` |
| `scripts/run-qemu-aarch64.sh` | QEMU launch with HVF acceleration |
| `scripts/embraos-backup-mac.sh` | macOS wrapper for backup/restore via Docker (a tool of a macOS host, for either architecture) |
| `scripts/seed-state-mac.sh` | macOS wrapper for STATE/DATA pre-seeding via Docker (a tool of a macOS host, for either architecture) |

#### Files both architectures share

Each takes the architecture as a parameter: one committed tree builds both, and
nothing is edited for either.

| File | What it does |
|---|---|
| `scripts/create_initramfs.sh` | Respects `RUST_TARGET` env var; defaults to `x86_64-unknown-linux-gnu` when unset |
| `buildroot/external.mk` | Defines `EMBRAOS_RUST_TARGET = $(if $(BR2_aarch64),aarch64-…,x86_64-…)` |
| `buildroot/package/*/*.mk` (10) | `_SITE` is `target/$(EMBRAOS_RUST_TARGET)/release` |
| `buildroot/board/embraos/post_image.sh` | Detects the kernel (`Image`/`bzImage`) in `BINARIES_DIR`, stages the ESP (GRUB's loader, the slot's `grub.cfg`, `grubenv`), renders `genimage.cfg.in` from `layout.sh`, runs genimage and checks the layout |
| `buildroot/board/embraos/boot-menu.sh` | Renders `grub.cfg.in` with the kernel name and `console=ttyAMA0`; `post_build.sh` calls it for the slot's copy of the menu (`/usr/share/embra/grub.cfg`), the file `post_image.sh` gives the ESP |
| `buildroot/board/embraos/genimage.cfg.in` | A template: the sizes from `layout.sh` (resolved per build); the kernel lives inside each slot's SquashFS, so the template names no kernel |

#### How the aarch64 pipeline tracks canonical

| Area | aarch64 behaviour (matches canonical x86_64) |
|---|---|
| Step 0.5 (Trunk → WASM) | Builds `crates/embra-web-ui` before the cargo cross-build; needs host `trunk` + `wasm32-unknown-unknown` |
| Step 3.5 (in-OS Rust toolchain) | Stages `vendor/rust-toolchain` (aarch64 host triple); in the container on a Mac |
| Buildroot pin | `2026.02.3` by its commit, on every build (stops on a changed or added file; wipes `output/` when it goes from another release to this one) |
| dirclean list | The ten programs' packages, `embra-rust-toolchain`, `embra-embedding-model`, `git`, `openssl`, `libcurl` and `openssh` (`build-image.sh`) |
| defconfig packages | `BR2_PACKAGE_EMBRA_WEB=y` and `BR2_PACKAGE_EMBRA_RUST_TOOLCHAIN=y`, as x86_64's |

#### Defconfig differences (aarch64 vs x86_64)

Only these lines differ — everything else (packages, overlay, filesystem) is identical:

| Setting | x86_64 | aarch64 |
|---|---|---|
| Architecture | `BR2_x86_64=y` | `BR2_aarch64=y` |
| Kernel config method | `BR2_LINUX_KERNEL_USE_DEFCONFIG=y` | `BR2_LINUX_KERNEL_USE_ARCH_DEFAULT_CONFIG=y` |
| Kernel defconfig name | `BR2_LINUX_KERNEL_DEFCONFIG="x86_64"` | *(not needed — arch default is implicit)* |
| Kernel fragments (`BR2_LINUX_KERNEL_CONFIG_FRAGMENT_FILES`) | `linux.fragment` and `linux-x86_64.fragment` | `linux.fragment` and `linux-aarch64.fragment` |
| GRUB target | `BR2_TARGET_GRUB2_X86_64_EFI=y` | `BR2_TARGET_GRUB2_ARM64_EFI=y` |
| Microcode | `BR2_PACKAGE_EMBRA_INTEL_MICROCODE=y`: Intel's bundle at the version `buildroot/package/embra-intel-microcode` pins, its files kept off the rootfs for `/boot/ucode.cpio`; `BR2_PACKAGE_EMBRA_AMD_MICROCODE=y`: AMD's files of the linux-firmware release `buildroot/package/embra-amd-microcode` pins | *(none)* |

> **Why `USE_ARCH_DEFAULT_CONFIG`?** Buildroot's `USE_DEFCONFIG` appends `_defconfig` to
> the value you provide. ARM64's generic kernel config is named `defconfig`, so
> `USE_DEFCONFIG="defconfig"` produces the invalid target `defconfig_defconfig`.
> `USE_ARCH_DEFAULT_CONFIG` uses the architecture's default directly.

#### QEMU differences

| Setting | x86_64 | aarch64 |
|---|---|---|
| Binary | `qemu-system-x86_64` | `qemu-system-aarch64` |
| Machine | `-machine q35` on the UEFI path, QEMU's default `pc` on the direct path | `-machine virt` |
| Firmware (UEFI path) | OVMF (`/usr/share/OVMF/OVMF_CODE_4M.fd`, the `ovmf` package) or QEMU's `edk2-x86_64-code.fd` | `edk2-aarch64-code.fd` (Homebrew's qemu) or AAVMF (`qemu-efi-aarch64`) |
| Loader | `EFI/BOOT/BOOTX64.EFI` | `EFI/BOOT/BOOTAA64.EFI` |
| Acceleration on macOS | `-accel hvf` (`run-qemu.sh` passes it on every Mac; an x86_64 guest runs under HVF on an Intel Mac only) | `-accel hvf` (native — near-native speed) |
| CPU | `-cpu host` under KVM and under HVF, QEMU's default under TCG, or `EMBRA_CPU`'s model | `-cpu host` under HVF and under KVM, `-cpu max` under TCG, or `EMBRA_CPU`'s |
| Kernel image | `bzImage` | `Image` |
| Consoles | `console=tty0 console=ttyS0` | `console=tty0 console=ttyAMA0` (the serial line, last, owns `/dev/console`; embra-init's and embrad's boot messages go to it and to the display both; both consoles rendered into `grub.cfg` by `post_build.sh`, the serial one alone passed by the direct path) |
| Default UI | embra-web console; `EMBRA_TUI=1` → serial TUI | identical |
| Port forwards | 127.0.0.1:8443; *:3345, *:3346, *:3347, *:3348 (both UI modes; 100 higher for each `EMBRA_INSTANCE`) | identical |
| Display | `EMBRA_VNC=1` — a VNC server on the host's loopback beside the serial line | the same switch, with a virtio-gpu, a USB keyboard and a USB tablet; for a window, `-device virtio-gpu-pci -display cocoa` with a USB keyboard and tablet by hand ([Boot](#3-boot)) |
| Network | QEMU's user network; `EMBRA_DHCP_START=<address>` picks the leased address | identical; a bridged NIC through `vmnet-bridged` under `sudo` ([Boot](#3-boot)) |
| Display console | the web console on the display through WPE WebKit and cog | the same stack, on a virtio-gpu display with a USB keyboard and tablet (1920x1080; the command under [Boot](#3-boot)) or on `ramfb`, the firmware's framebuffer (800x600), through `EMBRA_VNC=1` on the launcher or in a window by hand (WebKit's compile is the heaviest phase of the build: about 3.5 GiB of VM memory per job, the `JOBS` note above) |
| Kernel fragments | `linux.fragment` + `linux-x86_64.fragment`, read back at build time; the wireless drivers and the GPU modules (`xe`, `vmwgfx`, NVIDIA's) as modules and no other | `linux.fragment` + `linux-aarch64.fragment` (the five frequency drivers the base configuration leaves as modules, built in), read back the same way; the wireless drivers and the GPU modules (those and `amdgpu`) as modules and no other: `post_build.sh` takes out the ones the arm64 base configuration makes beside them. The base configuration's own wireless drivers stay and are on embrad's list like the fragment's, but for Qualcomm's WCN36xx, which the fragment turns off (its firmware is named by a board's device tree) |
| Installer medium | `embraos.iso`, UEFI, bare metal and the hypervisors | `embraos.iso` for this architecture: GRUB's arm64 loader (`BOOTAA64.EFI`), the same menu and installer, `EMBRA_ISO` on the launcher ([Boot](#3-boot)) |
| Microcode | `/boot/ucode.cpio` with Intel's and AMD's files, loaded first | the empty archive, so GRUB's line is the same |

### Backup & Restore

The Ubuntu build uses `embraos-backup.sh` with `sudo` for loop-mounting disk image
partitions. macOS can't do this natively, so `embraos-backup-mac.sh` wraps the same
script inside a privileged Docker container. No `sudo` needed — Docker runs the
container as root.

#### Setup

`embraos-backup-mac.sh` ships committed in `scripts/` alongside the original
`embraos-backup.sh` (Ubuntu/Linux) — nothing to set up.

#### Usage

Same commands as the original; each of them, `list` and `self-test` too, needs Docker running, and `backup`, `restore` and `verify` refuse while a VM has the image open:

```bash
./scripts/embraos-backup-mac.sh backup --label pre-rebuild
./scripts/embraos-backup-mac.sh restore
./scripts/embraos-backup-mac.sh restore 2026-04-15_143000_pre-rebuild   # a name from `list`
./scripts/embraos-backup-mac.sh list
./scripts/embraos-backup-mac.sh verify
./scripts/embraos-backup-mac.sh --image ~/images/embraos.img verify   # a specific image
```

`--image <path>` (or `EMBRAOS_IMAGE`) targets an image anywhere on the host: the
wrapper resolves it host-side and bind-mounts the file alone into the container
(read-write, since `restore` writes the image), then hands the container path to
the inner script.

#### How it works

The wrapper spins up a privileged `ubuntu:24.04` container with two volume mounts — three when the image lives outside the project root:

| Container path | Host path | Purpose |
|---|---|---|
| `/work` | Project root | Disk image + scripts (read/write) |
| `/backups` | `~/embraOS_BACKUPS` | Backup storage (persists across runs) |
| `/mnt/image/<name>` | The image, the file alone | Only when `--image`/`EMBRAOS_IMAGE` points outside the project root (read-write — `restore` writes the image) |

`--privileged` gives the container loop device access for `mount -o loop`. The container
installs `rsync` and `python3`, then runs the original `embraos-backup.sh`
unchanged (partition geometry comes from `partx`, in the base image). The QEMU-running check happens on the host side before Docker starts, since
the container can't see host processes. Backups made on Ubuntu and Mac are
interchangeable.

#### Workflow

```bash
# 1. Stop the VM (/reboot halt in a session)

# 2. Backup
./scripts/embraos-backup-mac.sh backup --label pre-rebuild

# 3. Rebuild the image (re-runs Step 3.5 — a no-op if already staged)
./scripts/build-image-aarch64.sh --buildroot-only

# 4. Restore into the fresh image
./scripts/embraos-backup-mac.sh restore

# 5. Boot and verify
./scripts/run-qemu-aarch64.sh
# In TUI: /status, /sessions, memory_scan
```

### Pre-seeding STATE and DATA

`seed-state.sh` writes operator-provided files into a built image's STATE/DATA partitions
before first boot — root CA certificates, knowledge packs, importable intelligence graphs,
a soul hash. It loop-mounts ext4, which macOS cannot do, so `seed-state-mac.sh` wraps it in
a privileged Docker container the same way `embraos-backup-mac.sh` does. An encrypted STATE
or DATA is refused, by both scripts, with nothing changed.

The seeding logic itself is arch-neutral (partition layout comes from the one
`genimage.cfg.in` that builds both arches), so this wrapper is equally correct for x86_64
images — it is a macOS-host tool, not an ARM tool.

#### Setup

`seed-state-mac.sh` ships committed in `scripts/` alongside `seed-state.sh` — nothing to set up.

#### Usage

The options of `seed-state.sh`, and `--dry-run` of its own (`--update-key <pem>`, the
release signing key of your own, is bound into the container as one read-only file):

```bash
./scripts/seed-state-mac.sh --ca-dir /path/to/dir-with-rootCA.pem
./scripts/seed-state-mac.sh --seed-dir ~/my-packs --import-dir Imported_Intelligence   # your own packs; the OS's are in the image
./scripts/seed-state-mac.sh --wipe state,data --yes       # clean first boot, no confirmation prompt
./scripts/seed-state-mac.sh --dry-run --ca-dir ~/certs    # print the command, run nothing
```

#### How it works

| Container path | Host path | Purpose |
|---|---|---|
| `/work` | Project root | Disk image + scripts (read/write) |
| `/mnt/image/<name>` | The image, the file alone | Only when it lives outside the project root |
| `/mnt/{phase0,import,seed,ca}` | The matching `--*-dir` | Only for directories outside the project root (read-only) |
| `/mnt/update-key.pem` | The `--update-key` file | Only for a file outside the project root (read-only) |

Host paths are translated automatically: anything inside the project root becomes a
`/work/...` path, anything outside gets its own bind mount. The mapping is printed before
the container starts — worth reading, because Docker Desktop's file-sharing allowlist fails
*silently*, presenting an empty directory rather than an error (OrbStack has no allowlist).

Unlike the backup wrapper, this one installs **no apt packages**: partition geometry comes
from `partx` and mounting from `mount`, both in `ubuntu:24.04`'s base image. It runs offline.

The QEMU-running check happens on the host side before Docker starts, since the container
can't see host processes. It asks each running VM which files it has open, and goes by the
drives its command line names, with the image under an instance's overlay (`EMBRA_INSTANCE`),
where that can't be read (another user's VM). So a VM running a *different* image doesn't
block the seed, and an embraOS VM whose drives can't be told does.

#### Workflow

Order matters — **seed after the build, not before**. Every Buildroot pass regenerates empty
`state.ext4`/`data.ext4` and overwrites `output/images/embraos.img`, so a seed applied before
a rebuild is silently discarded.

```bash
# 1. Build (the Docker pass), which copies embraos.img out to output/images/
./scripts/build-image-aarch64.sh --buildroot-only

# 2. Seed the freshly built image
./scripts/seed-state-mac.sh --ca-dir /path/to/dir-with-rootCA.pem

# 3. Boot
./scripts/run-qemu-aarch64.sh
# Confirm: embrad's "Operator CA trust: merged …" line on the serial console names each accepted
# cert file; in a session, system_logs shows the brain's "operator CA drop-ins: N certificate(s)"
```

### Troubleshooting — Step 0.5 / Step 3.5

#### `ERROR: the embra-web frontend is packed with trunk …` / wasm32 target missing

**Symptom:** Step 0.5 aborts because `trunk` is missing or is another version than the one
the build is pinned to (`scripts/lib/build-paths.sh`), or `trunk build` fails on a missing
`wasm32-unknown-unknown` target.

**Fix:**

```bash
rustup target add wasm32-unknown-unknown
cargo install trunk --locked --version 0.21.14
```

`trunk` and the wasm32 target are host-side only (wasm32 output is arch-agnostic — the
same on Apple Silicon and x86_64). Step 0.5 runs natively on macOS, not in Docker.

#### `ERROR: xz is required` / `sha256sum is required` / `curl is required`

**Symptom:** Step 3.5 aborts on a missing tool.

**Cause:** a Linux host without them. On a Mac, Step 3.5 runs in the container, and
the script installs `xz-utils` and `curl` there (`sha256sum` ships in
`coreutils` in the base image).

**Fix:** On a bare ARM64 Linux host: `apt-get install -y xz-utils curl coreutils`.

#### `ERROR: rust-1.98.1-aarch64-unknown-linux-gnu.tar.xz does not match its pin`

**Cause:** A truncated or altered download. The tarball is verified in a temporary directory before `vendor/rust-toolchain` is touched, so the staged tree is not involved.

**Fix:** Run the build again; removing the staged tree makes it stage anew:

```bash
rm -rf vendor/rust-toolchain
```

The expected hash is the pin in `scripts/rust-toolchain.sha256`, and the script verifies
the download against it. If it persists, check network / proxy interception of
`static.rust-lang.org`. A `no pinned sha256 for …` error means `RUST_TOOLCHAIN_VERSION`
moved without its pins: take the `xz_hash` values from
`https://static.rust-lang.org/dist/channel-rust-<version>.toml` and add a line for each
tarball.

#### `ERROR: linux-6.18.71.tar.xz does not match its pin` / `no pinned sha256 for linux-…`

The kernel is pinned the same way (Step 4a, before Buildroot builds its toolchain, inside the
Docker pass on a Mac): `LINUX_KERNEL_VERSION` in `scripts/lib/image-common.sh`, the same version in both
defconfigs (`BR2_LINUX_KERNEL_CUSTOM_VERSION_VALUE`, with the headers series
`BR2_PACKAGE_HOST_LINUX_HEADERS_CUSTOM_<x_y>` of its first two digits), and the hash line in
`scripts/linux-kernel.sha256`, kernel.org's own from the signed `sha256sums.asc` of the
series. Buildroot checks no hash for a custom kernel version, so this check is the only one.
A mismatch removes the tarball from `buildroot-src/dl/linux/` (the named volume) and stops;
a missing line means the version moved without its pin. `KERNEL_MIRROR` overrides the
`cdn.kernel.org` base.

#### `ERROR: buildroot-src differs from Buildroot's own tree; nothing is built`

**Cause:** a file of `buildroot-src` was changed, or one was added; the lines under the
error name them. The recipes and the hash of every stock package's download are in that
tree, so nothing is built from one that is not Buildroot's.

**Fix:** Take the changes out and run the build again. On a Linux host
`git -C buildroot-src stash -u` keeps them. On a Mac the tree is not in the checkout: it is
the Docker volume `embraos-br-aarch64` (an Intel Mac's is `embraos-br-x86_64`). Copy out
what is to be kept, then remove the volume; the next build clones the tree again and is one
long full build:

```bash
docker run --rm -v embraos-br-aarch64:/br -v "$PWD":/out ubuntu:24.04 cp -r /br/<path> /out/
docker volume rm embraos-br-aarch64
```

What an image needs beyond Buildroot's recipes goes into this repository, under
`buildroot/`.

#### `ERROR: the programs under … were built on another Buildroot than this build's`

**Cause:** `--buildroot-only` takes the programs of the last full build, and another
release of Buildroot linked those. Nothing was removed.

**Fix:** Run a full build (`--storage-engine <fjall|rocksdb>`).

#### `ERROR: Buildroot's tag … names …, and this tree is pinned to …`

**Cause:** the release's tag in `buildroot-src` is not the commit
`scripts/lib/buildroot-tree.sh` names. A release's tag does not move: it was changed
there, or where it was fetched from.

**Fix:** Remove `buildroot-src` (on a Mac `docker volume rm embraos-br-aarch64`) and let
the build clone it again. When the error stays, the clone's source is not Buildroot's
repository as it was released: clone it yourself and check the tag its maintainer signed
(`git -C <clone> tag -v 2026.02.3`, with the public key
`18C7DF2819C1733D822D599EA500D6EE9CB0E540` in your keyring).

Note: a `buildroot-src` that was at another release is taken to the pinned one with its
`output/` wiped, so the first build on a new pin is one long full rebuild.

#### embra-web shows a blank page

**Cause:** Step 0.5 didn't produce the frontend bundle.

**Fix:** Confirm `crates/embra-web-ui/dist` exists after Step 0.5; re-run
`./scripts/build-image-aarch64.sh --storage-engine rocksdb` (or
`(cd crates/embra-web-ui && trunk build --release)`), then rebuild the image so
`embra-web` re-embeds it. Or fall back to the serial TUI with `EMBRA_TUI=1`.

### Troubleshooting — Step 1 (the Rust programs)

#### `Could not find protoc`

**Symptom:** `embra-common` build fails with `Could not find protoc`.

**Cause:** `protoc` isn't installed. `embra-common` uses `prost-build` to compile
`.proto` files for gRPC at build time.

**Fix:** on a Mac the script installs `protobuf-compiler` in the container; on a Linux
host, `apt-get install -y protobuf-compiler`, then re-run.

> **zsh gotcha (paste).** If paste fails with `no matches found` or `command not
> found`, you missed the `setopt interactive_comments` callout at the top of
> [Quick Start](#quick-start) — that's the actual fix. (`setopt no_nomatch`
> suppresses the symptom but doesn't make `#` work as a comment.)

### Buildroot arch parameterization (how it works)

There is **no per-arch sed and nothing to revert** — the Buildroot external tree builds
either arch from a single committed copy:

- `buildroot/external.mk` defines
  `EMBRAOS_RUST_TARGET = $(if $(BR2_aarch64),aarch64-unknown-linux-gnu,x86_64-unknown-linux-gnu)`.
- Each package `.mk` `_SITE` uses `target/$(EMBRAOS_RUST_TARGET)/release`, so the binary
  path follows the architecture the defconfig selects (`embraos_aarch64_defconfig` sets
  `BR2_aarch64=y`; the x86_64 defconfig does not, so it resolves to the x86_64 triple).
- `embra-rust-toolchain.mk` is arch-agnostic (it copies `vendor/rust-toolchain`).
- The kernel filename (`bzImage` x86_64 / `Image` aarch64) is resolved by
  `buildroot/board/embraos/post_image.sh`, which detects the kernel Buildroot produced
  in `BINARIES_DIR` and renders `genimage.cfg.in` → `$(BUILD_DIR)/genimage.cfg`.

Confirm the parameterized form (no hardcoded triple should remain in the package `.mk`):

```bash
grep -rn 'EMBRAOS_RUST_TARGET\|unknown-linux-gnu' buildroot/external.mk buildroot/package/*/*.mk
```

### Troubleshooting — Step 4 (Buildroot, in Docker)

#### `Cannot allocate memory` while Buildroot builds its toolchain (OOM)

**Symptom:** Buildroot dies while building its internal toolchain (GCC, glibc), a
compile or an `ar` stopping on `Cannot allocate memory`.

**Cause:** ENOMEM — too many parallel compilers for the Docker VM's RAM, not a defect.
The script runs `make -j$(nproc)`; OrbStack defaults to a 4 GB VM with all host vCPUs
exposed, so an 8 GB Mac gets `-j8` in 4 GB. A wiped `output/` (a Buildroot version
switch, or an output built for another C library, which the script removes) forces a
full from-scratch GCC + glibc bootstrap (the peak-RAM phase), so a build that previously
succeeded incrementally can run out of memory here.

**Fix:** cap parallelism with `JOBS`, and discard the half-built C library so it
rebuilds cleanly on resume:

```bash
docker run --rm -v embraos-br-aarch64:/br ubuntu:24.04 sh -c 'rm -rf /br/output/build/glibc-*'
JOBS=2 ./scripts/build-image-aarch64.sh --storage-engine rocksdb
```

Completed host packages are stamped and skipped, so the resume is shorter than the first
attempt. The image as a whole no longer fits a 4 GB VM, since WebKit's heaviest compile
alone takes 5 GiB (next entry). `JOBS` defaults to all cores — only set it when the VM
is smaller than the jobs want.

#### `Killed signal terminated program cc1plus` (OOM compiling WebKit)

**Symptom:** deep into WPE WebKit's build, one or more WebCore compiles die at once:

```
[4077/8277] Building CXX object Source/WebCore/CMakeFiles/WebCore.dir/__/__/WebCore/DerivedSources/unified-sources/UnifiedSource-3a52ce78-2.cpp.o
FAILED: [code=1] Source/WebCore/CMakeFiles/WebCore.dir/__/__/WebCore/DerivedSources/unified-sources/UnifiedSource-3a52ce78-2.cpp.o
aarch64-buildroot-linux-gnu-g++.br_real: fatal error: Killed signal terminated program cc1plus
compilation terminated.
ninja: build stopped: subcommand failed.
make: *** [package/pkg-generic.mk:273: /work/buildroot-src/output/build/wpewebkit-2.50.5/.stamp_built] Error 1
```

**Cause:** the VM's OOM killer, not the compiler. A WebCore unified-source bundle
compiles in a 3 GiB process and the heaviest in 5 GiB (measured on the x86_64 build of
the same WebKit; the link takes 1.1 GiB), and the script runs WebKit's ninja at
`JOBS`, every core by default, 16 on a 16-core Mac: more than most VMs hold. Buildroot passes a
cmake package's ninja `-j$(PARALLEL_JOBS)`, which `BR2_JLEVEL=0` sets to `nproc+1`
whatever the top-level `-j` says, and ninja 1.13 ignores make 4.3's pipe-style
jobserver (`Ignoring jobserver: Pipe-based protocol is not supported`), so `JOBS`
reaches this phase only as `BR2_JLEVEL`, which the script passes.

**Fix:** give the VM about 3.5 GiB per job (`orb config set memory_mib 61440 && orb
restart` covers 16 jobs on OrbStack; Docker Desktop: Settings, Resources) or cap the jobs
(`JOBS=4` in a 16 GiB VM), then rerun the same command. The build resumes inside
WebKit: ninja skips the finished objects, and nothing needs a dirclean.

#### `Too many open files` (EMFILE) — Buildroot tree on the bind mount

**Symptom:** the Buildroot pass dies with varying errors that include `Too many open
files` — often mid-kernel-compile, at a different point on each run. Adding
`--ulimit nofile=1048576:1048576` to `docker run` does not help.

**Cause:** host-side, not container-side. When the Buildroot tree lives on the
`-v "$PWD":/work` bind mount, every file it touches goes through the Docker runtime's
macOS-side file provider, which holds a file descriptor per accessed inode in a single
host process capped by macOS's `kern.maxfilesperproc` (~138k by default; measured on
OrbStack — Docker Desktop's VirtioFS has the same per-inode behavior). A cold Buildroot
build touches 300k+ inodes (the kernel source alone is ~87k files), so a single build
exhausts the pool, and the resulting EMFILE propagates into the container through the
file-sharing layer — no in-container `ulimit` can prevent it (the build script already
raises the container-side soft limit automatically; that guards a different, guest-side
failure mode).

**Fix:** build in the named volume — the default flow (the script mounts
`embraos-br-aarch64` at `/work/buildroot-src`) keeps the tree on the Docker VM's native
filesystem, bypassing the file provider entirely. Stopgap if you must build on the bind
mount: raise the host caps and restart the Docker runtime first —
`sudo sysctl kern.maxfiles=1048576 kern.maxfilesperproc=524288` (resets on Mac reboot).

#### `git: command not found`

**Cause:** The Docker container lacks `git`; the build script clones Buildroot.

**Fix:** on a Mac the script installs `git` in the container; on a Linux host,
`apt-get install -y git`.

#### `you should not run configure as root`

**Symptom:** Buildroot host-package `./configure` fails:

```
configure: error: you should not run configure as root
(set FORCE_UNSAFE_CONFIGURE=1 in environment to bypass this check)
```

**Cause:** Docker runs as root; GNU autoconf rejects root.

**Fix:** Prefix with `FORCE_UNSAFE_CONFIGURE=1` (on a Mac the script sets it in the container).

#### `Can't find default configuration "defconfig_defconfig"`

**Cause:** `BR2_LINUX_KERNEL_USE_DEFCONFIG` appends `_defconfig`; `DEFCONFIG="defconfig"`
becomes the invalid `defconfig_defconfig`.

**Fix:** `embraos_aarch64_defconfig` uses `BR2_LINUX_KERNEL_USE_ARCH_DEFAULT_CONFIG=y`
instead — confirm `buildroot/configs/embraos_aarch64_defconfig` has this and not
`USE_DEFCONFIG`.

#### `ERROR: …/target/<triple>/release does not exist`

**Cause:** Buildroot's local-SITE rsync can't find the embraOS binaries for the
selected arch. With the parameterization this is **not** a missing-sed problem —
`EMBRAOS_RUST_TARGET` already resolves the path from `$(BR2_aarch64)`. It means the
cargo build for that arch didn't run or left the dir empty: Step 1 was skipped, the
wrong defconfig was used, or `target/<triple>/release/` has no binaries.
A `--buildroot-only` run with no full build before it stops earlier, at
`ERROR: --buildroot-only needs the release stamp of a full build`; the fix is the same.

**Fix:** Run a full build first (`./scripts/build-image-aarch64.sh
--storage-engine <engine>`), which populates `target/aarch64-unknown-linux-gnu/release/`
in the `embraos-target-aarch64` volume, before a `--buildroot-only` run. Confirm `EMBRAOS_RUST_TARGET` is
present in `buildroot/external.mk` and the defconfig is `embraos_aarch64_defconfig`
(`BR2_aarch64=y`).

#### `ERROR: no kernel image (Image or bzImage) found`

**Symptom:** `post_image.sh` aborts with `ERROR: no kernel image (Image or bzImage)
found in …`.

**Cause:** No kernel in `BINARIES_DIR`. `post_image.sh` auto-detects `Image` (aarch64)
vs `bzImage` (x86_64) for GRUB's configuration; the kernel itself rides inside each
slot's SquashFS, and `genimage.cfg.in` names none. So this means the **kernel build
itself** didn't produce an image — not a config edit you need to make.

**Fix:** Re-run Buildroot and inspect the log for the kernel build failure. No
`genimage.cfg` edit is needed or possible — it is generated from `genimage.cfg.in`.

#### `mkdosfs: not found`

**Symptom:** genimage fails formatting the EFI System Partition:

```
/bin/sh: 1: mkdosfs: not found
ERROR: vfat(esp.vfat): failed to generate esp.vfat
```

**Cause:** `dosfstools` isn't installed in the Docker container, and the tree is one
whose defconfig does not build Buildroot's own `mkdosfs`: both defconfigs of this
tree do (`BR2_PACKAGE_HOST_DOSFSTOOLS=y`), so the failure belongs to a Phase 1 tree.

**Fix:** Ensure `dosfstools` is in the `apt-get install` list (the build's container
installs it).

### Troubleshooting — backup & seeding (loop mounts in Docker)

#### `mount: … failed to setup loop device` / `device is busy` on a later run

**Symptom:** `seed-state-mac.sh` or `embraos-backup-mac.sh` fails to mount a partition,
or reports the image busy, after an earlier run was killed rather than exiting normally.

**Cause:** both wrappers mount with `mount -o loop`, which allocates the loop device with
autoclear — so it detaches on `umount`, and normal *and* failed exits are clean. A
`docker kill`, a Docker Desktop restart, or an OOM-kill is not: the loop device survives
in the Docker VM's kernel still pinning the image file. The container is gone, so nothing
on the Mac shows the leak.

**Fix:** list the VM's loop devices from a throwaway container and detach the specific
one holding your image.

```bash
docker run --rm --privileged ubuntu:24.04 losetup -a
docker run --rm --privileged ubuntu:24.04 losetup -d /dev/loopN   # the one from above
```

Do **not** use `losetup -D`. It detaches *every* loop device in the Docker VM, including
ones other containers are using — the VM's kernel is shared across all of them.

A leak is only ever a nuisance if you notice it. The failure mode worth avoiding is the
silent one: a second offset mount of the same byte range can *succeed*, giving two
independent ext4 mounts of one partition, which corrupts deterministically. That is also
why both wrappers refuse to run while a QEMU has the image open, and why the VM must be
stopped before seeding or restoring.

### Serial console (ttyAMA0) — no action needed

ARM64's `-machine virt` uses the PL011 UART (`/dev/ttyAMA0`), not 8250
(`/dev/ttyS0`); `post_build.sh` renders `console=ttyAMA0` into `grub.cfg`, and
`run-qemu-aarch64.sh`'s direct path passes it as well.

You will see `--device /dev/ttyS0` if you grep the source (`embrad`'s
`supervisor.rs` passes it to embra-console). **It is vestigial and harmless** —
embra-console's `run_tui(_device)` ignores that argument and renders the TUI
to its inherited `stdout`, which embrad wires to the real console (`ttyAMA0` on
aarch64, `ttyS0` on x86_64). The serial TUI (`EMBRA_TUI=1`) therefore attaches
correctly on Apple Silicon with **no code change**.

### End-to-End Validation

The regression checklist for this host. Run it after any canonical-build bump:

1. **Boot — web console (default).** `./scripts/run-qemu-aarch64.sh`. Banner shows
   `UI mode: web console (default)` and `3345→3345 (HTTPS web)`. QEMU launches
   `qemu-system-aarch64 -machine virt -accel hvf -cpu host` with the edk2
   firmware; GRUB's menu shows on this terminal and boots slot A (`Image` from
   the slot's SquashFS, `console=ttyAMA0`) — no kernel panic on the PL011
   console (`EMBRA_BOOT=direct` boots the kernel from the
   host as before, no firmware and no menu).
2. **Config Wizard + Learning Mode** in the browser at the URL embraOS printed at
   boot (`https://localhost:3345/embraOS?token=…`; accept the embraOS-CA cert) — the licence's question, the console passphrase, name, the providers direct, through the gateway or a native model, LLM provider
   + credentials, timezone; full soul-formation conversation; soul sealed.
3. **REST gateway:** from the host, `curl http://localhost:8443/health` → healthy, and nothing else answers there; the brain's status, the version and the LLM provider's probe are the web console's status strip.
4. **Conversation session** — tool dispatch, memory writes to WardSONDB, session
   persistence; `/status` shows WardSONDB connected with populated collections.
5. **Guardian (embra-guardian-v1):** define a dynamic tool and invoke it — exercises
   the in-OS `/opt/rust` toolchain on aarch64 (Step 3.5).
6. **Serial-TUI path:** relaunch with `EMBRA_TUI=1 ./scripts/run-qemu-aarch64.sh`.
   Banner shows `UI mode: serial TUI (EMBRA_TUI=1)`; the TUI attaches on this
   terminal; `https://localhost:3345` does not respond.
7. **Reboot / soul verify:** `Ctrl-A X`, relaunch (web mode) — second-boot soul SHA-256
   verification passes; sessions/memory persisted on the DATA partition.

If all pass, the aarch64 image is functionally equivalent to x86_64.
