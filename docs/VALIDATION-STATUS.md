# Platform compatibility

Which hypervisors, processors and devices embraOS runs on, for each architecture, and which of them it has been run on. The rest of the manual describes what the OS does, and the [change log](CHANGE-LOG.md) records what changed and when.

**As of:** 2026-12-31.

A cell has one of three states:

| State | What it means |
|---|---|
| **Validated** | embraOS has been run on such hardware, on that hypervisor or on that host. |
| **In the image**, **Built**, **Scripted** | The driver is in the image, the file is built or the path is scripted, and nothing of that kind has run it yet. |
| — | Not there. |

A driver in the image is built into the kernel unless its row says module. The modules embrad loads are the wireless drivers and three GPU drivers on both architectures (`xe`, `vmwgfx` and NVIDIA's), and `amdgpu` on aarch64; it loads one for the device that needs it. These, with what they depend on, are the image's only modules. On aarch64 the wireless drivers of the base configuration are among them, and its other modules are left out.

## Requirements

| | x86_64 | aarch64 |
|---|---|---|
| Firmware | UEFI, 64-bit, with Secure Boot off | UEFI, with Secure Boot off |
| Processor | Any 64-bit x86 processor. None of the OS's programs needs AVX | An ARMv8-A processor |
| Logical processors | Up to 8192 | Up to 512 |
| Memory | 4 GiB. A native model needs more: [Native models](#native-models) | 4 GiB |
| Disk | 12,610 MiB or more. DATA takes what the disk has beyond that. A native model's files need more: [NATIVE-MODELS.md](OPERATIONS/NATIVE-MODELS.md) | 12,610 MiB or more |
| Network | One wired or Wi-Fi card, with DHCP or an address of your own | The same |
| Display and keyboard | Not needed: the web console is the interface. A display shows the same console | The same |

4 GiB is what the hypervisor images and the launchers assign. Less has not been run.

## Hypervisors and images

`embraos.iso` installs onto a virtual disk on each of them. The image column is the file that starts without an install.

| Hypervisor | Architecture | Image | The image | The installer |
|---|---|---|---|---|
| QEMU with KVM, on Linux | x86_64 | `embraos.img` | Validated | Validated |
| QEMU with KVM, on an aarch64 Linux host | aarch64 | `embraos.img` | Scripted | Scripted |
| QEMU with HVF, on an Intel Mac | x86_64 | `embraos.img` | Validated | Built |
| QEMU with HVF, on Apple Silicon | aarch64 | `embraos.img` | Validated | Validated |
| VMware ESXi 8 | x86_64 | `vmware/embraos.ova` | Validated | Validated |
| VMware Workstation and Fusion, on Intel | x86_64 | `vmware/embraos.vmdk` | Built | Built |
| VMware Fusion, on Apple Silicon | aarch64 | `vmware/embraos.ova`, `vmware/embraos.vmdk` | Built | Validated |
| Microsoft Hyper-V, generation 2 | x86_64 | `hyper-v/embraos.vhdx` | Validated | Validated |
| Microsoft Hyper-V, on Arm | aarch64 | `hyper-v/embraos.vhdx` | Built | Built |
| Parallels Desktop, on an Intel Mac | x86_64 | `parallels/embraos.vmx` with its disk | Validated | Validated |
| Parallels Desktop, on Apple Silicon | aarch64 | `parallels/embraos.vmx` with its disk | Built | Validated |
| Oracle VirtualBox | x86_64 | `vmware/embraos.vmdk` | Built | Built |
| Oracle VirtualBox, on Arm | aarch64 | `vmware/embraos.vmdk` | Built | Built |

[QUICK-START.md](BUILD/QUICK-START.md) says how each image is started.

## Processors

| Processors | Architecture | State | Validated with |
|---|---|---|---|
| Intel | x86_64 | Validated | Celeron J4105 and N5105, Core i7-5500U, Xeon E3-1230 v5, Core i9-13900H with its performance and efficiency cores, Xeon Gold 6148 and 5218 in two sockets |
| AMD | x86_64 | Validated | Ryzen 5 5560U and Ryzen AI Max+ 395 |
| A processor without AVX | x86_64 | Validated | QEMU's own processor models |
| Arm Cortex-A | aarch64 | Validated | Cortex-A76 |
| Apple Silicon, under a hypervisor | aarch64 | Validated | under HVF, Parallels and Fusion |

- **Frequency.** A core that is awake runs at the top of its range (the `performance` policy). x86_64: Validated under `intel_pstate`, with and without hardware P-states, and under AMD's driver. aarch64: In the image, for a machine the kernel has a frequency driver for: the ones arm64's base configuration builds in (operating points from the device tree, SCMI, SCPI and those of single chip families) and five more (the Raspberry Pi's, ACPI's CPPC, Allwinner's, NXP's for the i.MX 8M and the hardware engine of MediaTek's chips).
- **Idle states.** x86_64: Validated through `intel_idle`, on processors it has a table for and on processors it takes the firmware's states for.
- **Microcode.** x86_64: Validated, Intel's and AMD's, loaded before the kernel starts its drivers.

## Storage

| Hardware | Driver | x86_64 | aarch64 | Validated with |
|---|---|---|---|---|
| NVMe SSDs | `nvme` | Validated | Validated | NVMe SSDs on x86_64; a virtual NVMe disk on aarch64 |
| NVMe SSDs behind Intel's Volume Management Device ("VMD" or "RAID On" in the firmware's setup) | `vmd` | In the image | — | |
| SATA disks on AHCI | `ahci` | Validated | In the image | a SATA SSD |
| SATA controllers that are not AHCI: Silicon Image, NVIDIA nForce, VIA and Promise, and the generic ATA driver | `sata_sil24`, `sata_sil`, `sata_nv`, `sata_via`, `sata_promise`, `ata_generic` | In the image | In the image | |
| eMMC and SD cards on SDHCI | `sdhci`, `sdhci-pci`, `sdhci-acpi` | Validated | Validated | eMMC on x86_64; an SD card on aarch64 |
| USB disks and sticks | `usb-storage` | Validated | Validated | sticks as the installer's medium |
| USB disks that attach as UAS | `uas` | Validated | In the image | a virtual stick |
| DVD drives, for the installer | `sr_mod` | Validated | Validated | a virtual drive |
| Broadcom and LSI SAS HBAs and their RAID volumes | `mpt3sas` | Validated | In the image | LSI SAS2008, a RAID volume of 30 TB |
| Broadcom and LSI MegaRAID | `megaraid_sas` | Validated | In the image | SAS3108 (a PERC H730P), a RAID volume |
| Broadcom MPI3 storage and RAID controllers | `mpi3mr` | In the image | In the image | |
| Microchip and Adaptec SmartRAID, SmartHBA and RAID | `smartpqi`, `aacraid` | In the image | In the image | |
| HPE Smart Array | `hpsa` | In the image | In the image | |
| Areca RAID | `arcmsr` | In the image | In the image | |
| VMware's LSI Logic Parallel and SAS controllers | `mptspi`, `mptsas` | Validated | In the image | ESXi |
| VMware's paravirtual SCSI controller | `vmw_pvscsi` | Validated | — | ESXi |
| virtio disks | `virtio_blk`, `virtio_scsi` | Validated | Validated | QEMU |
| Hyper-V's SCSI controller | `hv_storvsc` | Validated | In the image | Hyper-V |
| The IDE controller QEMU presents | `ata_piix` | Validated | — | QEMU |
| STATE and DATA encrypted (LUKS2, `aes-xts-plain64`) | `dm-crypt` | Validated | Validated | physical machines, QEMU and Parallels Desktop; VMware Fusion on aarch64 |

A machine may hold more than one installed disk: each boots as itself.

## Wired network

| Hardware | Driver | x86_64 | aarch64 | Validated with |
|---|---|---|---|---|
| Intel PRO/1000 | `e1000` | In the image | In the image | |
| Intel gigabit, on a board or a card | `e1000e` | Validated | In the image | a laptop's port; QEMU's card |
| Intel I210, I211 and I350 | `igb` | Validated | In the image | I210 |
| Intel I225 and I226, 2.5 GbE | `igc` | In the image | In the image | |
| Intel 10 GbE | `ixgbe` | Validated | In the image | 82599 at 10 Gb/s |
| Intel X710 and XL710, 10 to 40 GbE | `i40e` | Validated | In the image | X710 at 10 Gb/s |
| Intel E810, up to 100 GbE | `ice` | In the image | In the image | |
| Realtek gigabit and 2.5 GbE | `r8169` | Validated | In the image | RTL8168h; RTL8125 at 2.5 Gb/s |
| Realtek RTL8139C+ | `8139cp` | In the image | In the image | |
| Broadcom NetXtreme | `tg3`, `bnx2`, `bnx2x`, `bnxt_en` | In the image | In the image | |
| NVIDIA and Mellanox ConnectX | `mlx4_en`, `mlx5_core` | Validated | In the image | ConnectX-4 Lx at 10 Gb/s, on `mlx5_core` |
| Marvell AQtion | `atlantic` | In the image | In the image | |
| Qualcomm Atheros Killer and AR81xx | `alx` | In the image | In the image | |
| Marvell and QLogic FastLinQ, up to 100 GbE | `qede` | In the image | In the image | |
| Chelsio T4, T5 and T6 | `cxgb4` | In the image | In the image | |
| USB Ethernet adapters | `r8152`, `ax88179_178a`, `asix`, `cdc_ether`, `cdc_ncm`, `cdc_eem`, `rndis_host` | Validated | In the image | AX88179A, through `cdc_ncm` |
| virtio cards | `virtio_net` | Validated | Validated | QEMU |
| VMware's VMXNET3 | `vmxnet3` | Validated | In the image | ESXi |
| Hyper-V's network adapter | `hv_netvsc` | Validated | In the image | Hyper-V |

Every card the kernel has gets a DHCP client, whatever its name. [COMMAND-REFERENCE.md](OPERATIONS/COMMAND-REFERENCE.md) has `/network` for an address of your own.

## Wi-Fi

Each driver is a module, with its firmware in the image. A network is joined with `/network wifi` ([COMMAND-REFERENCE.md](OPERATIONS/COMMAND-REFERENCE.md)).

| Hardware | Driver (module) | x86_64 | aarch64 | Validated with |
|---|---|---|---|---|
| Intel: the 5000 and 6000 series, Wireless-AC 7260 to Wi-Fi 6E AX211, Wi-Fi 7 BE200 and BE201 | `iwlwifi` | Validated | In the image | Wireless-AC 3165, Wireless-AC 7265, Wi-Fi 6 AX200 |
| MediaTek MT7921 and MT7922 | `mt7921e`, `mt7921u`, `mt7921s` | Validated | In the image | MT7922 on PCIe |
| MediaTek MT7925, MT7615 and MT7663 | `mt7925e`, `mt7925u`, `mt7615e`, `mt7663u` | Validated | In the image | MT7925 on PCIe |
| MediaTek MT76x0, MT76x2 and MT7601U | `mt76x0u`, `mt76x0e`, `mt76x2u`, `mt76x2e`, `mt7601u` | In the image | In the image | |
| Ralink RT2800, RT3xxx and RT5xxx | `rt2800usb`, `rt2800pci` | In the image | Validated | RT3572 on USB |
| Realtek 8822, 8821, 8723, 8812 and 8814 | `rtw88` | In the image | In the image | |
| Realtek 8851, 8852 and 8922 | `rtw89` | In the image | In the image | |
| Realtek, older USB and PCIe cards | `rtl8xxxu`, `rtlwifi` | In the image | In the image | |
| Qualcomm Atheros | `ath9k`, `ath9k_htc`, `ath10k_pci`, `ath11k_pci`, `ath12k` | In the image | In the image | |
| Broadcom FullMAC, BCM43xx | `brcmfmac` | In the image | In the image | |

## Graphics

The display console runs on every card below that has a display connector. A card without a driver of its own keeps the firmware's framebuffer (`simpledrm`): the console is drawn there in software, in the one mode the firmware left.

| Hardware | Driver | x86_64 | aarch64 | Validated with |
|---|---|---|---|---|
| Intel graphics, up to Meteor Lake | `i915` | Validated | — | the graphics of Celeron J4105 and N5105, Core i7-5500U and Core i9-13900H |
| Intel graphics, from Lunar Lake on, and an Arc card from Battlemage on | `xe` (module) | In the image | In the image | |
| AMD Radeon | `amdgpu` (a module on aarch64) | Validated | In the image | the graphics of a Ryzen 5 5560U; the Radeon 8060S of a Ryzen AI Max+ 395 |
| AMD Radeon, cards from before `amdgpu` | `radeon` | Validated | — | a laptop's second card, which its driver powers off |
| NVIDIA, from Turing on | `nvidia` (module) | Validated | In the image | GeForce RTX 3080 Ti, handed to a QEMU VM by its host; NVIDIA A2 |
| ASPEED management controllers | `ast` | Validated | In the image | AST2400 |
| Matrox G200 management controllers | `mgag200` | Validated | In the image | G200eW |
| virtio-gpu | `virtio_gpu` | Validated | Validated | QEMU; Parallels |
| VMware's virtual GPU | `vmwgfx` (module) | In the image | In the image | |
| The standard VGA QEMU presents | `bochs` | Validated | In the image | QEMU |
| Hyper-V's video | `hyperv_drm` | Validated | In the image | Hyper-V |
| The firmware's framebuffer | `simpledrm` | Validated | Validated | ESXi; Fusion; a board's HDMI output |

A driver that is a module is loaded for the card that asks for it, and `embra.gpu=0` on the kernel line loads none: the card then keeps the firmware's framebuffer (`simpledrm`). On x86_64 `vmwgfx` is loaded under VMware's own hypervisor alone: another hypervisor's emulation of VMware's card keeps the firmware's framebuffer. On aarch64 it is loaded for VMware's SVGA3 device. A card that Hyper-V assigns to a virtual machine whole (Discrete Device Assignment) arrives as a PCI device of its own and is driven by its row's driver: In the image.

How the display console is drawn, and where a native model runs:

| Card | The display console | A native model |
|---|---|---|
| AMD (`amdgpu`) | On the GPU, through Mesa's radeonsi: Validated on x86_64, In the image on aarch64 | On the GPU, through Vulkan: Validated on x86_64, In the image on aarch64 |
| Intel (`i915`, `xe`) | On the GPU, through Mesa's iris (Broadwell and later; an older one in software): Validated under `i915`, In the image under `xe` on either architecture | On the GPU, through Vulkan (Skylake and later; an older one on the processor): In the image |
| NVIDIA | On the GPU, through NVIDIA's own libraries: Validated on x86_64, In the image on aarch64 | On the GPU, through CUDA: Validated on x86_64, In the image on aarch64 |
| A virtual machine's virtio-gpu, where the hypervisor offers OpenGL | On the host's GPU, through Mesa's virgl: Validated on x86_64, In the image on aarch64 | On the host's GPU, through Vulkan (Mesa's Venus), where the hypervisor offers Vulkan: In the image; on the processor elsewhere: Validated |
| VMware's virtual GPU, with 3D on for the virtual machine | On the host's GPU, through Mesa's svga: In the image | On the processor: Validated |
| Any other card | In software: Validated | On the processor: Validated |

`embra.kioskgpu=off` draws the console in software on any card, `embra.nativegpu=off` keeps a model on the processor, and `embra.gpu=0` loads no GPU module for a boot.

## Native models

Native models are experimental. A model runs on the processor of either architecture; the table above says where it runs on a GPU. What a model takes when it is loaded, at the default window of 65,536 tokens and with its image file:

| Model | Memory |
|---|---|
| Qwen3.8 27B (`qwen3.8-27b`) | 20,525 MiB |
| Qwen3.8 27B BF16 (`qwen3.8-27b-bf16`) | 54,156 MiB |
| Inkling 2 Mini (`inkling-2-mini`) | 19,526 MiB |
| Qwen4 35B-A3B (`qwen4-35b-a3b`) | 23,284 MiB |
| Ternary Bonsai 2.5 27B (`bonsai-2.5-27b`) | 11,986 MiB |
| Muse Glimmer 1.5 30B (`muse-glimmer-1.5-30b`) | 16,957 MiB |
| Muse Glimmer 1.5 30B BF16 (`muse-glimmer-1.5-30b-bf16`) | 55,380 MiB |

The model server grows from there as a session goes on. [NATIVE-MODELS.md](OPERATIONS/NATIVE-MODELS.md) has the figures, the files' sizes and what a smaller window saves.

## Input and platform

| Hardware | Driver | x86_64 | aarch64 | Validated with |
|---|---|---|---|---|
| USB keyboards and pointers | `usbhid`, `hid-generic` | Validated | Validated | keyboards and mice, some through a KVM switch |
| A laptop's PS/2 keyboard and pointer | `i8042`, `atkbd`, `psmouse` | Validated | — | a laptop's own keyboard and pointer |
| I2C touchpads | `i2c-hid-acpi` | In the image | — | |
| Synaptics touchpads on SMBus | `rmi_smbus` | In the image | In the image | |
| Touch screens and multitouch touchpads | `hid-multitouch` | In the image | In the image | |
| Hyper-V's keyboard and pointer | `hyperv-keyboard`, `hid-hyperv` | Validated | In the image | Hyper-V |
| Hyper-V's memory balloon and its integration services (the clock, a shutdown the host asks for, the heartbeat) | `hv_balloon`, `hv_utils` | In the image | In the image | |
| virtio keyboards, pointers and tablets | `virtio_input` | In the image | In the image | |
| Thunderbolt and USB4 controllers | `thunderbolt` | In the image | In the image | |
| The processor's temperature sensors, Intel's and AMD's | `coretemp`, `x86_pkg_temp_thermal`, `k10temp` | In the image | — | |
| TPM 2.0 | `tpm_tis`, `tpm_crb` | In the image | In the image | |

The OS keeps nothing in a TPM. It has no sound. An NVMe drive reports its temperature through `nvme` itself.

## Build hosts

| Build host | The x86_64 image | The aarch64 image |
|---|---|---|
| Ubuntu 24.04 on x86_64 | Validated | Validated |
| Ubuntu 26.04 on x86_64 | Validated | Scripted |
| An Intel Mac, in the build's Linux container | Validated | Scripted |
| Apple Silicon, in the build's Linux container | Scripted | Validated |
| Linux on aarch64 | Scripted | Scripted |

The CUDA backend for native models is built by NVIDIA's compiler, a program of the build host: an x86_64 host builds it for either image, an aarch64 host for the aarch64 image. An x86_64 image built on an aarch64 host (Apple Silicon, Linux on aarch64) has no CUDA backend. The build guides: [QUICK-START.md](BUILD/QUICK-START.md), [INTEL-MAC-BUILD.md](BUILD/INTEL-MAC-BUILD.md), [AARCH64-BUILD.md](BUILD/AARCH64-BUILD.md).
