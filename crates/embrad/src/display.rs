//! The display console's card, and whether it is drawn on the GPU.
//!
//! cog's DRM platform shows the console on one card
//! (`buildroot/patches/cog/0006` and `0004`): the first card libdrm lists
//! that has a display connected; failing one, the first card node, by its
//! number, that has one (a card libdrm leaves out, such as Hyper-V's on the
//! VMBus); failing that, the first card libdrm lists, and the first card
//! node last. libdrm lists the devices of `/dev/dri` in the directory's
//! order, each at the place of its first node (`drmGetDevices2`,
//! `drmFoldDuplicatedDevices`), and only those on the buses it knows. embrad
//! takes the same card from the same directory and from sysfs, to know the
//! card's driver before the console starts.
//!
//! The console is drawn on the GPU when the card's kernel driver has a GL in
//! this image ([`GPU_DRIVERS`], the x86_64 image's: Mesa's for AMD's and
//! Intel's GPUs, NVIDIA's own for NVIDIA's): cog's GLES renderer on the card's
//! own GL, and WebKit's web process on the GPU beside it. Each profile names
//! its EGL vendor and its GBM backend to the console (the supervisor's
//! `kiosk_gl_env`), so NVIDIA's libraries are never loaded for another card
//! and the software path is Mesa's on every card. Any other card, every card
//! of the aarch64 image, and every card under
//! `embra.kioskgpu=off`, is drawn in software, Mesa's kms_swrast under cog's
//! modeset renderer. A console on the GPU that stops within its first
//! seconds is drawn in software for the rest of the boot
//! ([`GPU_TRIAL`], the supervisor).
//!
//! A virtual machine's own card (virtio-gpu, VMware's SVGA) is asked what
//! the hypervisor lets it offer, on its render node
//! (`embra_boot::virtual_gpu`): its kernel driver binds with 3D switched on
//! and with it off alike. The card is known by the driver of its device and
//! has to name its own DRM driver before it is asked. The answer is logged
//! and put on record with the card ([`asked`]).
//!
//! Nothing here unwraps or indexes: a panic on any thread of PID 1 halts the
//! machine.

use embra_boot::KioskGpu;
use embra_boot::virtual_gpu;
use std::path::Path;
use std::time::Duration;

/// The buses whose devices libdrm lists (`drmParseSubsystemType`); a card on
/// any other is reached through its node alone.
const LIBDRM_BUSES: &[&str] = &["pci", "usb", "platform", "virtio", "host1x", "faux"];

/// The GL a console on the GPU is drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gl {
    /// Mesa's driver of that name (`radeonsi`, `iris`).
    Mesa(&'static str),
    /// NVIDIA's own (`package/embra-nvidia`): its EGL through libglvnd and
    /// its GBM backend.
    Nvidia,
}

impl Gl {
    /// What the banner and the log say of it.
    pub fn words(self) -> String {
        match self {
            Gl::Mesa(mesa) => format!("Mesa's {mesa}"),
            Gl::Nvidia => "NVIDIA's driver".to_string(),
        }
    }
}

/// The kernel drivers whose cards this image draws on with a GPU's own GL,
/// each with that GL: radeonsi on AMD's GPUs, iris on Intel's from Broadwell
/// on, under i915 and under xe (an older Intel GPU has no driver here, and
/// Mesa draws it on llvmpipe under the same renderer), and NVIDIA's on
/// NVIDIA's (nvidia-drm's card hangs on the PCI device that nvidia drives).
/// `buildroot/external.mk` and the x86_64 defconfig build them, and
/// `assert_mesa_runtime` and `assert_gpu_modules` hold the image to them
/// (guard `the_gpu_table_names_the_gls_the_x86_64_image_is_held_to`).
pub const GPU_DRIVERS: &[(&str, Gl)] = &[
    ("amdgpu", Gl::Mesa("radeonsi")),
    ("i915", Gl::Mesa("iris")),
    ("xe", Gl::Mesa("iris")),
    ("nvidia", Gl::Nvidia),
];

/// How long a console drawn on the GPU has to run before an exit is an
/// ordinary one: a console that stops sooner is started again in software,
/// once a boot.
pub const GPU_TRIAL: Duration = Duration::from_secs(30);

