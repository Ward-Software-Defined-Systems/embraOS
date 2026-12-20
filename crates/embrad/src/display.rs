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
//! A card with no connector drives no display, whatever is plugged in (a
//! compute card: NVIDIA's A2). Where the kernel lists cards and none of them
//! has one, there is nothing to show the console on, and the supervisor
//! registers none ([`no_card_has_a_connector`]). A card with a connector and
//! nothing on it keeps the console: a display can be plugged in later, and a
//! switch between the card and the display may report none.
//!
//! The console is drawn on the GPU when the card's kernel driver has a GL in
//! this image ([`GPU_DRIVERS`]: Mesa's for AMD's and Intel's GPUs and for a
//! virtual machine's own card, NVIDIA's own for NVIDIA's): cog's GLES
//! renderer on the card's own GL, and WebKit's web process on the GPU beside
//! it. Each profile names its EGL vendor and its GBM backend to the console
//! (the supervisor's `kiosk_gl_env`), so NVIDIA's libraries are never loaded
//! for another card and the software path is Mesa's on every card. Any other
//! card, and every card under `embra.kioskgpu=off`, is drawn in software,
//! Mesa's kms_swrast under cog's modeset renderer. A console on the GPU that
//! stops within its first seconds is drawn in software for the rest of the
//! boot ([`GPU_TRIAL`], the supervisor).
//!
//! A virtual machine's own card (virtio-gpu, VMware's SVGA) is asked what
//! the hypervisor lets it offer, on its render node
//! (`embra_boot::virtual_gpu`): its kernel driver binds with 3D switched on
//! and with it off alike. The card is known by the driver of its device and
//! has to name its own DRM driver before it is asked. The answer is logged
//! and put on record with the card ([`asked`]), and it decides how such a
//! card is drawn: through the host's GPU where the card offers OpenGL, in
//! software where it offers none or could not be asked. Mesa's own drivers
//! refuse such a card for the same reason, and its loader would then draw
//! in software under the GPU's profile without a word.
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
/// each with that GL, by the name sysfs gives the driver of the card's
/// device: radeonsi on AMD's GPUs, iris on Intel's from Broadwell on, under
/// i915 and under xe (an older Intel GPU has no driver here, and Mesa draws
/// it on llvmpipe under the same renderer), NVIDIA's on NVIDIA's
/// (nvidia-drm's card hangs on the PCI device that nvidia drives; both images
/// carry its libraries, `package/embra-nvidia`), and for a
/// virtual machine's own card virgl on a virtio-gpu (its DRM device hangs on
/// its transport's: `virtio-pci`, `virtio-mmio`) and svga on VMware's. A
/// virtual machine's card is drawn with its GL only where the card says the
/// hypervisor offers one ([`profile`]). `buildroot/external.mk` and the
/// defconfigs build Mesa's drivers for both architectures, and
/// `assert_mesa_runtime` and `assert_gpu_modules` hold the image to them
/// (guard `the_gpu_table_names_the_gls_the_image_is_held_to`).
pub const GPU_DRIVERS: &[(&str, Gl)] = &[
    ("amdgpu", Gl::Mesa("radeonsi")),
    ("i915", Gl::Mesa("iris")),
    ("xe", Gl::Mesa("iris")),
    ("nvidia", Gl::Nvidia),
    ("virtio-pci", Gl::Mesa("virgl")),
    ("virtio-mmio", Gl::Mesa("virgl")),
    ("vmwgfx", Gl::Mesa("svga")),
];

/// The words cog's GLES renderer says its GL after, once, in the launcher's
/// log (`buildroot/patches/cog/0014`); the image check looks for them in the
/// built launcher (`assert_display_console_launcher`).
pub const RENDERER_WORDS: &str = "the GLES renderer draws with ";

