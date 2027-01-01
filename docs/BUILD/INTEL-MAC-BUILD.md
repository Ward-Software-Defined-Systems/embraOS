# embraOS — Intel Mac Build Guide

> **Target:** QEMU-bootable x86_64 disk image running natively on Intel Mac via HVF —
> Apple's Hypervisor.framework accelerates the x86_64 guest at near-native speed.
>
> **Host:** macOS on Intel (a Mac with an `x86_64` CPU and a macOS that Homebrew supports).
>
> Which build hosts have built an image is in
> [VALIDATION-STATUS.md](../VALIDATION-STATUS.md). embra-guardian-v1 is an
> **experimental** feature project-wide, not on an Intel Mac alone.
>
> **The build runs in a Linux container.** The image's programs link against
> its own glibc with the toolchain Buildroot builds first, so cargo runs where
> Buildroot runs: on a Mac `scripts/build-image.sh` builds the web console's bundle
> with trunk and hands the rest of the build to Docker's
> `linux/amd64` `ubuntu:24.04` container, with what was asked on its command line. Four named volumes keep what the build
> writes on the Docker VM's own filesystem (the Buildroot tree, cargo's target
> directory, cargo's and rustup's homes): bind-mount Buildroot trees exhaust the
> Docker runtime's macOS-side file-provider fd pool (`Too many open files`). A
> checkout that is a git worktree gets its repository's directory mounted too, at
> its own path, so that the release stamp names its commit.

---

## Quick Start

Builds the x86_64 embraOS image that runs natively on Intel Mac via HVF. The web
console's bundle (Step 0.5) is built on the Mac; the rest of the build runs in a
`linux/amd64` Docker container, which the script starts itself (`scripts/lib/mac-container.sh`).

> **Default UI is the browser console.** `run-qemu.sh` boots the **embra-web**
> console by default, served over HTTPS at
> **https://localhost:3345/embraOS** — open it from the URL embraOS prints at boot,
> which carries the console's access token (`?token=…`; accept the embraOS-CA cert
> on first visit; the token stays the same across boots, and `/web-token rotate` makes a new one).
> Set **`EMBRA_TUI=1`** before `run-qemu.sh` to boot the serial TUI on this
> terminal instead — no image rebuild needed. The serial TUI is functional but is
> preferred for debugging; the web console is the primary interface. The disk
> boots itself: the edk2 firmware Homebrew's qemu ships (`edk2-x86_64-code.fd`),
> then GRUB's menu on the EFI System Partition (`EMBRA_BOOT=uefi`, the default). `EMBRA_BOOT=direct` boots the
> kernel and the initramfs from the host as before, no firmware and no menu.

> **zsh paste gotcha:** macOS's default `zsh` doesn't treat `#` as a comment in
> interactive shells — pasting a multi-line code block from this guide makes
> any `#`-prefixed (or inline `… # comment`) line fail with `command not found`
> or `no matches found`. Run once per session (or add to `~/.zshrc`):
> ```bash
> setopt interactive_comments
> ```

### 1. Prerequisites (Intel Mac, x86_64)

```bash
# Rust via rustup — NOT Homebrew (brew uninstall rust first if present).
# The checkout pins its compiler in rust-toolchain.toml; rustup installs
# that version on the first cargo run inside the repository. On the Mac it
# builds the web console's bundle (Step 0.5); the container has its own.
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source ~/.cargo/env
rustup target add wasm32-unknown-unknown        # embra-web frontend (Step 0.5)
cargo install trunk --locked --version 0.21.14  # Step 0.5 takes this version alone
which -a cargo                                  # only ~/.cargo/bin/cargo: see the note below
```

