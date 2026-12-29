//! The GPU drivers that are kernel modules, and how embrad loads them.
//!
//! The image builds its GPU drivers into the kernel (on x86_64 amdgpu, i915
//! and radeon; on both architectures virtio-gpu, the management controllers'
//! and the firmware's cards) but these: Intel's xe, whose display exists only
//! in a module build (6.18's `DRM_XE_DISPLAY` depends on `DRM_XE=m`);
//! VMware's vmwgfx, whose probe takes the firmware's framebuffer away before
//! it knows that it can drive the device; amdgpu on aarch64, where its
//! firmware would otherwise fill the archive the boot loader reads at every
//! boot; and NVIDIA's open kernel modules, which are not in the kernel's
//! tree. The build lists the PCI devices each module is for in
//! [`ALIAS_PATH`] (`buildroot/board/embraos/gpu.sh`, from `modules.alias`).
//! At a normal boot embrad loads what a display controller of the machine
//! asks for, before the display console looks for a card, waits for the
//! loads and their cards ([`SETTLE`]), and makes the device nodes NVIDIA's
//! modules want: the kernel makes none for a character device without a
//! class. `embra.gpu=0` on the kernel line loads none for a boot.

use std::time::Duration;

/// The modules embrad may load for a GPU, with the device patterns that ask
/// for each: the lines of `modules.alias` whose module is a GPU module.
pub const ALIAS_PATH: &str = "/usr/share/embra/gpu.alias";

/// How long embrad waits at most, from the loads' start, for the modules to
/// load and their cards to appear, before the display console looks.
pub const SETTLE: Duration = Duration::from_secs(30);

/// What `modprobe` is asked for a module of the list (the words after
/// `modprobe`). NVIDIA's core module is reached through nvidia-drm, which
/// brings nvidia-modeset and nvidia with it, with the kernel's mode setting
/// and a console framebuffer on the card (`modeset=1 fbdev=1`: the display
/// console and the boot console both need a card); nvidia-uvm, which CUDA
/// opens, comes after it. embrad runs a module's loads in this order, one
/// after another.
pub fn loads(module: &str) -> Vec<Vec<String>> {
    match module {
        "nvidia" => vec![
            vec!["nvidia_drm".to_string(), "modeset=1".to_string(), "fbdev=1".to_string()],
            vec!["nvidia_uvm".to_string()],
        ],
        other => vec![vec![other.to_string()]],
    }
}

/// The machine, as far as vmwgfx's own test of it reads
/// ([`vmwgfx_supported`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Machine {
    /// An x86 machine, with its hypervisor's name when it runs under one
    /// (CPUID leaf 0x4000_0000: [`hypervisor_name`]).
    X86(Option<String>),
    /// An arm64 machine.
    Arm64,
}

/// VMware's hypervisor, as it names itself on x86.
pub const VMWARE_HYPERVISOR: &str = "VMwareVMware";

/// VMware's newer virtual GPU, SVGA3, whose registers are memory-mapped: the
/// start of its modalias, the vendor and the device whole (the subsystem's
/// vendor follows).
const VMWARE_SVGA3: &str = "pci:v000015ADd00000406sv";

/// A hypervisor's name from the three registers of CPUID leaf 0x4000_0000
/// (EBX, ECX, EDX: twelve bytes, padded with NULs).
pub fn hypervisor_name(ebx: u32, ecx: u32, edx: u32) -> String {
    let bytes: Vec<u8> = [ebx, ecx, edx].iter().flat_map(|register| register.to_le_bytes()).collect();
    String::from_utf8_lossy(&bytes).trim_end_matches('\0').to_string()
}

/// Whether vmwgfx is loaded for a device of this machine: where the driver
/// itself calls the machine one it supports (`vmwgfx_supported`,
/// drivers/gpu/drm/vmwgfx/vmwgfx_drv.c at 6.18): on x86 under VMware's
/// hypervisor, on arm64 for VMware's SVGA3 device. The driver's probe takes
/// the firmware's framebuffer away first and asks the device what it can do
/// afterwards. Under another hypervisor that presents VMware's device (QEMU's
/// `vmware-svga`, VirtualBox's VMSVGA) the driver says the configuration is
/// likely broken, and a probe that fails then leaves the machine without a
/// display. There the module is not loaded, and the firmware's framebuffer
/// stays.
pub fn vmwgfx_supported(machine: &Machine, modalias: &str) -> bool {
    match machine {
        Machine::X86(hypervisor) => hypervisor.as_deref() == Some(VMWARE_HYPERVISOR),
        Machine::Arm64 => modalias.starts_with(VMWARE_SVGA3),
    }
}