/// A card of the kernel's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    /// Its node: `card1` (`/dev/dri/card1`).
    pub name: String,
    /// The kernel driver of its device, as sysfs names it (`amdgpu`, `i915`,
    /// `bochs-drm`, `simple-framebuffer`, and `virtio-pci` for a virtio-gpu,
    /// whose DRM device hangs on its transport's); empty when none is bound.
    pub driver: String,
    /// Its device's PCI address, for a PCI device (`0000:c5:00.0`).
    pub pci: Option<String>,
    /// Whether libdrm lists it: its device is on a bus libdrm knows.
    pub listed: bool,
    /// Whether one of its connectors reports a display connected.
    pub display: bool,
}

impl Card {
    /// The card as the logs and the banner name it: `card1 (amdgpu,
    /// 0000:c5:00.0)`.
    pub fn label(&self) -> String {
        let driver = if self.driver.is_empty() { "no driver" } else { self.driver.as_str() };
        match &self.pci {
            Some(pci) => format!("{} ({driver}, {pci})", self.name),
            None => format!("{} ({driver})", self.name),
        }
    }
}

/// How the display console is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// On the card's GPU, with the GL named.
    Gpu(Gl),
    /// In software, for the reason given.
    Software(Software),
}

/// Why a display console is drawn in software.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Software {
    /// `embra.kioskgpu=off` on the kernel line.
    Asked,
    /// No card, or the card's driver has no Mesa driver in this image.
    NoDriver,
    /// The console on the GPU stopped within [`GPU_TRIAL`] in this boot.
    FellBack,
}

impl Profile {
    /// What the banner and the log say of it, after the card's label.
    pub fn words(self) -> String {
        match self {
            Profile::Gpu(gl) => format!("drawn on the GPU by {}", gl.words()),
            Profile::Software(Software::Asked) => "drawn in software (embra.kioskgpu=off)".to_string(),
            Profile::Software(Software::NoDriver) => "drawn in software (no GPU driver for this card in the image)".to_string(),
            Profile::Software(Software::FellBack) => {
                format!("drawn in software for the rest of this boot (the console on the GPU stopped within {} s)", GPU_TRIAL.as_secs())
            }
        }
    }
}

/// The cards of the kernel's list in libdrm's order, read from `/dev/dri`
/// (the order) and from sysfs (each node's device, the device's driver and
/// bus, the card's connectors).
pub fn cards(dev_dri: &Path, sysfs_drm: &Path) -> Vec<Card> {
    let Ok(dir) = std::fs::read_dir(dev_dri) else { return Vec::new() };
    let nodes: Vec<(String, String)> = dir
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("card") || name.starts_with("renderD")) {
                return None;
            }
            let device = std::fs::canonicalize(sysfs_drm.join(&name).join("device")).ok()?;
            Some((name, device.to_string_lossy().into_owned()))
        })
        .collect();
    in_libdrm_order(&nodes).iter().map(|name| card(sysfs_drm, name)).collect()
}

/// The card nodes of `nodes` (a node's name and its device's sysfs path, in
/// the directory's order) in libdrm's order: a device takes the place of its
/// first node, and its card is its `card<N>` node. A device with a render
/// node alone has no card.
fn in_libdrm_order(nodes: &[(String, String)]) -> Vec<String> {
    let mut devices: Vec<&str> = Vec::new();
    for (_, device) in nodes {
        if !devices.contains(&device.as_str()) {
            devices.push(device);
        }
    }
    devices
        .iter()
        .filter_map(|device| nodes.iter().find(|(name, d)| d == device && card_number(name).is_some()).map(|(name, _)| name.clone()))
        .collect()
}

/// `card<N>`'s number; `None` for any other name (a render node, a
/// connector's directory).
fn card_number(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("card")?;
    (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())).then(|| digits.parse().ok()).flatten()
}

/// One card from sysfs: its device's driver and bus (`device/driver`,
/// `device/subsystem`), its PCI address, and its connectors' `status`.
fn card(sysfs_drm: &Path, name: &str) -> Card {
    let device = sysfs_drm.join(name).join("device");
    let base = |link: &Path| {
        std::fs::read_link(link).ok().and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default()
    };
    let driver = base(&device.join("driver"));
    let bus = base(&device.join("subsystem"));
    let pci = (bus == "pci")
        .then(|| std::fs::canonicalize(&device).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())))
        .flatten();
    let display = connectors(sysfs_drm, name).iter().any(|c| c.connected);
    Card { name: name.to_string(), driver, pci, listed: LIBDRM_BUSES.contains(&bus.as_str()), display }
}