/// The GL a launcher's log says the console is drawn with: what follows
/// [`RENDERER_WORDS`] on the last line that has them (`virgl (LLVMPIPE …)
/// (Mesa; OpenGL ES 3.2 …)`), or nothing while the renderer has not said it.
pub fn renderer_said(log: &str) -> Option<String> {
    log.lines().rev().find_map(|line| line.split_once(RENDERER_WORDS)).map(|(_, said)| said.trim().to_string()).filter(|said| !said.is_empty())
}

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
    /// Whether it has a connector at all, connected or not: a card without
    /// one drives no display (a compute card such as NVIDIA's A2).
    pub outputs: bool,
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
    /// No card, or the image has no GL for the card's kernel driver.
    NoDriver,
    /// A virtual machine's own card whose hypervisor gives it no 3D.
    NoThreeD,
    /// A virtual machine's own card whose hypervisor gives it Vulkan and no
    /// OpenGL: Vulkan runs a model and draws no console.
    VulkanAlone,
    /// A virtual machine's own card that could not be asked what it offers.
    NotAsked,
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
            Profile::Software(Software::NoThreeD) => "drawn in software (the hypervisor gives this card no 3D)".to_string(),
            Profile::Software(Software::VulkanAlone) => "drawn in software (the hypervisor gives this card Vulkan and no OpenGL)".to_string(),
            Profile::Software(Software::NotAsked) => "drawn in software (the card could not be asked what it offers)".to_string(),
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
    let list = connectors(sysfs_drm, name);
    let display = list.iter().any(|c| c.connected);
    Card { name: name.to_string(), driver, pci, listed: LIBDRM_BUSES.contains(&bus.as_str()), display, outputs: !list.is_empty() }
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

/// Whether the kernel lists cards and none of them has a connector: there is
/// nothing to show the display console on, and none is registered. A card
/// with a connector keeps it, whatever is on the connector; a list that could
/// not be read (no card) keeps it too.
pub fn no_card_has_a_connector(cards: &[Card]) -> bool {
    !cards.is_empty() && cards.iter().all(|c| !c.outputs)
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

/// The question a virtual machine's own card is asked
/// (`embra_boot::virtual_gpu::ask`); a test has one of its own.
pub type Ask = fn(virtual_gpu::Kind, &Path) -> std::io::Result<virtual_gpu::Offer>;

/// What a virtual machine's own card answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    /// What it offers its guest, and that in words (`OpenGL through virgl
    /// and no Vulkan`).
    Offers(virtual_gpu::Offer, String),
    /// It could not be asked: its node and the reason.
    Failed(String),
}

/// What a virtual machine's own card offers its guest, asked of the card on
/// its render node; a card without a render node offers no 3D. `None` for
/// any other card: a machine's own card is not asked.
pub fn asked(dev_dri: &Path, sysfs_drm: &Path, card: &Card, ask: Ask) -> Option<Asked> {
    let kind = virtual_gpu::Kind::of_driver(&card.driver)?;
    let Some(node) = render_node(sysfs_drm, &card.name) else {
        return Some(Asked::Offers(virtual_gpu::Offer::default(), "no 3D (the card has no render node)".to_string()));
    };
    Some(match ask(kind, &dev_dri.join(&node)) {
        Ok(offer) => Asked::Offers(offer, offer.words(kind)),
        Err(e) => Asked::Failed(format!("{node}: {e}")),
    })
}