/// Whether a PCI device's modalias is a display controller's (its base
/// class 03: VGA, 3D or other): `pci:v…d…sv…sd…bc03sc…i…`.
pub fn is_display(modalias: &str) -> bool {
    modalias.starts_with("pci:") && modalias.contains("bc03sc")
}

/// NVIDIA's major: every GPU, the control device and the modeset device
/// (`nv-chardev-numbers.h`).
pub const NVIDIA_MAJOR: u32 = 195;
/// nvidia-modeset's minor.
pub const NVIDIA_MODESET_MINOR: u32 = 254;
/// The control device's minor (`/dev/nvidiactl`).
pub const NVIDIA_CONTROL_MINOR: u32 = 255;

/// A character device node to make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub path: String,
    pub major: u32,
    pub minor: u32,
}

/// The minor NVIDIA's module gave a GPU, from its
/// `/proc/driver/nvidia/gpus/<pci>/information` (`Device Minor: 0`).
pub fn device_minor(information: &str) -> Option<u32> {
    information.lines().find_map(|line| line.trim().strip_prefix("Device Minor:")).and_then(|v| v.trim().parse().ok())
}

/// The major the kernel gave a character device by name, from
/// `/proc/devices` (`234 nvidia-uvm`); the block devices' part is not read.
pub fn char_major(proc_devices: &str, name: &str) -> Option<u32> {
    let characters = proc_devices.split("Block devices:").next().unwrap_or("");
    characters.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        match (words.next().and_then(|n| n.parse().ok()), words.next(), words.next()) {
            (Some(major), Some(n), None) if n == name => Some(major),
            _ => None,
        }
    })
}