/// The card the display console shows, by cog's rule (the module's
/// comment): `cards` is in libdrm's order.
pub fn display_card(cards: &[Card]) -> Option<&Card> {
    let mut by_number: Vec<&Card> = cards.iter().collect();
    by_number.sort_by_key(|c| card_number(&c.name).unwrap_or(u32::MAX));
    cards
        .iter()
        .find(|c| c.listed && c.display)
        .or_else(|| by_number.iter().copied().find(|c| c.display))
        .or_else(|| cards.iter().find(|c| c.listed))
        .or_else(|| by_number.first().copied())
}

/// The render node of `card`'s device (`renderD128`), from the nodes sysfs
/// lists under the device (`device/drm/`); none for a device without one
/// (the firmware's framebuffer, Hyper-V's video).
pub fn render_node(sysfs_drm: &Path, card: &str) -> Option<String> {
    let dir = std::fs::read_dir(sysfs_drm.join(card).join("device").join("drm")).ok()?;
    let mut nodes: Vec<String> = dir.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.starts_with("renderD")).collect();
    nodes.sort();
    nodes.into_iter().next()
}

/// What a virtual machine's own card offers its guest, in words
/// (`OpenGL through virgl and no Vulkan`), asked of the card on its render
/// node; `Err` with the reason for a card that could not be asked. `None`
/// for any other card: a machine's own card is not asked.
pub fn asked(dev_dri: &Path, sysfs_drm: &Path, card: &Card) -> Option<Result<String, String>> {
    let kind = virtual_gpu::Kind::of_driver(&card.driver)?;
    let Some(node) = render_node(sysfs_drm, &card.name) else {
        return Some(Ok("no 3D (the card has no render node)".to_string()));
    };
    Some(virtual_gpu::ask(kind, &dev_dri.join(&node)).map(|offer| offer.words(kind)).map_err(|e| format!("{node}: {e}")))
}

/// How the console is drawn on `card` under the kernel line's
/// `embra.kioskgpu`, in this image.
pub fn profile(card: Option<&Card>, knob: KioskGpu) -> Profile {
    profile_for(card, knob, cfg!(target_arch = "x86_64"))
}

/// [`profile`], with whether the image builds [`GPU_DRIVERS`] given.
fn profile_for(card: Option<&Card>, knob: KioskGpu, gpu_drivers_built: bool) -> Profile {
    if knob == KioskGpu::Off {
        return Profile::Software(Software::Asked);
    }
    let gl = card.filter(|_| gpu_drivers_built).and_then(|c| GPU_DRIVERS.iter().find(|(kernel, _)| *kernel == c.driver)).map(|(_, gl)| *gl);
    match gl {
        Some(gl) => Profile::Gpu(gl),
        None => Profile::Software(Software::NoDriver),
    }
}

/// A connector of a card, from sysfs (`card1-DP-1`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Connector {
    /// Its directory's name: `card1-DP-1`.
    name: String,
    /// Its `status` reads `connected`.
    connected: bool,
    /// Its `edid` holds the display's identification (a display that
    /// answered); empty for one that did not.
    edid: bool,
}

/// The connectors of `card` (its directories `card<N>-<connector>`), in
/// name order.
fn connectors(sysfs_drm: &Path, card: &str) -> Vec<Connector> {
    let prefix = format!("{card}-");
    let Ok(dir) = std::fs::read_dir(sysfs_drm) else { return Vec::new() };
    let mut list: Vec<Connector> = dir
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.starts_with(&prefix).then(|| {
                let path = entry.path();
                Connector {
                    connected: std::fs::read_to_string(path.join("status")).is_ok_and(|s| s.trim() == "connected"),
                    // Read, not stat'ed: sysfs gives a binary attribute's
                    // declared size whatever it holds.
                    edid: std::fs::read(path.join("edid")).is_ok_and(|b| !b.is_empty()),
                    name,
                }
            })
        })
        .collect();
    list.sort_by(|a, b| a.name.cmp(&b.name));
    list
}

/// The connectors of a card to switch off: those that report a display
/// connected without one having answered (no EDID), when another connector
/// of the same card has a display that did. Some machines' firmware holds a
/// connector's hot-plug signal with nothing on it (the GMKtec EVO-X2's
/// DP-1), and the console would take that connector and show nothing; a
/// display without an EDID alone on its card is kept, since a card with one
/// display has nothing else to show it on.
fn phantoms(connectors: &[Connector]) -> Vec<&str> {
    if !connectors.iter().any(|c| c.connected && c.edid) {
        return Vec::new();
    }
    connectors.iter().filter(|c| c.connected && !c.edid).map(|c| c.name.as_str()).collect()
}

