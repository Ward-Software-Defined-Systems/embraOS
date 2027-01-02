#!/usr/bin/env python3
"""Draw assets/system-architecture.svg and .png: the Phase 2 system, from the platforms and the firmware up to the consoles.

The figure is plain SVG written by this script and rasterized at 2x with resvg
(cargo install resvg), so it renders on a build host without a browser. Run
from the repository root:

    python3 assets/system-architecture.py

Every port, path, flag and figure in the drawing is the one the code binds or
the scripts pass (docs/SYSTEM-DESIGN.md has the tables); the start order is
embrad's register_services. Fonts: DejaVu Sans / DejaVu Sans Mono, the banner's.
"""
import os
import subprocess

OUT = os.path.dirname(os.path.abspath(__file__))
W, H = 1200, 1574
SCALE = 2

# ---------------------------------------------------------------- palette --
BG = "#0a0a0f"
BAND_FILL, BAND_EDGE = "rgba(255,255,255,0.025)", "rgba(255,255,255,0.07)"
BOX = "#14131a"
TEXT, DETAIL, DIM = "#e6e4df", "#aaa8b3", "#6a6a7a"
ARROW = "#8d8a96"
UI, WEB, APID, BRAIN, GUARD = "#ff8c28", "#f59e0b", "#d4a056", "#ef4444", "#c2410c"
DB, TRUST, QNM, SLAB, KERNEL, QEMU = "#b8860b", "#a06432", "#d97736", "#9a7a5a", "#6a6a7a", "#5a5a6a"
SANS = "DejaVu Sans, sans-serif"
MONO = "DejaVu Sans Mono, monospace"

parts = []
def emit(s): parts.append(s)