/// The nodes NVIDIA's modules want, for GPUs of the given minors: one a GPU
/// (`/dev/nvidia<minor>`), the control and the modeset devices, and UVM's
/// two once nvidia-uvm has registered. Nothing without a GPU.
pub fn nvidia_nodes(proc_devices: &str, minors: &[u32]) -> Vec<Node> {
    if minors.is_empty() {
        return Vec::new();
    }
    let node = |path: &str, major, minor| Node { path: path.to_string(), major, minor };
    let mut nodes: Vec<Node> = minors.iter().map(|m| node(&format!("/dev/nvidia{m}"), NVIDIA_MAJOR, *m)).collect();
    nodes.push(node("/dev/nvidiactl", NVIDIA_MAJOR, NVIDIA_CONTROL_MINOR));
    nodes.push(node("/dev/nvidia-modeset", NVIDIA_MAJOR, NVIDIA_MODESET_MINOR));
    if let Some(uvm) = char_major(proc_devices, "nvidia-uvm") {
        nodes.push(node("/dev/nvidia-uvm", uvm, 0));
        nodes.push(node("/dev/nvidia-uvm-tools", uvm, 1));
    }
    nodes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidias_core_is_reached_through_nvidia_drm_with_mode_setting_and_uvm_after_it() {
        assert_eq!(loads("nvidia"), [vec!["nvidia_drm", "modeset=1", "fbdev=1"], vec!["nvidia_uvm"]]);
        for alone in ["xe", "amdgpu", "vmwgfx"] {
            assert_eq!(loads(alone), [vec![alone]], "{alone} is one load");
        }
    }

    #[test]
    fn vmwgfx_is_loaded_where_its_driver_calls_the_machine_supported() {
        const SVGA2: &str = "pci:v000015ADd00000405sv000015ADsd00000405bc03sc00i00";
        const SVGA3: &str = "pci:v000015ADd00000406sv000015ADsd00000406bc03sc00i00";
        let x86 = |name: &str| Machine::X86(Some(name.to_string()));
        // x86: VMware's hypervisor, whichever of its two devices.
        assert!(vmwgfx_supported(&x86("VMwareVMware"), SVGA2));
        assert!(vmwgfx_supported(&x86("VMwareVMware"), SVGA3));
        // QEMU's emulation under KVM or without it, VirtualBox's VMSVGA, Hyper-V, and no hypervisor at all.
        for other in ["KVMKVMKVM", "TCGTCGTCGTCG", "VBoxVBoxVBox", "Microsoft Hv", "", "VMwareVMwar", "vmwarevmware"] {
            assert!(!vmwgfx_supported(&x86(other), SVGA2), "{other:?}");
        }
        assert!(!vmwgfx_supported(&Machine::X86(None), SVGA2));
        // arm64: the device with memory-mapped registers, and no other.
        assert!(vmwgfx_supported(&Machine::Arm64, SVGA3));
        assert!(!vmwgfx_supported(&Machine::Arm64, SVGA2));
        assert!(!vmwgfx_supported(&Machine::Arm64, "pci:v000015ADd000004060sv*"), "another device id that begins the same");
        // The name as CPUID gives it: VMware's twelve bytes, KVM's nine and three NULs.
        assert_eq!(hypervisor_name(0x6177_4d56, 0x4d56_6572, 0x6572_6177), VMWARE_HYPERVISOR);
        assert_eq!(hypervisor_name(0x4b4d_564b, 0x564b_4d56, 0x0000_004d), "KVMKVMKVM");
        assert_eq!(hypervisor_name(0, 0, 0), "");
    }

    #[test]
    fn a_display_controller_is_a_pci_device_of_class_03() {
        assert!(is_display("pci:v000010DEd00002208sv00001458sd00004087bc03sc00i00"));
        assert!(is_display("pci:v00008086d000064A0sv00001028sd00000C52bc03sc80i00"));
        assert!(!is_display("pci:v000010DEd00001AEFsv00001458sd00004087bc04sc03i00"), "the card's sound device");
        assert!(!is_display("usb:v0BDApC811d0200"));
        assert!(is_display("pci:v000015ADd00000405sv000015ADsd00000405bc03sc00i00"), "VMware's virtual GPU");
        assert!(is_display("pci:v00001002d00007480sv00001DA2sd0000E452bc03sc00i00"), "a Radeon card");
    }

    #[test]
    fn nvidias_nodes_are_one_a_gpu_the_control_and_modeset_devices_and_uvms_two() {
        let devices = "Character devices:\n  1 mem\n195 nvidia-frontend\n234 nvidia-uvm\n\nBlock devices:\n  7 loop\n234 nvidia-uvm\n";
        assert_eq!(char_major(devices, "nvidia-uvm"), Some(234));
        assert_eq!(char_major("Character devices:\n\nBlock devices:\n234 nvidia-uvm\n", "nvidia-uvm"), None, "a block device's line is not read");
        let nodes = nvidia_nodes(devices, &[0, 1]);
        let paths: Vec<(&str, u32, u32)> = nodes.iter().map(|n| (n.path.as_str(), n.major, n.minor)).collect();
        assert_eq!(
            paths,
            [
                ("/dev/nvidia0", 195, 0),
                ("/dev/nvidia1", 195, 1),
                ("/dev/nvidiactl", 195, 255),
                ("/dev/nvidia-modeset", 195, 254),
                ("/dev/nvidia-uvm", 234, 0),
                ("/dev/nvidia-uvm-tools", 234, 1),
            ]
        );
        assert_eq!(nvidia_nodes("Character devices:\n195 nvidia-frontend\n", &[0]).len(), 3, "no uvm registered: no uvm nodes");
        assert!(nvidia_nodes(devices, &[]).is_empty());
        assert_eq!(device_minor("Model: \t\t NVIDIA GeForce RTX 3080 Ti\nIRQ:   \t\t 160\nDevice Minor: \t 0\n"), Some(0));
        assert_eq!(device_minor("Model: x\n"), None);
    }

    /// The build's side (`buildroot/board/embraos/gpu.sh`), run on a
    /// stand-in module tree: the list embrad loads from names the device
    /// patterns of xe, amdgpu, vmwgfx and nvidia and no other module's; a
    /// module that is no wireless driver, no GPU module and nothing one
    /// depends on is found, the way the image check runs it; a GPU module
    /// none of whose firmware names is served fails the table, and one that
    /// names no firmware (vmwgfx) is not on it.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_build_lists_the_gpu_drivers_and_their_firmware() {
        use std::path::Path;
        use std::process::Command;
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../buildroot/board/embraos/gpu.sh");
        let root = std::env::temp_dir().join(format!("embra-gpu-sh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (modules, fw) = (root.join("modules"), root.join("rootfs").join("lib").join("firmware"));
        let module = |path: &str, modinfo: &str| {
            let file = modules.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, format!("\u{7f}ELF\0{}\0", modinfo.replace(' ', "\0"))).unwrap();
        };
        module("kernel/drivers/gpu/drm/xe/xe.ko", "license=GPL firmware=xe/lnl_guc_70.bin firmware=i915/xe2lpd_dmc.bin firmware=xe/ptl_gsc_1.bin");
        module("kernel/drivers/gpu/drm/drm_gpuvm.ko", "");
        module("kernel/drivers/gpu/drm/amd/amdgpu/amdgpu.ko", "license=GPL firmware=amdgpu/navi10_sos.bin firmware=amdgpu/navi10_gpu_info.bin");
        module("kernel/drivers/gpu/drm/amd/amdxcp/amdxcp.ko", "");
        module("kernel/drivers/gpu/drm/vmwgfx/vmwgfx.ko", "license=GPL");
        module("kernel/drivers/gpu/drm/ttm/ttm.ko", "");
        module("extra/nvidia/nvidia.ko", "version=620.85.02 firmware=nvidia/620.85.02/gsp_ga10x.bin firmware=nvidia/620.85.02/gsp_tu10x.bin");
        module("extra/nvidia/nvidia-modeset.ko", "version=620.85.02");
        module("extra/nvidia/nvidia-drm.ko", "version=620.85.02");
        module("kernel/drivers/net/wireless/intel/iwlwifi/iwlwifi.ko", "");
        module("kernel/net/wireless/cfg80211.ko", "");
        module("kernel/drivers/net/ethernet/intel/e1000/e1000.ko", "");
        std::fs::write(
            modules.join("modules.dep"),
            "kernel/drivers/gpu/drm/xe/xe.ko: kernel/drivers/gpu/drm/drm_gpuvm.ko\n\
             kernel/drivers/gpu/drm/drm_gpuvm.ko:\n\
             kernel/drivers/gpu/drm/amd/amdgpu/amdgpu.ko: kernel/drivers/gpu/drm/amd/amdxcp/amdxcp.ko kernel/drivers/gpu/drm/ttm/ttm.ko\n\
             kernel/drivers/gpu/drm/amd/amdxcp/amdxcp.ko:\n\
             kernel/drivers/gpu/drm/vmwgfx/vmwgfx.ko: kernel/drivers/gpu/drm/ttm/ttm.ko\n\
             kernel/drivers/gpu/drm/ttm/ttm.ko:\n\
             extra/nvidia/nvidia.ko:\n\
             extra/nvidia/nvidia-modeset.ko: extra/nvidia/nvidia.ko\n\
             extra/nvidia/nvidia-drm.ko: extra/nvidia/nvidia-modeset.ko extra/nvidia/nvidia.ko\n\
             kernel/drivers/net/wireless/intel/iwlwifi/iwlwifi.ko: kernel/net/wireless/cfg80211.ko\n\
             kernel/net/wireless/cfg80211.ko:\n\
             kernel/drivers/net/ethernet/intel/e1000/e1000.ko:\n",
        )
        .unwrap();
        std::fs::write(
            modules.join("modules.alias"),
            "# Aliases extracted from modules themselves.\n\
             alias pci:v00008086d000064A0sv*sd*bc03sc*i* xe\n\
             alias pci:v00001002d00007480sv*sd*bc*sc*i* amdgpu\n\
             alias pci:v000015ADd00000405sv*sd*bc*sc*i* vmwgfx\n\
             alias char-major-195-* nvidia\n\
             alias pci:v000010DEd*sv*sd*bc03sc00i00* nvidia\n\
             alias pci:v000010DEd*sv*sd*bc03sc02i00* nvidia\n\
             alias pci:v000010DEd*sv*sd*bc03sc00i00* nvidia_drm\n\
             alias pci:v00008086d00002723sv*sd*bc*sc*i* iwlwifi\n\
             alias pci:v00008086d0000100Esv*sd*bc*sc*i* e1000\n",
        )
        .unwrap();
        let run = |args: &[&std::ffi::OsStr]| {
            let out = Command::new("bash").arg(&script).args(args).output().expect("bash runs the script");
            (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        let os = std::ffi::OsStr::new;

        // The GPU modules, by the names modules.alias gives them.
        assert_eq!(run(&[os("embraos_gpu_modules"), modules.as_os_str()]).1, "amdgpu\nnvidia\nnvidia_drm\nnvidia_modeset\nvmwgfx\nxe\n");
        // The list: the PCI patterns of xe, amdgpu, vmwgfx and nvidia, no
        // other module's: not nvidia-drm's (the same patterns, which embrad
        // reaches through nvidia), and no pattern of another bus.
        let list = root.join("gpu.alias");
        assert_eq!(run(&[os("embraos_gpu_alias"), modules.as_os_str(), list.as_os_str()]).0, Some(0));
        let aliases = std::fs::read_to_string(&list).unwrap();
        assert_eq!(
            aliases,
            "alias pci:v00008086d000064A0sv*sd*bc03sc*i* xe\nalias pci:v00001002d00007480sv*sd*bc*sc*i* amdgpu\nalias pci:v000015ADd00000405sv*sd*bc*sc*i* vmwgfx\n\
             alias pci:v000010DEd*sv*sd*bc03sc00i00* nvidia\nalias pci:v000010DEd*sv*sd*bc03sc02i00* nvidia\n"
        );
        // What embrad makes of it is what the build wrote.
        let glob = |p: &str, m: &str| p.split('*').next().is_some_and(|head| m.starts_with(head));
        assert_eq!(crate::wifi::modules_for(&aliases, "pci:v000010DEd00002208sv00001458sd00004087bc03sc00i00", glob), ["nvidia"]);
        assert_eq!(crate::wifi::modules_for(&aliases, "pci:v000015ADd00000405sv000015ADsd00000405bc03sc00i00", glob), ["vmwgfx"]);
        assert_eq!(crate::wifi::modules_for(&aliases, "pci:v00001002d00007480sv00001DA2sd0000E452bc03sc00i00", glob), ["amdgpu"]);

        // The modules outside the wireless stack and the GPU modules, as the
        // image check asks (drm_gpuvm is one xe depends on, amdxcp and ttm
        // ones amdgpu and vmwgfx depend on).
        let out = Command::new("bash")
            .arg("-c")
            .arg(r#". "$1" && embraos_modules_outside "$2" "$EMBRAOS_WIRELESS_ROOTS $EMBRAOS_GPU_ROOTS""#)
            .arg("_")
            .arg(&script)
            .arg(&modules)
            .output()
            .expect("bash");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "kernel/drivers/net/ethernet/intel/e1000/e1000.ko\n");
        // On aarch64 the base configuration makes modules of what nothing of
        // the OS loads and the kernel would, for whoever asks: the build
        // takes them out, and nothing else.
        let tree = |dir: &std::path::Path| {
            let out = Command::new("find").arg(dir).args(["-name", "*.ko"]).output().expect("find");
            let mut found: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().map(|l| l.strip_prefix(dir.to_str().unwrap()).unwrap().to_string()).collect();
            found.sort();
            found
        };
        let before = tree(&modules);
        let (code, said, err) = run(&[os("embraos_drop_other_modules"), modules.as_os_str()]);
        assert_eq!((code, said.as_str()), (Some(0), "1\n"), "{err}");
        let after = tree(&modules);
        assert_eq!(before.iter().filter(|m| !after.contains(m)).collect::<Vec<_>>(), ["/kernel/drivers/net/ethernet/intel/e1000/e1000.ko"]);
        assert!(!modules.join("kernel/drivers/net/ethernet").exists(), "nor a directory it left empty");

        // The firmware: none served fails the table; then NVIDIA's two files,
        // two of xe's three and one of amdgpu's two. A module with one name
        // served passes, and one with none still fails the table.
        let (code, table, _) = run(&[os("embraos_gpu_firmware_table"), fw.as_os_str(), modules.as_os_str()]);
        assert_eq!((code, table.as_str()), (Some(1), "nvidia 0/2\namdgpu 0/2\nxe 0/3\nno firmware for: nvidia amdgpu xe\n"));
        for file in ["nvidia/620.85.02/gsp_ga10x.bin", "nvidia/620.85.02/gsp_tu10x.bin", "xe/lnl_guc_70.bin", "i915/xe2lpd_dmc.bin"] {
            std::fs::create_dir_all(fw.join(file).parent().unwrap()).unwrap();
            std::fs::write(fw.join(file), "fw").unwrap();
        }
        let (code, table, _) = run(&[os("embraos_gpu_firmware_table"), fw.as_os_str(), modules.as_os_str()]);
        assert_eq!((code, table.as_str()), (Some(1), "nvidia 2/2\namdgpu 0/2\nxe 2/3\nno firmware for: amdgpu\n"));
        std::fs::create_dir_all(fw.join("amdgpu")).unwrap();
        std::fs::write(fw.join("amdgpu/navi10_sos.bin"), "fw").unwrap();
        let (code, table, _) = run(&[os("embraos_gpu_firmware_table"), fw.as_os_str(), modules.as_os_str()]);
        assert_eq!((code, table.as_str()), (Some(0), "nvidia 2/2\namdgpu 1/2\nxe 2/3\n"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