/// How the console is drawn on `card` under the kernel line's
/// `embra.kioskgpu`, in this image; `asked` is what a virtual machine's own
/// card answered ([`asked`]).
pub fn profile(card: Option<&Card>, knob: KioskGpu, asked: Option<&Asked>) -> Profile {
    if knob == KioskGpu::Off {
        return Profile::Software(Software::Asked);
    }
    let Some(card) = card else { return Profile::Software(Software::NoDriver) };
    let Some(gl) = GPU_DRIVERS.iter().find(|(kernel, _)| *kernel == card.driver).map(|(_, gl)| *gl) else { return Profile::Software(Software::NoDriver) };
    // A virtual machine's own card: its GL only where the card offers one.
    if virtual_gpu::Kind::of_driver(&card.driver).is_some() {
        return match asked {
            Some(Asked::Offers(offer, _)) if offer.gl => Profile::Gpu(gl),
            Some(Asked::Offers(offer, _)) if offer.vulkan => Profile::Software(Software::VulkanAlone),
            Some(Asked::Offers(..)) => Profile::Software(Software::NoThreeD),
            Some(Asked::Failed(_)) | None => Profile::Software(Software::NotAsked),
        };
    }
    Profile::Gpu(gl)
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
        Card { name: name.to_string(), driver: driver.to_string(), pci: None, listed, display, outputs: true }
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

    /// The console is left out only where cards are listed and none of them
    /// has a connector: a card with a connector and nothing on it keeps it,
    /// beside a compute card or alone, and so does a list that is empty.
    #[test]
    fn no_display_console_is_wanted_where_no_card_has_a_connector() {
        let compute = Card { outputs: false, ..card("card0", "nvidia", true, false) };
        assert!(no_card_has_a_connector(std::slice::from_ref(&compute)), "a compute card alone");
        let second = Card { name: "card1".to_string(), ..compute.clone() };
        assert!(no_card_has_a_connector(&[compute.clone(), second]), "two compute cards");
        let nothing_on_it = card("card1", "i915", true, false);
        assert!(!no_card_has_a_connector(&[compute, nothing_on_it.clone()]), "beside a card with a connector");
        assert!(!no_card_has_a_connector(&[nothing_on_it]), "a connector with nothing on it");
        assert!(!no_card_has_a_connector(&[]), "no card read");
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
        assert_eq!(profile(Some(&amd), KioskGpu::On, None), Profile::Gpu(Gl::Mesa("radeonsi")));
        assert_eq!(profile(Some(&intel), KioskGpu::On, None), Profile::Gpu(Gl::Mesa("iris")));
        assert_eq!(profile(Some(&lunar), KioskGpu::On, None), Profile::Gpu(Gl::Mesa("iris")));
        assert_eq!(profile(Some(&rtx), KioskGpu::On, None), Profile::Gpu(Gl::Nvidia));
        assert_eq!(profile(Some(&bochs), KioskGpu::On, None), Profile::Software(Software::NoDriver));
        assert_eq!(profile(Some(&amd), KioskGpu::Off, None), Profile::Software(Software::Asked));
        assert_eq!(profile(Some(&rtx), KioskGpu::Off, None), Profile::Software(Software::Asked));
        assert_eq!(profile(None, KioskGpu::On, None), Profile::Software(Software::NoDriver));
        assert!(Profile::Gpu(Gl::Mesa("radeonsi")).words().contains("Mesa's radeonsi"));
        assert!(Profile::Gpu(Gl::Nvidia).words().contains("NVIDIA's driver"));
        assert!(Profile::Software(Software::FellBack).words().contains("30 s"));
    }

    /// A virtual machine's own card is drawn through the host's GPU only
    /// where it says the hypervisor offers OpenGL: with no 3D, with Vulkan
    /// alone, when it could not be asked and when nobody asked it, it is
    /// drawn in software, each with its reason; `embra.kioskgpu=off` comes
    /// first; and what a machine's own card would have answered is not read.
    #[test]
    fn a_virtual_machines_card_is_drawn_through_the_hosts_gpu_only_where_it_offers_opengl() {
        use virtual_gpu::Offer;
        let offers = |gl, vulkan| Asked::Offers(Offer { gl, vulkan }, String::new());
        for (driver, mesa) in [("virtio-pci", "virgl"), ("virtio-mmio", "virgl"), ("vmwgfx", "svga")] {
            let vm = card("card0", driver, true, true);
            let drawn = |asked: Option<&Asked>| profile(Some(&vm), KioskGpu::On, asked);
            assert_eq!(drawn(Some(&offers(true, false))), Profile::Gpu(Gl::Mesa(mesa)), "{driver}");
            assert_eq!(drawn(Some(&offers(true, true))), Profile::Gpu(Gl::Mesa(mesa)), "{driver}");
            assert_eq!(drawn(Some(&offers(false, false))), Profile::Software(Software::NoThreeD), "{driver}");
            assert_eq!(drawn(Some(&offers(false, true))), Profile::Software(Software::VulkanAlone), "{driver}: Vulkan draws no console");
            assert_eq!(drawn(Some(&Asked::Failed("renderD128: refused".into()))), Profile::Software(Software::NotAsked), "{driver}");
            assert_eq!(drawn(None), Profile::Software(Software::NotAsked), "{driver}");
            assert_eq!(profile(Some(&vm), KioskGpu::Off, Some(&offers(true, false))), Profile::Software(Software::Asked), "{driver}");
        }
        // A machine's own card is not asked, and an answer is not read for it.
        let amd = card("card0", "amdgpu", true, true);
        assert_eq!(profile(Some(&amd), KioskGpu::On, Some(&offers(false, false))), Profile::Gpu(Gl::Mesa("radeonsi")));
        // Every row of a virtual card is one the questions know, and no other row is.
        for (driver, _) in GPU_DRIVERS {
            let virtual_card = matches!(*driver, "virtio-pci" | "virtio-mmio" | "vmwgfx");
            assert_eq!(virtual_gpu::Kind::of_driver(driver).is_some(), virtual_card, "{driver}");
        }
        assert!(Profile::Software(Software::NoThreeD).words().contains("the hypervisor gives this card no 3D"));
        assert!(Profile::Software(Software::VulkanAlone).words().contains("the hypervisor gives this card Vulkan and no OpenGL"));
        assert!(Profile::Software(Software::NotAsked).words().contains("could not be asked"));
        assert!(Profile::Gpu(Gl::Mesa("virgl")).words().contains("Mesa's virgl"));
    }

    /// The questions are asked of the card's render node, with the kind its
    /// driver names; a card without a render node offers no 3D without being
    /// asked; a refusal is said with the node; a machine's own card is not
    /// asked.
    #[cfg(unix)]
    #[test]
    fn a_virtual_card_is_asked_on_its_render_node_and_a_machines_own_is_not() {
        use virtual_gpu::{Kind, Offer};
        let root = std::env::temp_dir().join(format!("embrad-display-asked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (dev, sys) = (root.join("dev/dri"), root.join("sys/class/drm"));
        let device = root.join("sys/devices/pci0000:00/0000:00:03.0");
        for node in ["card0", "renderD129"] {
            std::fs::create_dir_all(device.join("drm").join(node)).unwrap();
            std::fs::create_dir_all(sys.join(node)).unwrap();
            std::os::unix::fs::symlink(&device, sys.join(node).join("device")).unwrap();
        }
        fn virgl(kind: Kind, node: &Path) -> std::io::Result<Offer> {
            assert_eq!(kind, Kind::VirtioGpu);
            assert!(node.ends_with("dev/dri/renderD129"), "{}", node.display());
            Ok(Offer { gl: true, vulkan: false })
        }
        fn refuses(_: Kind, _: &Path) -> std::io::Result<Offer> {
            Err(std::io::Error::other("refused"))
        }
        fn never(_: Kind, _: &Path) -> std::io::Result<Offer> {
            panic!("this card is not asked")
        }
        let virtio = card("card0", "virtio-pci", true, true);
        assert_eq!(asked(&dev, &sys, &virtio, virgl), Some(Asked::Offers(Offer { gl: true, vulkan: false }, "OpenGL through virgl and no Vulkan".to_string())));
        assert_eq!(asked(&dev, &sys, &virtio, refuses), Some(Asked::Failed("renderD129: refused".to_string())));
        assert_eq!(asked(&dev, &sys, &card("card0", "amdgpu", true, true), never), None);
        assert_eq!(asked(&dev, &sys, &card("card0", "simple-framebuffer", true, true), never), None);
        std::fs::remove_dir_all(device.join("drm").join("renderD129")).unwrap();
        assert_eq!(asked(&dev, &sys, &virtio, never), Some(Asked::Offers(Offer::default(), "no 3D (the card has no render node)".to_string())));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The table names only GLs the image is built with and checked for:
    /// Mesa's drivers of `assert_mesa_runtime`'s list, which is one for both
    /// architectures, NVIDIA's EGL vendor file and GBM backend of
    /// `assert_gpu_modules` (scripts/lib/image-common.sh), and a kernel
    /// driver that a fragment builds, the base configuration has or
    /// NVIDIA's recipe installs.
    #[test]
    fn the_gpu_table_names_the_gls_the_image_is_held_to() {
        let script = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/lib/image-common.sh")).unwrap();
        let line = script.lines().find(|l| l.trim_start().starts_with("gallium=\"")).expect("assert_mesa_runtime's line of drivers");
        let gallium = line.split("gallium=\"").nth(1).and_then(|r| r.split('"').next()).expect("its Gallium list");
        let fragment = |name: &str| std::fs::read_to_string(format!("{}/../../buildroot/board/embraos/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        for (kernel, gl) in GPU_DRIVERS {
            match gl {
                Gl::Mesa(mesa) => assert!(gallium.split(',').any(|d| d == *mesa), "{kernel}'s {mesa} is not in the image's Gallium drivers ({gallium})"),
                Gl::Nvidia => {
                    for file in ["usr/share/glvnd/egl_vendor.d/10_nvidia.json", "usr/lib/gbm/nvidia-drm_gbm.so", "extra/nvidia/nvidia.ko"] {
                        assert!(script.contains(file), "assert_gpu_modules does not hold the image to {file}");
                    }
                }
            }
        }
        // The kernel drivers: amdgpu by each architecture's own fragment, xe,
        // vmwgfx and virtio-gpu by the shared one, i915 by the x86_64 base
        // configuration (it builds Intel's alone), nvidia by its recipe.
        for (name, symbol) in [
            ("linux-x86_64.fragment", "CONFIG_DRM_AMDGPU=y"),
            ("linux-aarch64.fragment", "CONFIG_DRM_AMDGPU=m"),
            ("linux.fragment", "CONFIG_DRM_XE=m"),
            ("linux.fragment", "CONFIG_DRM_VMWGFX=m"),
            ("linux.fragment", "CONFIG_DRM_VIRTIO_GPU=y"),
        ] {
            assert!(fragment(name).lines().any(|l| l == symbol), "{name} lacks {symbol}");
        }
        // Every row's driver is one of those, or the two this guard names as
        // built elsewhere.
        for (kernel, _) in GPU_DRIVERS {
            assert!(matches!(*kernel, "amdgpu" | "xe" | "vmwgfx" | "virtio-pci" | "virtio-mmio" | "i915" | "nvidia"), "{kernel}: which fragment or recipe builds its kernel driver?");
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
        // render node with the questions themselves: here a plain file, which
        // refuses the request, and without a render node there is nothing to
        // ask.
        assert_eq!(asked(&dev, &sys, &list[0], virtual_gpu::ask), None);
        let mut virtio = list[0].clone();
        virtio.driver = "virtio-pci".to_string();
        match asked(&dev, &sys, &virtio, virtual_gpu::ask) {
            Some(Asked::Failed(refused)) => assert!(refused.starts_with("renderD128: "), "{refused}"),
            other => panic!("a plain file is no DRM node: {other:?}"),
        }
        let mut vmware = list[1].clone();
        vmware.driver = "vmwgfx".to_string();
        assert_eq!(asked(&dev, &sys, &vmware, virtual_gpu::ask), Some(Asked::Offers(virtual_gpu::Offer::default(), "no 3D (the card has no render node)".to_string())));
        let _ = std::fs::remove_dir_all(&root);
    }
}