/// Switches off the phantom connectors of `card` (see [`phantoms`]) by
/// writing `off` to their `status`, and returns their names for the log.
/// Never on a kernel line whose `video=` forces a connector: the operator's
/// word stands (`forced`). Best effort: a connector that cannot be written
/// keeps its state.
pub fn switch_off_phantoms(sysfs_drm: &Path, card: &str, forced: bool) -> Vec<String> {
    if forced {
        return Vec::new();
    }
    let list = connectors(sysfs_drm, card);
    phantoms(&list)
        .into_iter()
        .filter(|name| {
            std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(sysfs_drm.join(name).join("status"))
                .and_then(|mut status| std::io::Write::write_all(&mut status, b"off"))
                .is_ok()
        })
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn card(name: &str, driver: &str, listed: bool, display: bool) -> Card {
        Card { name: name.to_string(), driver: driver.to_string(), pci: None, listed, display }
    }

    /// libdrm's order is the directory's, each device at its first node, a
    /// device with a render node alone left out.
    #[test]
    fn the_cards_come_in_libdrm_order_each_device_at_its_first_node() {
        // card0's device is met first (its render node) and last (its card
        // node): the place of its first node is its place.
        let nodes: Vec<(String, String)> = [
            ("renderD129", "/sys/devices/pci0000:00/0000:00:02.0"),
            ("card1", "/sys/devices/pci0000:00/0000:c5:00.0"),
            ("renderD128", "/sys/devices/pci0000:00/0000:c5:00.0"),
            ("renderD130", "/sys/devices/pci0000:00/0000:03:00.0"),
            ("card0", "/sys/devices/pci0000:00/0000:00:02.0"),
        ]
        .iter()
        .map(|(n, d)| (n.to_string(), d.to_string()))
        .collect();
        assert_eq!(in_libdrm_order(&nodes), ["card0", "card1"], "card0's device came first by its render node");
        assert_eq!(card_number("card12"), Some(12));
        for name in ["card", "card1-DP-1", "renderD128", "cardx"] {
            assert_eq!(card_number(name), None, "{name}");
        }
    }

    /// cog's rule: the first listed card with a display; else the first card
    /// node by number with one; else the first listed card; else the first
    /// node.
    #[test]
    fn the_display_console_takes_the_card_cog_takes() {
        let integrated_without = card("card1", "i915", true, false);
        let discrete_with = card("card0", "amdgpu", true, true);
        let list = [integrated_without.clone(), discrete_with.clone()];
        assert_eq!(display_card(&list), Some(&discrete_with), "the card with a display, whatever its place");
        let both = [card("card1", "amdgpu", true, true), card("card0", "ast", true, true)];
        assert_eq!(display_card(&both).map(|c| c.name.as_str()), Some("card1"), "with two, libdrm's first");
        let hyperv = [card("card0", "hyperv_drm", false, true)];
        assert_eq!(display_card(&hyperv).map(|c| c.name.as_str()), Some("card0"), "a card libdrm leaves out, by its node");
        let none = [card("card2", "virtio-pci", false, false), card("card1", "bochs-drm", true, false)];
        assert_eq!(display_card(&none).map(|c| c.name.as_str()), Some("card1"), "no display: libdrm's first");
        let unlisted = [card("card3", "x", false, false), card("card2", "y", false, false)];
        assert_eq!(display_card(&unlisted).map(|c| c.name.as_str()), Some("card2"), "nothing listed: the first node");
        assert_eq!(display_card(&[]), None);
    }

    /// The GPU where the image has the card's GL and the line does not say
    /// `off`; software otherwise, with the reason.
    #[test]
    fn a_card_with_a_gpu_driver_is_drawn_on_the_gpu_unless_the_line_says_off() {
        let amd = card("card0", "amdgpu", true, true);
        let intel = card("card1", "i915", true, true);
        let lunar = card("card1", "xe", true, true);
        let rtx = card("card1", "nvidia", true, true);
        let bochs = card("card0", "bochs-drm", true, true);
        assert_eq!(profile_for(Some(&amd), KioskGpu::On, true), Profile::Gpu(Gl::Mesa("radeonsi")));
        assert_eq!(profile_for(Some(&intel), KioskGpu::On, true), Profile::Gpu(Gl::Mesa("iris")));
        assert_eq!(profile_for(Some(&lunar), KioskGpu::On, true), Profile::Gpu(Gl::Mesa("iris")));
        assert_eq!(profile_for(Some(&rtx), KioskGpu::On, true), Profile::Gpu(Gl::Nvidia));
        assert_eq!(profile_for(Some(&bochs), KioskGpu::On, true), Profile::Software(Software::NoDriver));
        assert_eq!(profile_for(Some(&amd), KioskGpu::Off, true), Profile::Software(Software::Asked));
        assert_eq!(profile_for(Some(&rtx), KioskGpu::Off, true), Profile::Software(Software::Asked));
        assert_eq!(profile_for(Some(&amd), KioskGpu::On, false), Profile::Software(Software::NoDriver), "an image without the drivers");
        assert_eq!(profile_for(None, KioskGpu::On, true), Profile::Software(Software::NoDriver));
        assert!(Profile::Gpu(Gl::Mesa("radeonsi")).words().contains("Mesa's radeonsi"));
        assert!(Profile::Gpu(Gl::Nvidia).words().contains("NVIDIA's driver"));
        assert!(Profile::Software(Software::FellBack).words().contains("30 s"));
    }

    /// The table names only GLs the x86_64 image is built with and checked
    /// for: Mesa's drivers of `assert_mesa_runtime`'s list, NVIDIA's EGL
    /// vendor file and GBM backend of `assert_gpu_modules`
    /// (scripts/lib/image-common.sh), and a kernel driver that the image's
    /// kernel builds or NVIDIA's recipe installs.
    #[test]
    fn the_gpu_table_names_the_gls_the_x86_64_image_is_held_to() {
        let script = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/lib/image-common.sh")).unwrap();
        let line = script.lines().find(|l| l.trim_start().starts_with("gallium=\"")).expect("assert_mesa_runtime's line of drivers");
        let gallium = line.split("gallium=\"").nth(1).and_then(|r| r.split('"').next()).expect("its Gallium list");
        let fragment = |name: &str| std::fs::read_to_string(format!("{}/../../buildroot/board/embraos/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        for (kernel, gl) in GPU_DRIVERS {
            match gl {
                Gl::Mesa(mesa) => assert!(gallium.split(',').any(|d| d == *mesa), "{kernel}'s {mesa} is not in the x86_64 image's Gallium drivers ({gallium})"),
                Gl::Nvidia => {
                    for file in ["usr/share/glvnd/egl_vendor.d/10_nvidia.json", "usr/lib/gbm/nvidia-drm_gbm.so", "extra/nvidia/nvidia.ko"] {
                        assert!(script.contains(file), "assert_gpu_modules does not hold the image to {file}");
                    }
                }
            }
        }
        // The kernel drivers: amdgpu by the x86_64 fragment, xe by the shared
        // one, i915 by the base configuration (it builds Intel's alone),
        // nvidia by its recipe.
        for (name, symbol) in [("linux-x86_64.fragment", "CONFIG_DRM_AMDGPU=y"), ("linux.fragment", "CONFIG_DRM_XE=m")] {
            assert!(fragment(name).lines().any(|l| l == symbol), "{name} lacks {symbol}");
        }
    }

    fn connector(name: &str, connected: bool, edid: bool) -> Connector {
        Connector { name: name.to_string(), connected, edid }
    }

    /// A connected connector without an EDID is a phantom only beside one
    /// whose display answered.
    #[test]
    fn a_connected_connector_without_an_edid_is_switched_off_beside_one_with_an_edid() {
        let evo = [connector("card0-DP-1", true, false), connector("card0-HDMI-A-1", true, true), connector("card0-DP-2", false, false)];
        assert_eq!(phantoms(&evo), ["card0-DP-1"]);
        let alone = [connector("card0-Virtual-1", true, false)];
        assert!(phantoms(&alone).is_empty(), "a display without an EDID alone on its card is kept");
        let answered = [connector("card0-DP-1", true, true), connector("card0-HDMI-A-1", true, true)];
        assert!(phantoms(&answered).is_empty());

        let root = std::env::temp_dir().join(format!("embrad-display-phantom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (name, status, edid) in [("card0-DP-1", "connected", &b""[..]), ("card0-HDMI-A-1", "connected", &b"\x00\xff\xff\xff\xff\xff\xff\x00"[..]), ("card1-DP-1", "connected", &b""[..])] {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), status).unwrap();
            std::fs::write(dir.join("edid"), edid).unwrap();
        }
        assert!(switch_off_phantoms(&root, "card0", true).is_empty(), "a video= option that forces a connector stands");
        assert_eq!(std::fs::read_to_string(root.join("card0-DP-1/status")).unwrap(), "connected");
        assert_eq!(switch_off_phantoms(&root, "card0", false), ["card0-DP-1"]);
        assert_eq!(std::fs::read_to_string(root.join("card0-DP-1/status")).unwrap(), "off");
        assert_eq!(std::fs::read_to_string(root.join("card1-DP-1/status")).unwrap(), "connected", "another card's connector is not touched");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The cards read from a stand-in `/dev/dri` and sysfs: driver, bus,
    /// PCI address and display from the links and files the kernel makes.
    #[cfg(unix)]
    #[test]
    fn a_card_is_read_from_its_device_links_and_its_connectors() {
        let root = std::env::temp_dir().join(format!("embrad-display-cards-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (dev, sys, devices) = (root.join("dev/dri"), root.join("sys/class/drm"), root.join("sys/devices"));
        let link = |target: &PathBuf, at: &PathBuf| {
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, at).unwrap();
        };
        std::fs::create_dir_all(&dev).unwrap();
        for (node, device, driver, bus) in [
            ("card0", "pci0000:00/0000:c5:00.0", "amdgpu", "pci"),
            ("renderD128", "pci0000:00/0000:c5:00.0", "amdgpu", "pci"),
            ("card1", "VMBUS:00/5620e0c7", "hyperv_drm", "vmbus"),
        ] {
            std::fs::write(dev.join(node), b"").unwrap();
            let device_dir = devices.join(device);
            std::fs::create_dir_all(&device_dir).unwrap();
            // The links dangle on purpose: only their names are read.
            if std::fs::symlink_metadata(device_dir.join("driver")).is_err() {
                link(&root.join("sys/bus").join(bus).join("drivers").join(driver), &device_dir.join("driver"));
                link(&root.join("sys/bus").join(bus), &device_dir.join("subsystem"));
            }
            link(&device_dir, &sys.join(node).join("device"));
        }
        for (name, status) in [("card0-HDMI-A-1", "connected"), ("card0-DP-1", "disconnected"), ("card1-Virtual-1", "connected")] {
            std::fs::create_dir_all(sys.join(name)).unwrap();
            std::fs::write(sys.join(name).join("status"), status).unwrap();
        }
        // The device's own list of its nodes, as sysfs has it.
        for node in ["card0", "renderD128"] {
            std::fs::create_dir_all(devices.join("pci0000:00/0000:c5:00.0/drm").join(node)).unwrap();
        }
        std::fs::create_dir_all(devices.join("VMBUS:00/5620e0c7/drm/card1")).unwrap();
        assert_eq!(render_node(&sys, "card0").as_deref(), Some("renderD128"));
        assert_eq!(render_node(&sys, "card1"), None, "Hyper-V's video has no render node");
        assert_eq!(render_node(&sys, "card9"), None);
        let mut list = cards(&dev, &sys);
        list.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(list.len(), 2, "{list:?}");
        assert_eq!((list[0].driver.as_str(), list[0].pci.as_deref(), list[0].listed, list[0].display), ("amdgpu", Some("0000:c5:00.0"), true, true));
        assert_eq!((list[1].driver.as_str(), list[1].pci.as_deref(), list[1].listed, list[1].display), ("hyperv_drm", None, false, true));
        assert_eq!(list[0].label(), "card0 (amdgpu, 0000:c5:00.0)");

        // A machine's own card is not asked. A virtual one is asked on its
        // render node: here a plain file, which refuses the request, and
        // without a render node there is nothing to ask.
        assert_eq!(asked(&dev, &sys, &list[0]), None);
        let mut virtio = list[0].clone();
        virtio.driver = "virtio-pci".to_string();
        let refused = asked(&dev, &sys, &virtio).expect("a virtio transport's card is asked").expect_err("a plain file is no DRM node");
        assert!(refused.starts_with("renderD128: "), "{refused}");
        let mut vmware = list[1].clone();
        vmware.driver = "vmwgfx".to_string();
        assert_eq!(asked(&dev, &sys, &vmware), Some(Ok("no 3D (the card has no render node)".to_string())));
        let _ = std::fs::remove_dir_all(&root);
    }
}