> **A Homebrew Rust ahead of rustup breaks Step 0.5.** Homebrew installs
> `/usr/local/bin/cargo`, which on an Intel Mac comes before `~/.cargo/bin` on
> PATH. `rustup target add wasm32-unknown-unknown` then reports the target
> `up to date` (it looks at the pinned 1.98.1 toolchain), and Trunk's `cargo`
> fails a moment later with `can't find crate for core` and
> `the wasm32-unknown-unknown target may not be installed` (Homebrew's Rust
> ships only the host's standard library). `which -a cargo` listing `/usr/local/bin/cargo` first is the
> tell; `brew uninstall rust` (or `~/.cargo/bin` first on PATH) is the fix.

```bash
# QEMU (Homebrew)
brew install qemu

# Docker runtime — OrbStack recommended (faster/lighter than Docker Desktop);
# both default to linux/amd64 containers on Intel Mac, no platform flag needed
brew install orbstack
```

### 2. Clone & build the image

Clone embraOS and build. WardSONDB is vendored in-tree at `crates/wardsondb` —
no sibling repo is needed. The canonical build scripts ship committed in-tree.

```bash
# Clone into ~/projects (keeps source + build artifacts across reboots).
mkdir -p ~/projects && cd ~/projects
git clone https://github.com/Ward-Software-Defined-Systems/embraOS.git
cd ~/projects/embraOS

# The web console's bundle on the Mac (Step 0.5), then the build in Docker's
# linux/amd64 ubuntu:24.04 container: Buildroot's toolchain (Step 0.7), the
# Rust programs linked with it (Step 1), the initramfs (Step 3), the in-OS
# Rust toolchain and the embedding model (Steps 3.5, 3.6) and Buildroot (Step
# 4). The images land in output/images.
./scripts/build-image.sh --storage-engine rocksdb     # or: fjall
```

### 3. Boot

```bash
./scripts/run-qemu.sh                  # web console (default) — the URL printed at boot (https://localhost:3345/embraOS?token=…)
EMBRA_TUI=1 ./scripts/run-qemu.sh      # serial TUI on this terminal: functional, preferred for debugging
EMBRA_DB_VERBOSE=1 ./scripts/run-qemu.sh   # opt-in per-request WardSONDB log lines
EMBRA_BOOT=direct ./scripts/run-qemu.sh    # kernel + initramfs from the host: no firmware, no GRUB menu
```

The launcher is the one of [QUICK-START.md](QUICK-START.md), whose run section lists its
other `EMBRA_*` knobs: the log filter, the serial image protocol, the installer medium and
its buses, the DHCP start address, the time server (`EMBRA_NTP`), a USB device of the host
handed to the VM (`EMBRA_USB_HOST`), the VM's memory, processors and processor model
(`EMBRA_MEMORY`, `EMBRA_CPUS`, `EMBRA_CPU`), several VMs beside each other
(`EMBRA_INSTANCE`, `EMBRA_SWARM_NET`), the firmware pair and the display
switches (the note below says what `EMBRA_VNC=1` meets on a Mac).

Press `Ctrl-A X` to exit QEMU. On first boot the Config Wizard runs (the licence's question, the console passphrase, name, the providers reached directly, through the gateway or not at all with a native model (experimental), LLM
provider + credentials, timezone), then Learning Mode forms and seals the soul.
Once the soul is sealed, run `/embeddings backfill` once: the seed knowledge packs
load before the wizard writes a configuration, so their nodes have no vectors until
backfilled (see `docs/BUILD/QUICK-START.md`).

> **Display window and a bridged network.**
> `run-qemu.sh`'s display switch, `EMBRA_VNC=1`, binds a VNC server to
> `127.0.0.1:5900`, the port macOS Screen Sharing holds on a Mac. To see the
> console on a window — the boot log and then the display console, the web console
> with keyboard and mouse — run QEMU by hand with a virtio-gpu device, a USB tablet
> on xHCI for the pointer (the machine's own PS/2 keyboard types) and a Cocoa
> display:
> ```bash
> cp "$(brew --prefix)/share/qemu/edk2-i386-vars.fd" /tmp/embraos-vars.fd
> qemu-system-x86_64 -machine q35 -accel hvf -cpu host -m 4G -smp 4 \
>   -drive if=pflash,format=raw,readonly=on,file="$(brew --prefix)/share/qemu/edk2-x86_64-code.fd" \
>   -drive if=pflash,format=raw,file=/tmp/embraos-vars.fd \
>   -drive file=output/images/embraos.img,format=raw,if=virtio \
>   -smbios "type=11,value=embra.cols=$(tput cols) embra.rows=$(tput lines)" \
>   -vga virtio -display cocoa -serial mon:stdio \
>   -device qemu-xhci -device usb-tablet \
>   -nic user,hostfwd=tcp:127.0.0.1:8443-:8443,hostfwd=tcp::3345-:3345,hostfwd=tcp::3346-:3346,hostfwd=tcp::3347-:3347,hostfwd=tcp::3348-:3348
> ```
> This window shows the boot log and then the display console at 1920x1080, with
> the keyboard, the pointer and a click. `-vga std` in place of `-vga virtio`
> gives the standard VGA device, which the kernel's `bochs` driver takes over.
>
> For a lease from the LAN instead of QEMU's user network, replace the `-nic user,…`
> line with `-nic vmnet-bridged,ifname=en0,model=virtio-net-pci` (`en0`, or the
> interface `route -n get default` names) and run the command under `sudo`:
> Apple's vmnet framework wants an entitlement Homebrew's QEMU lacks. There are no
> port forwards in that mode; the banner's second URL, on the leased address, is the
> one to open, from this Mac or from another machine on the LAN (the certificate
> names that address; the browser warns about the machine's own CA until its
> certificate is imported once, `/api/ca.crt`: QUICK-START.md, The web console's certificate). The same recipe
> for Apple Silicon, with `-device virtio-gpu-pci` and a USB keyboard beside the
> tablet, is in [AARCH64-BUILD.md](AARCH64-BUILD.md).

> **Upgrading from the pre-volume flow? Delete the stale Mac-side
> `buildroot-src/`.** `run-qemu.sh` prefers `buildroot-src/output/images/` over
> `output/images/` (where Step 5 copies the volume build's image + kernel), so
> a leftover `buildroot-src/` from the old bind-mount flow shadows every
> freshly built image with a stale one. Delete it — this also returns ~60 GB:
> ```bash
> rm -rf buildroot-src
> ```
> Fresh clones never have a Mac-side `buildroot-src/` (the tree lives in the
> named volume), so this is one-time migration cleanup only.
> An explicit image outranks both locations: `./scripts/run-qemu.sh /path/to/embraos.img`, or `EMBRAOS_IMAGE=/path/to/embraos.img ./scripts/run-qemu.sh` (argument → `$EMBRAOS_IMAGE` → `buildroot-src/output/images/` → `output/images/`).

> **Storage engine:** `--storage-engine rocksdb` (battle-tested) or `fjall` (pure
> Rust) is required and is baked into the `embrad` binary at build time.
> WardSONDB locks the choice into the DATA partition on first boot via a
> `.engine` marker — switching later requires wiping DATA. `--buildroot-only`
> ignores the flag (Rust is not rebuilt there). Back up before switching.

> **Buildroot version:** `2026.02.3`, held by its commit, and the tree builds on
> that release alone ([QUICK-START.md](QUICK-START.md), Buildroot version). A
> `buildroot-src` checked out at another release is taken to it by the script,
> which wipes `buildroot-src/output/` (one long full rebuild). A `buildroot-src`
> with a changed or an added file stops the build: take the change out
> ([AARCH64-BUILD.md](AARCH64-BUILD.md#error-buildroot-src-differs-from-buildroots-own-tree-nothing-is-built);
> the volume here is `embraos-br-x86_64`).

> **Build memory / parallel jobs (`JOBS`):** the Docker pass runs Buildroot at
> `nproc` jobs per package. Buildroot is RAM-hungry — on a memory-limited host
> (e.g. OrbStack's 4 GB default VM, `nproc`=8 → `-j8`) it OOMs in several
> flavors. The toolchain bootstrap dies with `libc.a Error 1` /
> `ar: … Cannot allocate memory`; regular package compiles fail with bare
> `Cannot allocate memory` while reading small headers (e.g. openssh's
> `sshd-auth.c` on `<sys/wait.h>`); the kernel hits the same on its own
> headers (`<uapi/linux/sem.h>`) or in `fixdep`; WPE WebKit's compile, the
> heaviest phase of the build, dies with `Killed signal terminated program
> cc1plus`: a WebCore unified-source bundle compiles in a 3 GiB process, the
> heaviest in 5 GiB (measured on this build's WebKit 2.50.5, GCC 14.3.0; the
> link takes 1.1 GiB), and the script runs it at `JOBS`, every core by default, so plan about
> 3.5 GiB of VM memory per job (a 4 GB VM no longer completes the image at any
> job count). All have the same fix — give the VM the memory or cap
> parallelism with `JOBS` (passed into the container with `-e`; the script
> hands it to the make-based packages through make's jobserver, to the
> cmake ones, WebKit and LLVM, as `BR2_JLEVEL`, and to cargo as `CARGO_BUILD_JOBS`):
> ```bash
> JOBS=2 ./scripts/build-image.sh --storage-engine rocksdb
> ```
> `JOBS` defaults to all cores (unchanged from canonical) — only set it when
> memory-constrained.

> **File-descriptor exhaustion (`Too many open files`):** bind-mount Buildroot
> builds die with varying errors including EMFILE — the Docker runtime's
> macOS-side file provider holds a file descriptor per accessed inode (one host
> process, capped by `kern.maxfilesperproc` ≈ 138k), and a cold Buildroot tree
> touches 300k+ inodes; no in-container `--ulimit` can prevent it. The named
> volumes the script mounts keep the tree on the Docker VM's native
> filesystem, bypassing the provider entirely. Mechanism + bind-mount stopgap
> detailed in [AARCH64-BUILD.md](AARCH64-BUILD.md)'s Step-4 troubleshooting —
> identical on Intel.

> **In-OS Rust toolchain (Step 3.5):** Downloads a SHA-256-verified
> `rust-1.98.1-x86_64-unknown-linux-gnu` (host triple = the image's own: the
> compiler runs in the guest) + `rust-std-1.98.1-wasm32-unknown-unknown` into
> `vendor/rust-toolchain`, baked into the rootfs at `/opt/rust` for
> embra-guardian-v1. It runs in the container, beside the checkout's
> `vendor/` on the bind mount. First build needs network for this. CUDA's libraries, the firmware and the toolchain are the three largest items in the image: as compressed in the
> SquashFS, of a root filesystem of about 1570 MiB, CUDA's libraries are about 410 MiB, the firmware, the Wi-Fi cards' and NVIDIA's included, about 375 MiB and the toolchain about 235 MiB (the model server with its backends is about 160 MiB, NVIDIA's libraries and modules about 80 MiB, the copy of the built-in drivers' blobs in the boot archive about 40 MiB more, and the display console's stack about 100 MiB).
> The pin moves with its hash lines in `scripts/rust-toolchain.sha256`
> ([QUICK-START.md](QUICK-START.md)); `RUST_TOOLCHAIN_VERSION` alone stops the
> build at the download check. An image with a different
> pin leaves the operator's own Guardian tools unloaded until the operator runs
> `/guardian rebuild --all`; the shipped tools, unless edited, are built again at boot.

> **Embedding model (Step 3.6):** Downloads `BAAI/bge-small-en-v1.5` (~133 MB, SHA-256-verified) into
> `vendor/embedding-model` and bakes it into the rootfs for in-process semantic KG retrieval.
> Runs in the container, like Step 3.5.
> The build fails if the model is missing from the rootfs rather than shipping an image whose
> retrieval silently falls back to keyword-only.

> **Port forwarding:** QEMU forwards 8443 (REST) on the host's loopback only (the gRPC ports, 50000 to 50003, the database's, 8090, and the API of the ledger's database, 8092, bind the machine's loopback and are not forwarded),
> and 3345 (HTTPS — https://localhost:3345/embraOS, behind the console's access token) on every host interface, in both UI modes, with the swarm's three ports beside it (embraOS-Epoch-Swarm, experimental: 3346 for its page, 3347 for the links between the machines of an epoch, 3348 for the ledger's database);
> other machines on the host's network reach the web console, only with the URL embraOS printed at boot, and those three ports, and nothing else. apid's REST port answers `/health`
> to any caller, and nothing else (the version and the brain's status, the LLM provider's
> probe among it, are on the web console's status strip). Test:
> ```bash
> curl http://localhost:8443/health
> ```

> **Backup & restore:** macOS can't loop-mount the image natively, so
> `embraos-backup-mac.sh` runs the Linux backup script inside a privileged
> Docker container (arch-agnostic — same script works for x86_64 and aarch64
> images). Stop the VM first (`/reboot halt` in a session).
> ```bash
> ./scripts/embraos-backup-mac.sh backup --label pre-rebuild
> ./scripts/embraos-backup-mac.sh restore            # latest; restore <name> for a specific one (asks y/N, then replaces STATE + DATA)
> ./scripts/embraos-backup-mac.sh list
> ./scripts/embraos-backup-mac.sh verify
> ./scripts/embraos-backup-mac.sh --image ~/images/embraos.img verify   # a specific image
> ```
> Backups live in `~/embraOS_BACKUPS/` (override `EMBRAOS_BACKUP_DIR`) and are
> interchangeable with Ubuntu and Apple-Silicon backups. `--image <path>` (or
> `EMBRAOS_IMAGE`) targets an image outside the project — the wrapper bind-mounts
> the file into the container.

> **Pre-seeding STATE/DATA:** same constraint, same shape — `seed-state-mac.sh`
> runs `seed-state.sh` inside a privileged Docker container (also arch-agnostic).
> Host paths are translated to container paths automatically; the mapping is
> printed before the container starts. Seed **after** the build — a Buildroot
> pass regenerates empty STATE/DATA and discards an earlier seed.
> ```bash
> ./scripts/seed-state-mac.sh --ca-dir /path/to/dir-with-rootCA.pem
> ./scripts/seed-state-mac.sh --dry-run --seed-dir ~/my-packs   # print only
> ```
> Unlike the backup wrapper this installs no apt packages, so it works offline.
> If either wrapper is ever killed mid-run (`docker kill`, Docker restart, OOM) a loop
> device can survive in the Docker VM pinning the image — see "Troubleshooting — backup
> & seeding" in [AARCH64-BUILD.md](AARCH64-BUILD.md) for the detach recipe.

---

## End-to-End Validation

Run this sequence on the Intel Mac after the first successful build; re-run as
the regression checklist after any canonical-build bump.

1. **Boot — web console (default).** `./scripts/run-qemu.sh`. Banner shows
   `Acceleration: HVF (macOS)`, `UI mode: web console (default)`, and
   `3345→3345 (HTTPS web)`; GRUB's menu shows on this terminal and boots slot A
   (the UEFI path; `EMBRA_BOOT=direct` is
   the older path). No kernel panic on `ttyS0`.
2. **Config Wizard + Learning Mode** in the browser at the URL embraOS printed at
   boot (`https://localhost:3345/embraOS?token=…`; accept the embraOS-CA cert) — the licence's question, the console passphrase, name, the providers direct, through the gateway or a native model, LLM
   provider + credentials, timezone; full soul-formation conversation; soul
   sealed.
3. **REST gateway:** from the host, `curl http://localhost:8443/health` →
   healthy, and nothing else answers there; the brain's status, the version and
   the LLM provider's probe are the web console's status strip.
4. **Conversation session** — tool dispatch, memory writes to WardSONDB, session
   persistence; `/status` shows WardSONDB connected with populated collections.
5. **Guardian (embra-guardian-v1):** define a small dynamic tool via `/guardian-define`
   and invoke it — exercises the in-OS `/opt/rust` toolchain on the x86_64
   guest (Step 3.5 baked correctly).
6. **Serial-TUI path:** relaunch with `EMBRA_TUI=1 ./scripts/run-qemu.sh`.
   Banner shows `UI mode: serial TUI (EMBRA_TUI=1)`; the TUI attaches on this
   terminal; `https://localhost:3345` does not respond.
7. **Reboot / soul verify:** `Ctrl-A X`, relaunch (web mode) — second-boot soul
   SHA-256 verification passes; sessions/memory persisted on the DATA partition.

If all pass, the Intel Mac image is functionally equivalent to the canonical
Ubuntu build.