def esc(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")

def text(x, y, s, size=10.2, fill=DETAIL, weight="normal", anchor="start", family=SANS, spacing=None, opacity=1.0):
    ls = f' letter-spacing="{spacing}"' if spacing else ""
    op = f' opacity="{opacity}"' if opacity != 1.0 else ""
    emit(f'<text x="{x}" y="{y}" font-family="{family}" font-size="{size}" font-weight="{weight}" fill="{fill}" text-anchor="{anchor}"{ls}{op}>{esc(s)}</text>')

def rect(x, y, w, h, fill, stroke, rx=8, sw=1.2, dash=None, opacity=1.0):
    d = f' stroke-dasharray="{dash}"' if dash else ""
    op = f' opacity="{opacity}"' if opacity != 1.0 else ""
    emit(f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{rx}" fill="{fill}" stroke="{stroke}" stroke-width="{sw}"{d}{op}/>')

def band(x, y, w, h, label):
    rect(x, y, w, h, BAND_FILL, BAND_EDGE, rx=12, sw=1)
    text(x + 14, y + 17, label.upper(), size=9.2, fill=DIM, spacing=1.6)

def badge(x, y, n, color):
    emit(f'<circle cx="{x}" cy="{y}" r="7.5" fill="{BG}" stroke="{color}" stroke-width="1.2"/>')
    text(x, y + 3.4, str(n), size=9, fill=color, weight="bold", anchor="middle")

def box(x, y, w, h, title, lines, color, order=None, port=None, dash=None, mono_title=False, size=10.2, lead=12.2):
    rect(x, y, w, h, BOX, color, dash=dash)
    tx = x + 12
    if order is not None:
        badge(x + 14, y + 15, order, color)
        tx = x + 28
    text(tx, y + 19, title, size=12.5, fill=TEXT, weight="bold")
    if port:
        text(x + w - 12, y + 19, port, size=10.4, fill=color, anchor="end", family=MONO)
    for i, line in enumerate(lines):
        text(x + 12, y + 35 + i * lead, line, size=size)

def arrow(points, label=None, label_at=None, dash=None, anchor="start", label_dy=-4, label2=None):
    """points: list of (x, y); the head sits on the last point. label_at: (x, y) of the text."""
    d = f' stroke-dasharray="{dash}"' if dash else ""
    pts = " ".join(f"{x},{y}" for x, y in points)
    emit(f'<polyline points="{pts}" fill="none" stroke="{ARROW}" stroke-width="1.3" marker-end="url(#head)"{d}/>')
    if label and label_at:
        lx, ly = label_at
        text(lx, ly + label_dy, label, size=9.6, fill="#bdbac4", anchor=anchor)
        if label2:
            text(lx, ly + label_dy + 11.5, label2, size=9.6, fill="#bdbac4", anchor=anchor)

# ------------------------------------------------------------------ canvas --
emit(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="{W}" height="{H}" role="img" aria-label="embraOS system architecture: the platforms it runs on, the UEFI firmware and GRUB with the two OS slots, the Linux kernel and embra-init, embrad as PID 1, the supervised services, the swarm service and its ledger database, the embra-qnmd world-state co-processor, and the web, display and serial consoles">')
emit('<defs>'
     '<radialGradient id="glow" cx="50%" cy="0%" r="70%"><stop offset="0" stop-color="#2a1a10" stop-opacity="0.9"/><stop offset="1" stop-color="#0a0a0f" stop-opacity="0"/></radialGradient>'
     f'<marker id="head" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" orient="auto-start-reverse"><path d="M 0 0 L 10 5 L 0 10 z" fill="{ARROW}"/></marker>'
     '</defs>')
emit(f'<rect width="{W}" height="{H}" fill="{BG}"/>')
emit(f'<rect width="{W}" height="{H}" fill="url(#glow)"/>')

# ------------------------------------------------------------------- title --
text(40, 32, "embraOS — system architecture", size=15, fill="#d4a056", weight="bold", spacing=0.5)
text(356, 32, "Phase 2 · one Buildroot tree builds x86_64 and aarch64", size=10.5, fill=DIM)
# legend
lx = 714
emit(f'<line x1="{lx}" y1="28" x2="{lx+26}" y2="28" stroke="{ARROW}" stroke-width="1.3" marker-end="url(#head)"/>')
text(lx + 32, 32, "gRPC · REST · PTY inside the OS", size=9.4, fill=DIM)
lx2 = 916
emit(f'<line x1="{lx2}" y1="28" x2="{lx2+26}" y2="28" stroke="{ARROW}" stroke-width="1.3" stroke-dasharray="2 3" marker-end="url(#head)"/>')
text(lx2 + 32, 32, "outbound HTTPS · WSS", size=9.4, fill=DIM)
badge(1090, 28, 5, DIM)
text(1104, 32, "start order", size=9.4, fill=DIM)

# ------------------------------------------------------------------ UI band --
band(40, 50, 1120, 100, "UIs · a browser, the machine's own display, the serial line")
box(60, 78, 190, 64, "Web console · desktop", ["xterm.js over /ws/terminal", "sidebar, activity strip, Tools tab", "Leptos/WASM app at /embraOS"], UI, size=9.8)
box(260, 78, 180, 64, "Web console · mobile", ["chat mode over /ws/chat", "a viewport of 768 px or less", "same URL, token, passphrase"], UI, size=9.8)
box(450, 78, 226, 64, "Display console", ["the web console on the machine's own", "display, keyboard and mouse · cog on", "WPE WebKit · ⑥ udevd  ⑦ embra-kiosk"], UI, size=9.8)
box(686, 78, 186, 64, "Serial TUI", ["embra.tui=1 · no image rebuild", "the serial line of a VM or a board", "embra-web is not started"], UI, size=9.8)
text(884, 86, "Any machine with the console's URL:", size=9.8, fill=DETAIL)
text(884, 99, "https://<host>:3345/embraOS?token=…", size=9.6, fill=WEB, family=MONO)
text(884, 112, "a 32-hex token kept on STATE: the same URL at", size=9.8, fill=DETAIL)
text(884, 125, "every boot, until /web-token rotate makes a new one", size=9.8, fill=DETAIL)
text(884, 138, "the first visit sets a cookie · 401 without either", size=9.8, fill=DETAIL)

# ------------------------------------------------------------ services band --
# The services band: its bottom is where the slabs begin to stack.
SERVICES_Y, SERVICES_H = 172, 806
band(40, SERVICES_Y, 1120, SERVICES_H, "Services · one glibc binary each · supervised by embrad")
# row A
box(60, 200, 420, 72, "embra-web", [
    "web console server · TLS certificate minted by trustd at every start",
    "/ws/terminal PTY bridge · /ws/chat · /ws/activity · /ws/tools · /ws/swarm · /api/*",
    "serves embra-web-ui at /embraOS · token + passphrase · embra-qnmd pill",
], WEB, order=5, port="HTTPS :3345 · :3346")
box(520, 200, 340, 72, "embra-console", [
    "conversational TUI (ratatui over crossterm)",
    "the PTY child of embra-web, or service ⑤ in its place",
    "on the serial line · reaches the brain through apid only",
], WEB)
# row B
box(200, 308, 520, 56, "embra-apid", [
    "gateway: the consoles' brain RPCs proxied, for them alone · REST /health alone",
    "streams WatchActivity (names and numbers) and WatchToolCalls (content, 64 KiB per side)",
], APID, order=3, port="gRPC TLS :50000 · REST :8443")
# the model server of the native models: no service of the supervisor's, kept
# by embrad's loop while a model is kept loaded; the brain is its one client
box(60, 294, 128, 90, "llama-server", [
    "native models",
    "(experimental) · one",
    "model, one request",
    "at a time · kept by",
    "embrad, no service",
], SLAB, dash="5 3", size=9.4, lead=11.0)
# row C
box(60, 400, 680, 136, "embra-brain", [
    "headless AI runtime: providers (Anthropic, Gemini, OpenAI,",
    "Ollama, LM Studio, native) · 127 tools · sessions · Learning Mode",
    "knowledge graph + in-OS embeddings (tract · bge-small)",
    "proactive: reminders, cron · images in and out, documents in",
    "tools write under /embra/workspace only · read everything",
    "but the operator's secrets · a stored secret never leaves",
    "SSH to private only · prompt and manifest fixed between turns",
    "QNM service (:50004, while switched on): told of turns, memories and tool calls · scores calls · four parts, each off until switched on",
], BRAIN, order=4, port="gRPC TLS :50002", size=9.9, lead=12.4)
box(420, 428, 308, 84, "embra-guardian · in-process", [
    "syn validator · wasmtime sandbox, a fresh instance per call",
    "broker: http_get, http_request, web_search, websocket —",
    "egress policy and secrets host-side · replicant check +",
    "operator approval · built by the in-OS Rust toolchain",
], GUARD, size=9.6, lead=11.5)
box(880, 421, 280, 195, "Outside the OS", [
    "reached through any card, wired or Wi-Fi:",
    "AI providers · Anthropic, Gemini, OpenAI,",
    "Ollama, LM Studio (local or remote)",
    "WSDS Local AI Gateway, when on: every request",
    "to a provider through it (/local-ai-gateway)",
    "Brave Search (web_search) · Higgsfield (images)",
    "GitHub · GitLab (gh_*, gl_*, git)",
    "SSH hosts (ssh_*) on private addresses only",
    "GitHub Releases · the signed OS update",
    "Hugging Face · a native model's files",
    "a time server · SNTP, asked by embrad",
    "Guardian egress: https and wss only,",
    "address classes, egress allow <host>",
    "the swarm: other instances on the network",
], DIM, dash="3 3", size=9.8, lead=11.6)
# row D
box(60, 572, 320, 98, "wardsondb", [
    "JSON document database · a vendored fork",
    "engine fjall | rocksdb, fixed in DATA at first boot",
    "soul · memory · knowledge graph · sessions ·",
    "schedules · Guardian tool definitions",
], DB, order=2, port="HTTPS :8090")
box(450, 572, 290, 98, "embra-trustd", [
    "soul SHA-256 verification against",
    "/embra/state/soul.sha256 · a mismatch halts",
    "PKI: root CA 10 y · web console, links 1 y;",
    "a service's own name, the ledger's two too,",
    "1970 to 9999, minted for the token's holder",
], TRUST, order=1, port="gRPC TLS :50001")
# right column
box(880, 200, 280, 209, "Also in the workspace", [
    "embra-web-ui · Leptos/WASM, built with Trunk,",
    "embedded in embra-web, runs in the browser",
    "embra-common · proto/ codegen · the services' TLS",
    "embra-tools-core · embra-tool-macro (the registry)",
    "embra-qnm · embraOS-QNM's mathematics (no I/O)",
    "embra-qnmd · the QNM service (:50004)",
    "embra-swarm · the swarm's protocol (experimental)",
    "embra-init · the initramfs /init (below)",
    "embra-boot · the boot contract: the kernel line,",
    "partitions by GPT name, grubenv, the release stamp,",
    "the boot status, the network's and clock's records,",
    "the web token, the console login, disk encryption,",
    "native models, the PDF readers' paths, the licence,",
    "the seal, the GPUs, the swarm's and mDNS's contracts",
    "embra-update · backups, restores, signed releases,",
    "the installer, disk encryption, DATA's growth, models",
    "wardsondb · vendored fork, over HTTPS with a key",
], KERNEL, size=9.6, lead=10.2)
box(880, 628, 280, 168, "Writable mounts on the disk", [
    "the root filesystem is a slot's read-only SquashFS",
    "/embra/state ← STATE: soul.sha256, keys (0600),",
    "pki/ (the CA and its key), CA drop-ins, timezone,",
    "imported-intelligence/, update-source, network/,",
    "native-model/, swarm/, qnm/ (the switches),",
    "web-console/, console-login/ (the passphrase's",
    "hash), theme, font, last-known-time,",
    "license-acceptance",
    "/embra/data ← DATA: WardSONDB, backups, models,",
    "native-model-cache/ (a GPU's shaders), swarm/,",
    "ledger/, qnm/ (what the QNM service learned)",
    "/embra/workspace: the one place the tools write",
], SLAB, size=9.6, lead=11.2)

# ------------------------------------------------------------------ arrows --
# UIs → embra-web / embra-console
arrow([(150, 142), (150, 199)], "HTTPS + WS :3345 · the access token", (158, 160), label2="then the console passphrase")
arrow([(350, 142), (350, 199)], "over the NIC", (358, 172))
arrow([(466, 142), (466, 199)], "on 127.0.0.1 · the token in COG_URL", (474, 172))
arrow([(780, 142), (780, 199)], "ttyS0 | ttyAMA0", (788, 172))
# web ↔ console over the PTY
arrow([(480, 236), (519, 236)], "PTY", (500, 230), anchor="middle")
# web / console → apid
arrow([(300, 272), (300, 307)], "gRPC TLS :50000 · chat, sessions, stop, media, files, status, feeds, /swarm", (312, 293))
arrow([(690, 272), (690, 307)], "gRPC TLS :50000 · Converse", (702, 293))
# apid → brain
arrow([(300, 364), (300, 399)], "gRPC TLS :50002 · the consoles' brain RPCs", (312, 385))
# brain → the model server, on its socket
arrow([(124, 399), (124, 385)], "HTTP, socket", (132, 396), label_dy=0)
# apid → trustd, routed right of the brain
arrow([(720, 336), (800, 336), (800, 621), (741, 621)], "gRPC TLS :50001", (794, 560), anchor="end", label_dy=0)
# brain → wardsondb
arrow([(230, 536), (230, 571)], "HTTPS :8090 · soul, memory, knowledge graph, sessions, schedules, tool definitions", (242, 557))
# trustd → wardsondb
arrow([(450, 648), (381, 648)], "HTTPS :8090", (415, 642), anchor="middle")
text(415, 661, "reads the soul", size=9.0, fill="#bdbac4", anchor="middle")
# web → trustd (certificate), along the left margin and under wardsondb
arrow([(60, 250), (48, 250), (48, 687), (560, 687), (560, 671)], "GenerateCertificate :50001 at every start, again for a new name, address or clock, and near its end", (304, 683), anchor="middle", label_dy=-4)
# brain → outside
arrow([(740, 455), (879, 455)], "HTTPS · WSS out", (810, 450), anchor="middle", dash="2 3")
text(810, 467, "providers · tools · Guardian", size=9.0, fill="#bdbac4", anchor="middle")

# the swarm service: no service of the supervisor's, kept by embrad while the
# swarm or mDNS is on (experimental); its callers are written in, not drawn
box(60, 706, 580, 64, "embra-swarmd", [
    "embraOS-Epoch-Swarm and mDNS (experimental) · kept by embrad while either is on",
    "bus UDP :3346 (239.255.33.46 · ff12::8000:3346) · links TLS :3347 · mDNS UDP :5353",
    "its store on DATA · its own user · asked by brain and swarm feed · Collective deltas to :50004",
], SLAB, port="gRPC TLS :50003", dash="5 3", size=9.4, lead=11.0)
# the ledger's database: a second wardsondb, no service of the supervisor's
# either, kept by embrad while the swarm is on (not for mDNS alone); the swarm
# service is its one client, and the members' databases read each other's
box(60, 806, 580, 64, "wardsondb-ledger", [
    "the epoch's ledger (experimental) · a second wardsondb, kept by embrad while the swarm is on",
    "on loopback, for embra-swarmd and embrad's check · replication TLS :3348 between the members' databases",
    "/embra/data/ledger · the swarm service's user · a key and two certificates from embrad at each start",
], DB, port="HTTPS :8092 · TLS :3348", dash="5 3", size=9.4, lead=11.0)
arrow([(350, 770), (350, 805)], "HTTPS :8092 · the records, freeze, seal, the peers", (362, 791))
# the QNM service: kept by embrad while the operator's switch is on and a soul is
# sealed, on loopback TLS :50004 (experimental); its callers are written in, not drawn
box(60, 890, 580, 76, "embra-qnmd", [
    "the QNM service of embraOS-QNM (experimental) · kept by embrad while /qnm is on and a soul is sealed · its own user",
    "an arena over the sealed soul's graph · a world graph of what it is told (cognitive and collective strata)",
    "a learner at idle priority on the calls it scored · /embra/data/qnm/<soul> (models, transitions, the arena)",
    "handed the sealed soul by trustd (:50001) · told by the brain and the swarm service · embrad asks its health",
], QNM, port="gRPC TLS :50004", dash="5 3", size=9.4, lead=11.0)

# ------------------------------------------------------------------ slabs --
def slab(y, h, title, color, lines, order_note=None):
    rect(60, y, 1100, h, BOX, color, rx=8)
    text(72, y + 19, title, size=12.5, fill=TEXT, weight="bold")
    for i, line in enumerate(lines):
        text(72, y + 35 + i * 12.6, line, size=10, fill=DETAIL)

# The four slabs stack with a 24 px gap for the connector's label; a slab is
# 35 px to its first line and 12.6 px a line after it.
Y_EMBRAD, H_EMBRAD = SERVICES_Y + SERVICES_H + 28, 185
Y_KERNEL, H_KERNEL = Y_EMBRAD + H_EMBRAD + 24, 95
Y_GRUB, H_GRUB = Y_KERNEL + H_KERNEL + 24, 82
Y_HOST, H_HOST = Y_GRUB + H_GRUB + 24, 97
assert Y_HOST + H_HOST + 37 == H, "the canvas ends 37 px under the last slab"

slab(Y_EMBRAD, H_EMBRAD, "embrad · PID 1 · init and service supervisor", SLAB, [
    "starts the services in order ① → ⑤, then ⑥ ⑦ where a card has a display connector (a boot goes on without them) · soul gate: VerifySoul through trustd — a mismatch halts, no soul and no hash is a first run",
    "any exit is restarted, 1 s · 2ⁿ up to 30 s, ten times in a burst at most · 5 s reconciliation loop · bind-mounts /embra/workspace · makes the web token once, keeps it on STATE and prints the URL on both consoles",
    "before the services: their ports given to no client · CA certificates merged · DATA grown to the end of its disk · a trial boot (embra.trial=1) snapshots STATE and DATA and is confirmed once every service is healthy",
    "embra.mode=update|backup|restore|install|encrypt|passphrase runs embra-update on both consoles in place of the services: an update, a snapshot, a restore, the installer, the disk's encryption, its passphrase",
    "the network: a udhcpc for every card on DHCP, started and stopped as the cards come and go, the wired cards first · Wi-Fi: the card's driver loaded as a module, a wpa_supplicant with the stored networks",
    "/network: a card's own address, the machine's name, the time servers, the Wi-Fi networks and mDNS, kept on STATE · the clock: never before the image's build time, set by SNTP at boot, checked every hour",
    "GPUs: embrad loads a card's module (xe, vmwgfx, NVIDIA's, amdgpu on aarch64; embra.gpu=0: none) · the display console on the card's GL, a VM's too, or in software · a native model on a GPU or the processor",
    "native models (experimental): one llama-server on a socket of root's while a model is kept loaded, for one model's checked files · never awaited, started again when it ends, the first the kernel ends for memory",
    "the swarm service (experimental) under its own user, kept while the swarm or mDNS is on · while the swarm is on, the ledger's database too: a second wardsondb, started before it as the same user",
    "the QNM service (experimental): embra-qnmd (:50004) while /qnm is on and a soul is sealed · its health asked at each look · started without its model when the arena's invariants drift",
    "before any service: a token for each, made at every boot · the database's and the backups' directories root's alone · the ledger's database ended if it answers a request without its key",
    "a stop — SIGTERM (/reboot now) or SIGINT (Ctrl+Alt+Del while no display console draws) restarts, SIGUSR2 (/reboot halt) powers off: services stopped in reverse order, the rest ended, the disk unmounted",
])
slab(Y_KERNEL, H_KERNEL, "Linux kernel 6.18 LTS · Buildroot 2026.02.3 · initramfs /init = embra-init", KERNEL, [
    "drivers built in: virtio, AHCI, NVMe, pvscsi, vmxnet3, Hyper-V, wired NICs, SAS, RAID, USB · modules: Wi-Fi, some GPUs' · every linux-firmware family on the rootfs · probe-time firmware and CPU microcode as initrds",
    "SquashFS (xz) · ext4 · the display through the kernel's own driver, the hypervisor's, or the firmware's framebuffer (simpledrm): the boot log, then the display console, on the GPU or in software",
    "on the kernel line: console=tty0 console=ttyS0 | ttyAMA0 · embra.slot=a|b",
    "embra-init (sync, no tokio): mounts proc, sys, dev → / from the slot's partition by GPT name (rootfs_a | rootfs_b), read-only → /embra/state from state → /embra/data from data → chroot → exec /sbin/embrad",
    "an encrypted STATE and DATA (LUKS2 over dm-crypt): the disk passphrase is asked at the boot console, its display and keyboard or its serial line, and the slot's own cryptsetup opens both before the mounts",
])
slab(Y_GRUB, H_GRUB, "UEFI firmware · GRUB 2.12 on the EFI System Partition · the A/B state in grubenv", KERNEL, [
    "UEFI, Secure Boot off (OVMF, AAVMF, a hypervisor's, a board's) → EFI/BOOT/BOOT{X64,AA64}.EFI · the menu: slot A, slot B, Diagnostics, Update, Backup and restore, Disk encryption, Reboot, Halt, Firmware setup",
    "grubenv: slot_active · slot_try · tries_left 3-2-1-0 · staging · a status per slot — a staged slot boots with embra.trial=1 while tries last, failed at zero; embrad confirms, embra-update stages or rolls back",
    "the slot's kernel and initrds (microcode, firmware, initramfs) loaded from its SquashFS (squash4 + xzio) · a QEMU launcher's EMBRA_* knobs arrive as one SMBIOS type 11 string the menu appends to the kernel line",
    "the installer ISO: a GRUB of its own (El Torito for a DVD, a GPT for a USB stick) boots the same kernel with embra.mode=install; embra-update install writes the five partitions, DATA to the end of the disk",
])
slab(Y_HOST, H_HOST, "Where it runs · one disk, converted or installed", QEMU, [
    "QEMU (run-qemu.sh, run-qemu-aarch64.sh): kvm | hvf · -m 4G · the firmware on pflash (EMBRA_BOOT=uefi, default) | -kernel + -initrd (direct) · -serial mon:stdio · EMBRA_VNC=1 gives the VM a display",
    "-nic user: hostfwd 3345, 3346, 3347, 3348 → every host interface, 8443 → the host's loopback · QEMU's DHCP leases 10.0.2.15 · every other port listens on loopback alone",
    "a bridged or a real NIC answers on 3345, 3346 and 8443; on 3347, 3348 and UDP 3346 while the swarm is on, UDP 5353 while mDNS is on · EMBRA_INSTANCE=n moves every forward up by 100 × n",
    "hypervisors: vmware/embraos.ova and .vmdk (ESXi, Fusion) · hyper-v/embraos.vhdx (generation 2) · parallels/embraos.vmx with its VMDK · any of them, and bare metal: embraos.iso as a DVD or a USB stick",
    "embraos.img · GPT aligned to 1 MiB: esp vfat 64 MiB (GRUB, grub.cfg, grubenv) · rootfs_a | rootfs_b 4 GiB each, an xz SquashFS · state ext4 256 MiB · data ext4 4 GiB, grown at boot · both LUKS2 when encrypted",
])
# embrad → trustd (the soul gate)
arrow([(660, Y_EMBRAD), (660, 671)], "VerifySoul at boot", (668, 702), label_dy=0)
# slab connectors on the right
arrow([(1120, Y_EMBRAD), (1120, SERVICES_Y + SERVICES_H + 1)], "starts ① → ⑦ · restarts any exit", (1108, Y_EMBRAD - 9), anchor="end", label_dy=0)
arrow([(1120, Y_KERNEL), (1120, Y_EMBRAD + H_EMBRAD + 1)], "exec /sbin/embrad after chroot", (1108, Y_KERNEL - 7), anchor="end", label_dy=0)
arrow([(1120, Y_GRUB), (1120, Y_KERNEL + H_KERNEL + 1)], "linux + three initrds from the slot's SquashFS", (1108, Y_GRUB - 7), anchor="end", label_dy=0)
arrow([(1120, Y_HOST), (1120, Y_GRUB + H_GRUB + 1)], "the firmware · the disk", (1108, Y_HOST - 7), anchor="end", label_dy=0)

# ------------------------------------------------------------------ footer --
text(60, H - 12, "Every port, path and flag is the one the code binds or the scripts pass · detail: docs/SYSTEM-DESIGN.md", size=9.4, fill=DIM)
text(1160, H - 12, "2027-01", size=9.4, fill=DIM, anchor="end")
emit('</svg>')

svg_path = os.path.join(OUT, "system-architecture.svg")
png_path = os.path.join(OUT, "system-architecture.png")
with open(svg_path, "w", encoding="utf-8") as f:
    f.write("\n".join(parts) + "\n")
subprocess.run(["resvg", "--zoom", str(SCALE), svg_path, png_path], check=True)
print(f"wrote {svg_path} and {png_path} ({W*SCALE}x{H*SCALE})")
