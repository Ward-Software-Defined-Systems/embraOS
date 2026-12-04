//! The GPU modules (`embra_boot::gpu`): loaded at a normal boot, before the
//! display console looks for a card.
//!
//! [`start`] reads the build's list of the GPU modules' device patterns,
//! finds the display controllers of the machine (PCI devices of class 03)
//! that no driver has taken and one asks for (an Intel GPU i915 drives is
//! also on xe's list), and starts each module's first load, without
//! waiting: the network and the clock come up meanwhile. vmwgfx is loaded
//! only on a machine its driver calls supported
//! (`embra_boot::gpu::vmwgfx_supported`): elsewhere its device keeps the
//! firmware's framebuffer. A module's loads
//! run one after another (NVIDIA's `nvidia_uvm` after `nvidia_drm`, both of
//! which load `nvidia`: two loads of one module at once would see each
//! other's failure as `EBUSY`), and none after one that failed. [`settle`], just before the
//! services are registered, waits until every `modprobe` has ended and every
//! such device has a DRM card, or until `embra_boot::gpu::SETTLE` from the
//! start, and then makes the device nodes NVIDIA's modules want, root's alone
//! (`0600`). A device whose module did not load keeps the card the firmware
//! gave it, or none, and the display console finds what there is. A load
//! still running when the wait ends is left to the reaper.
//!
//! The machine is behind [`Host`]. Nothing here unwraps or indexes: a panic
//! on PID 1 halts the machine.

use embra_boot::gpu::{Machine, Node};
use embra_boot::BootMode;
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Whether this boot loads the GPU modules: a normal boot of PID 1 without
/// `embra.gpu=0`. A maintenance boot (an update, a backup, a restore, the
/// installer) draws no display console and loads none.
pub fn loads_at_this_boot(pid_is_1: bool, mode: BootMode, gpu_modules: bool) -> bool {
    pid_is_1 && mode == BootMode::Normal && gpu_modules
}

/// What the loader needs of the machine.
pub trait Host {
    /// The build's list of the GPU modules' device patterns (`gpu.alias`);
    /// empty when the image carries none.
    fn aliases(&mut self) -> String;
    /// The PCI devices: their address and their `modalias`.
    fn pci_devices(&mut self) -> Vec<(String, String)>;
    /// Whether a driver has taken a PCI device (`<device>/driver`).
    fn has_driver(&mut self, address: &str) -> bool;
    /// Whether a pattern of the list matches a device (`fnmatch`).
    fn pattern_matches(&self, pattern: &str, modalias: &str) -> bool;
    /// The machine as vmwgfx's own test of it reads: the architecture, and
    /// on x86 the hypervisor's name.
    fn machine(&mut self) -> Machine;
    /// `modprobe <words>`, started and not waited for: a handle.
    fn start_modprobe(&mut self, words: &[String]) -> Option<u32>;
    /// Whether a started `modprobe` has ended, and how: `None` while it
    /// runs, the first line it wrote when it failed.
    fn modprobe_done(&mut self, handle: u32) -> Option<Result<(), String>>;
    /// A `modprobe` still running when the wait ends, left to the reaper.
    fn leave(&mut self, handle: u32);
    /// Whether a PCI device has a DRM card (`<device>/drm/card*`).
    fn has_card(&mut self, address: &str) -> bool;
    /// The kernel's list of devices (`/proc/devices`).
    fn proc_devices(&mut self) -> String;
    /// The minors NVIDIA's module gave its GPUs.
    fn nvidia_minors(&mut self) -> Vec<u32>;
    /// Makes a character device node, root's alone; true when it is there.
    fn make_node(&mut self, node: &Node) -> bool;
    fn now(&self) -> Instant;
    fn sleep(&self, span: Duration);
}

/// The loads started at a boot, and what they are waited for.
pub struct Loading {
    started: Instant,
    /// A module's loads, one after another.
    queues: Vec<Queue>,
    /// The display controllers a module was loaded for.
    devices: Vec<String>,
    outcome: Outcome,
}

/// One module's loads ([`embra_boot::gpu::loads`]): the one running, what
/// was asked and its handle, and the ones still to start.
struct Queue {
    running: Option<(String, u32)>,
    next: VecDeque<Vec<String>>,
}

/// What became of the loads.
#[derive(Debug, Default)]
struct Outcome {
    failed: Vec<String>,
    not_started: Vec<String>,
}

impl Queue {
    /// The queue's next load started, if there is one; one that cannot be
    /// started fails, and the rest are not started.
    fn start_next(&mut self, host: &mut dyn Host, outcome: &mut Outcome) {
        let Some(words) = self.next.pop_front() else { return };
        let what = words.join(" ");
        match host.start_modprobe(&words) {
            Some(handle) => self.running = Some((what, handle)),
            None => {
                warn!("modprobe {what} could not be started");
                outcome.failed.push(what);
                self.drop_rest(outcome);
            }
        }
    }

    /// The loads not started after one that failed.
    fn drop_rest(&mut self, outcome: &mut Outcome) {
        for words in self.next.drain(..) {
            let what = words.join(" ");
            warn!("modprobe {what} not started: the load before it failed");
            outcome.not_started.push(what);
        }
    }
}

/// VMware's driver, the one module of the list that is not loaded on every
/// machine whose device asks for it.
const VMWGFX: &str = "vmwgfx";

/// How long a device's card is waited for once every `modprobe` has ended:
/// a module probes its devices as it loads, so a card that is not there by
/// then has failed, and the boot does not wait out [`embra_boot::gpu::SETTLE`] for it.
const CARD_GRACE: Duration = Duration::from_secs(3);

/// The loads for the display controllers the list names, started.
pub fn start(host: &mut dyn Host) -> Option<Loading> {
    let aliases = host.aliases();
    if aliases.trim().is_empty() {
        return None;
    }
    let (mut modules, mut devices): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for (address, modalias) in host.pci_devices() {
        if !embra_boot::gpu::is_display(&modalias) || host.has_driver(&address) {
            continue;
        }
        let wanted = embra_boot::wifi::modules_for(&aliases, &modalias, |p, m| host.pattern_matches(p, m));
        if wanted.is_empty() {
            continue;
        }
        // VMware's device asks for vmwgfx and for nothing else.
        if wanted.iter().any(|module| module == VMWGFX) && !embra_boot::gpu::vmwgfx_supported(&host.machine(), &modalias) {
            info!("GPU {address}: {VMWGFX} is not loaded: its driver supports VMware's own hypervisor and, on arm64, VMware's SVGA3 device; the display keeps the firmware's framebuffer");
            continue;
        }
        info!("GPU {address}: module {}", wanted.join(", "));
        devices.push(address);
        for module in wanted {
            if !modules.contains(&module) {
                modules.push(module);
            }
        }
    }
    if modules.is_empty() {
        return None;
    }
    let started = host.now();
    let mut outcome = Outcome::default();
    let queues = modules
        .iter()
        .map(|module| {
            let mut queue = Queue { running: None, next: embra_boot::gpu::loads(module).into() };
            queue.start_next(host, &mut outcome);
            queue
        })
        .collect();
    Some(Loading { started, queues, devices, outcome })
}

/// What [`settle`] found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// The loads that failed.
    pub failed: Vec<String>,
    /// The loads not started: after one that failed, or past the bound.
    pub not_started: Vec<String>,
    /// The display controllers that have no card.
    pub without_card: Vec<String>,
    /// The NVIDIA device nodes made.
    pub nodes: usize,
}

/// Waits for the loads and their cards, at most until
/// `embra_boot::gpu::SETTLE` from their start, and makes NVIDIA's nodes.
pub fn settle(host: &mut dyn Host, mut loading: Loading) -> Settled {
    let deadline = loading.started + embra_boot::gpu::SETTLE;
    let mut outcome = std::mem::take(&mut loading.outcome);
    let mut all_ended_at: Option<Instant> = None;
    loop {
        for queue in &mut loading.queues {
            let Some((what, handle)) = queue.running.clone() else { continue };
            match host.modprobe_done(handle) {
                None => {}
                Some(Ok(())) => {
                    queue.running = None;
                    queue.start_next(host, &mut outcome);
                }
                Some(Err(said)) => {
                    warn!("modprobe {what} failed: {said}");
                    queue.running = None;
                    outcome.failed.push(what);
                    queue.drop_rest(&mut outcome);
                }
            }
        }
        let running = loading.queues.iter().filter(|q| q.running.is_some()).count();
        let now = host.now();
        let without_card: Vec<String> = loading.devices.iter().filter(|a| !host.has_card(a)).cloned().collect();
        if running == 0 {
            let ended = *all_ended_at.get_or_insert(now);
            if without_card.is_empty() || now.saturating_duration_since(ended) >= CARD_GRACE {
                break;
            }
        }
        if now >= deadline {
            warn!("the GPU modules did not settle within {} s: {running} still loading", embra_boot::gpu::SETTLE.as_secs());
            for queue in &mut loading.queues {
                if let Some((_, handle)) = queue.running.take() {
                    host.leave(handle);
                }
                for words in queue.next.drain(..) {
                    outcome.not_started.push(words.join(" "));
                }
            }
            break;
        }
        host.sleep(Duration::from_millis(100));
    }
    let without_card: Vec<String> = loading.devices.iter().filter(|a| !host.has_card(a)).cloned().collect();
    for address in &without_card {
        warn!("GPU {address}: no card after its module's load");
    }
    let minors = host.nvidia_minors();
    let devices = host.proc_devices();
    let nodes = embra_boot::gpu::nvidia_nodes(&devices, &minors).iter().filter(|n| host.make_node(n)).count();
    if nodes > 0 {
        info!("NVIDIA: {nodes} device nodes for {} GPU(s)", minors.len());
    }
    Settled { failed: outcome.failed, not_started: outcome.not_started, without_card, nodes }
}

/// This machine.
pub struct ThisMachine {
    children: Vec<(u32, std::process::Child)>,
}

impl ThisMachine {
    pub fn new() -> Self {
        ThisMachine { children: Vec::new() }
    }

    /// The child dropped, which neither kills it nor waits for it, and its
    /// pid off the helpers' list: an exit not collected here is the reaper's.
    fn forget(&mut self, handle: u32) {
        self.children.retain(|(id, _)| *id != handle);
        crate::net::helpers().retain(|p| *p != handle);
    }
}

const MODPROBE: &str = "/sbin/modprobe";

/// This machine, for vmwgfx's rule: on x86 the hypervisor's name, read from
/// CPUID as the kernel reads it (leaf 1's hypervisor bit, then leaf
/// 0x4000_0000), and none on a machine that runs under no hypervisor.
#[cfg(target_arch = "x86_64")]
fn this_machine() -> Machine {
    use std::arch::x86_64::__cpuid;
    const HYPERVISOR_BIT: u32 = 1 << 31;
    Machine::X86((__cpuid(1).ecx & HYPERVISOR_BIT != 0).then(|| {
        let leaf = __cpuid(0x4000_0000);
        embra_boot::gpu::hypervisor_name(leaf.ebx, leaf.ecx, leaf.edx)
    }))
}

#[cfg(target_arch = "aarch64")]
fn this_machine() -> Machine {
    Machine::Arm64
}

impl Host for ThisMachine {
    fn aliases(&mut self) -> String {
        std::fs::read_to_string(embra_boot::gpu::ALIAS_PATH).unwrap_or_default()
    }

    fn pci_devices(&mut self) -> Vec<(String, String)> {
        let Ok(dir) = std::fs::read_dir("/sys/bus/pci/devices") else { return Vec::new() };
        dir.flatten()
            .filter_map(|d| {
                let modalias = std::fs::read_to_string(d.path().join("modalias")).ok()?.trim().to_string();
                Some((d.file_name().to_string_lossy().into_owned(), modalias))
            })
            .collect()
    }

    fn pattern_matches(&self, pattern: &str, modalias: &str) -> bool {
        let (Ok(pattern), Ok(modalias)) = (std::ffi::CString::new(pattern), std::ffi::CString::new(modalias)) else {
            return false;
        };
        // SAFETY: two NUL-terminated strings that live across the call.
        unsafe { libc::fnmatch(pattern.as_ptr(), modalias.as_ptr(), 0) == 0 }
    }

    fn machine(&mut self) -> Machine {
        this_machine()
    }

    /// Started with the helpers' lock held and its pid on their list, as a
    /// Wi-Fi driver's load is (`net::helpers`): the reaper leaves its exit
    /// for [`Host::modprobe_done`] to collect.
    fn start_modprobe(&mut self, words: &[String]) -> Option<u32> {
        use std::process::{Command, Stdio};
        let mut list = crate::net::helpers();
        let child = Command::new(MODPROBE).args(words).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().ok()?;
        let id = child.id();
        list.push(id);
        self.children.push((id, child));
        Some(id)
    }

    fn modprobe_done(&mut self, handle: u32) -> Option<Result<(), String>> {
        use std::io::Read;
        let at = self.children.iter().position(|(id, _)| *id == handle);
        let Some((_, child)) = at.and_then(|at| self.children.get_mut(at)) else {
            return Some(Err("no longer this process's to wait for".to_string()));
        };
        let done = match child.try_wait() {
            Ok(None) => return None,
            Ok(Some(status)) if status.success() => Ok(()),
            Ok(Some(status)) => {
                // modprobe has ended: its pipe holds what it wrote, and no more.
                let mut said = String::new();
                if let Some(err) = child.stderr.as_mut() {
                    let _ = err.take(4096).read_to_string(&mut said);
                }
                let first = said.lines().next().unwrap_or("").trim().to_string();
                Err(if first.is_empty() { status.to_string() } else { first })
            }
            Err(e) => Err(e.to_string()),
        };
        self.forget(handle);
        Some(done)
    }

    fn leave(&mut self, handle: u32) {
        self.forget(handle);
    }

    fn has_driver(&mut self, address: &str) -> bool {
        std::path::Path::new(&format!("/sys/bus/pci/devices/{address}/driver")).exists()
    }

    fn has_card(&mut self, address: &str) -> bool {
        std::fs::read_dir(format!("/sys/bus/pci/devices/{address}/drm"))
            .is_ok_and(|d| d.flatten().any(|e| e.file_name().to_string_lossy().starts_with("card")))
    }

    fn proc_devices(&mut self) -> String {
        std::fs::read_to_string("/proc/devices").unwrap_or_default()
    }

    fn nvidia_minors(&mut self) -> Vec<u32> {
        let Ok(dir) = std::fs::read_dir("/proc/driver/nvidia/gpus") else { return Vec::new() };
        let mut minors: Vec<u32> = dir
            .flatten()
            .filter_map(|g| std::fs::read_to_string(g.path().join("information")).ok())
            .filter_map(|text| embra_boot::gpu::device_minor(&text))
            .collect();
        minors.sort_unstable();
        minors
    }

    fn make_node(&mut self, node: &Node) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let path = std::path::Path::new(&node.path);
        if !path.exists() {
            let Ok(c) = std::ffi::CString::new(node.path.as_str()) else { return false };
            // SAFETY: a NUL-terminated path that lives across the call.
            let made = unsafe { libc::mknod(c.as_ptr(), libc::S_IFCHR | 0o600, libc::makedev(node.major, node.minor)) };
            if made != 0 {
                warn!("{}: mknod failed: {}", node.path, std::io::Error::last_os_error());
                return false;
            }
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).is_ok()
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, span: Duration) {
        std::thread::sleep(span);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// A machine in a test: devices, the list, `modprobe`s that end at a
    /// given tick, cards that appear with their module, and a clock that
    /// moves 100 ms a sleep.
    struct Fake {
        aliases: String,
        devices: Vec<(String, String)>,
        /// Each load: the tick it ends at and whether it succeeds.
        ends: Vec<(String, u64, bool)>,
        started: Vec<String>,
        left: Vec<String>,
        /// The device and the load that makes its card.
        cards: Vec<(String, String)>,
        /// The devices a driver took at boot.
        bound: Vec<String>,
        tick: Cell<u64>,
        start: Instant,
        proc_devices: String,
        minors: Vec<u32>,
        made: Vec<Node>,
        machine: Machine,
    }

    impl Fake {
        fn new(aliases: &str, devices: &[(&str, &str)]) -> Self {
            Fake {
                aliases: aliases.into(),
                devices: devices.iter().map(|(a, m)| (a.to_string(), m.to_string())).collect(),
                ends: Vec::new(),
                started: Vec::new(),
                left: Vec::new(),
                cards: Vec::new(),
                bound: Vec::new(),
                tick: Cell::new(0),
                start: Instant::now(),
                proc_devices: String::new(),
                minors: Vec::new(),
                made: Vec::new(),
                machine: Machine::X86(None),
            }
        }
        fn ended(&self, what: &str) -> Option<bool> {
            let (_, at, ok) = self.ends.iter().find(|(w, _, _)| w == what)?;
            (self.tick.get() >= *at).then_some(*ok)
        }
    }

    impl Host for Fake {
        fn aliases(&mut self) -> String {
            self.aliases.clone()
        }
        fn pci_devices(&mut self) -> Vec<(String, String)> {
            self.devices.clone()
        }
        fn pattern_matches(&self, pattern: &str, modalias: &str) -> bool {
            // Enough for these patterns: a prefix before the first `*`.
            modalias.starts_with(pattern.split('*').next().unwrap_or(""))
        }
        fn machine(&mut self) -> Machine {
            self.machine.clone()
        }
        fn start_modprobe(&mut self, words: &[String]) -> Option<u32> {
            self.started.push(words.join(" "));
            Some(self.started.len() as u32 - 1)
        }
        fn modprobe_done(&mut self, handle: u32) -> Option<Result<(), String>> {
            let what = self.started.get(handle as usize)?.clone();
            // A load the test gave no end to has ended, and well.
            let ended = self.ended(&what).or_else(|| (!self.ends.iter().any(|(w, _, _)| *w == what)).then_some(true));
            ended.map(|ok| if ok { Ok(()) } else { Err(format!("modprobe: ERROR: could not insert '{what}'")) })
        }
        fn leave(&mut self, handle: u32) {
            if let Some(what) = self.started.get(handle as usize) {
                self.left.push(what.clone());
            }
        }
        fn has_driver(&mut self, address: &str) -> bool {
            self.bound.iter().any(|a| a == address)
        }
        fn has_card(&mut self, address: &str) -> bool {
            self.cards.iter().any(|(a, load)| a == address && self.ended(load) == Some(true))
        }
        fn proc_devices(&mut self) -> String {
            self.proc_devices.clone()
        }
        fn nvidia_minors(&mut self) -> Vec<u32> {
            self.minors.clone()
        }
        fn make_node(&mut self, node: &Node) -> bool {
            self.made.push(node.clone());
            true
        }
        fn now(&self) -> Instant {
            self.start + Duration::from_millis(100 * self.tick.get())
        }
        fn sleep(&self, _span: Duration) {
            self.tick.set(self.tick.get() + 1);
        }
    }

    const ALIASES: &str = "alias pci:v000010DEd*sv*sd*bc03sc*i* nvidia\nalias pci:v00008086d0000E20Bsv*sd*bc03sc*i* xe\n";
    const RTX: (&str, &str) = ("0000:08:00.0", "pci:v000010DEd00002208sv00001458sd00004087bc03sc00i00");
    const RTX_SOUND: (&str, &str) = ("0000:08:00.1", "pci:v000010DEd00001AEFsv00001458sd00004087bc04sc03i00");
    const AMD: (&str, &str) = ("0000:c5:00.0", "pci:v00001002d00001586sv00001D05sd00006036bc03sc80i00");
    const ALDER_LAKE: (&str, &str) = ("0000:00:02.0", "pci:v00008086d000046A6sv00001028sd00000B19bc03sc00i00");

    /// VMware's driver is loaded for VMware's device under VMware's own
    /// hypervisor and, on arm64, for the SVGA3 device; under any other
    /// hypervisor that presents the device, and on arm64 for the older one,
    /// nothing is loaded and the device is not waited for: it keeps the
    /// firmware's framebuffer. Another module of the same boot is loaded
    /// all the same.
    #[test]
    fn vmwares_driver_is_loaded_under_vmwares_hypervisor_and_nowhere_else() {
        const LIST: &str = "alias pci:v000015ADd00000405sv*sd*bc*sc*i* vmwgfx\nalias pci:v000015ADd00000406sv*sd*bc*sc*i* vmwgfx\nalias pci:v000010DEd*sv*sd*bc03sc*i* nvidia\n";
        const SVGA2: (&str, &str) = ("0000:00:0f.0", "pci:v000015ADd00000405sv000015ADsd00000405bc03sc00i00");
        const SVGA3: (&str, &str) = ("0000:00:0f.0", "pci:v000015ADd00000406sv000015ADsd00000406bc03sc00i00");
        let boot = |machine: Machine, devices: &[(&str, &str)]| {
            let mut host = Fake::new(LIST, devices);
            host.machine = machine;
            let loading = start(&mut host);
            let waited_for = loading.as_ref().map(|l| l.devices.clone()).unwrap_or_default();
            (host.started, waited_for)
        };
        let x86 = |name: &str| Machine::X86(Some(name.to_string()));
        assert_eq!(boot(x86("VMwareVMware"), &[SVGA2]), (vec!["vmwgfx".to_string()], vec!["0000:00:0f.0".to_string()]));
        for other in [x86("KVMKVMKVM"), x86("VBoxVBoxVBox"), Machine::X86(None)] {
            assert_eq!(boot(other.clone(), &[SVGA2]), (Vec::new(), Vec::new()), "{other:?}");
        }
        assert_eq!(boot(Machine::Arm64, &[SVGA3]).0, ["vmwgfx"]);
        assert_eq!(boot(Machine::Arm64, &[SVGA2]), (Vec::new(), Vec::new()));
        // A card handed to a QEMU VM beside QEMU's emulation of VMware's device.
        assert_eq!(boot(x86("KVMKVMKVM"), &[SVGA2, RTX]), (vec!["nvidia_drm modeset=1 fbdev=1".to_string()], vec![RTX.0.to_string()]));
        assert_eq!(boot(x86("VMwareVMware"), &[SVGA2, RTX]).0, ["vmwgfx", "nvidia_drm modeset=1 fbdev=1"]);
    }

    /// The modules a display controller asks for are loaded, NVIDIA's core
    /// through nvidia-drm, then uvm; a device that is no display,
    /// and one whose driver is built in, ask nothing.
    #[test]
    fn a_display_controller_the_list_names_gets_its_modules_loaded_and_nothing_else_does() {
        let mut host = Fake::new(ALIASES, &[RTX, RTX_SOUND, AMD]);
        let loading = start(&mut host).expect("a load");
        assert_eq!(host.started, ["nvidia_drm modeset=1 fbdev=1"], "a module's first load; the next after it");
        assert_eq!(loading.devices, ["0000:08:00.0"]);
        assert!(start(&mut Fake::new("", &[RTX])).is_none(), "an image without the list loads nothing");
        assert!(start(&mut Fake::new(ALIASES, &[AMD])).is_none(), "a machine with no such device loads nothing");
        // An Intel GPU i915 took at boot is on xe's list too, and asks for
        // nothing more.
        let aliases = "alias pci:v00008086d*sv*sd*bc03sc*i* xe\n";
        let mut taken = Fake::new(aliases, &[ALDER_LAKE]);
        taken.bound = vec![ALDER_LAKE.0.to_string()];
        assert!(start(&mut taken).is_none() && taken.started.is_empty(), "a device a driver has taken loads nothing");
        assert!(start(&mut Fake::new(aliases, &[ALDER_LAKE])).is_some(), "the same device untaken loads xe");
    }

    /// The boot waits for the loads and the card, then makes NVIDIA's nodes.
    #[test]
    fn the_boot_waits_for_the_loads_and_the_card_and_then_makes_nvidias_nodes() {
        let mut host = Fake::new(ALIASES, &[RTX]);
        host.ends = vec![("nvidia_drm modeset=1 fbdev=1".into(), 20, true), ("nvidia_uvm".into(), 25, true)];
        host.cards = vec![("0000:08:00.0".into(), "nvidia_drm modeset=1 fbdev=1".into())];
        host.proc_devices = "Character devices:\n195 nvidia-frontend\n234 nvidia-uvm\n".into();
        host.minors = vec![0];
        let loading = start(&mut host).expect("a load");
        let settled = settle(&mut host, loading);
        assert_eq!(settled, Settled { failed: vec![], not_started: vec![], without_card: vec![], nodes: 5 });
        assert_eq!(host.started, ["nvidia_drm modeset=1 fbdev=1", "nvidia_uvm"], "uvm after drm");
        assert!(host.tick.get() >= 25 && host.tick.get() < 30, "waited for the later load, no longer: {}", host.tick.get());
        assert_eq!(host.made.iter().map(|n| n.path.as_str()).collect::<Vec<_>>(), ["/dev/nvidia0", "/dev/nvidiactl", "/dev/nvidia-modeset", "/dev/nvidia-uvm", "/dev/nvidia-uvm-tools"]);
    }

    /// A load that fails is said, and its card is waited for a few seconds,
    /// never the whole bound; one that never ends is waited for up to the
    /// bound and no longer.
    #[test]
    fn a_failed_load_is_said_and_a_load_that_never_ends_is_waited_for_up_to_the_bound() {
        let mut host = Fake::new(ALIASES, &[RTX]);
        host.ends = vec![("nvidia_drm modeset=1 fbdev=1".into(), 5, false), ("nvidia_uvm".into(), 5, false)];
        host.cards = vec![("0000:08:00.0".into(), "nvidia_drm modeset=1 fbdev=1".into())];
        let loading = start(&mut host).expect("a load");
        let settled = settle(&mut host, loading);
        assert_eq!(settled.failed, ["nvidia_drm modeset=1 fbdev=1"]);
        assert_eq!(settled.not_started, ["nvidia_uvm"], "nothing after a load that failed");
        assert_eq!(host.started, ["nvidia_drm modeset=1 fbdev=1"]);
        assert_eq!(settled.without_card, ["0000:08:00.0"]);
        let waited = Duration::from_millis(100 * host.tick.get());
        assert!(waited >= CARD_GRACE && waited < CARD_GRACE + Duration::from_secs(1), "{waited:?}");

        let mut host = Fake::new(ALIASES, &[RTX]);
        host.ends = vec![("nvidia_drm modeset=1 fbdev=1".into(), u64::MAX, true), ("nvidia_uvm".into(), 1, true)];
        let loading = start(&mut host).expect("a load");
        let settled = settle(&mut host, loading);
        let waited = Duration::from_millis(100 * host.tick.get());
        assert!(waited >= embra_boot::gpu::SETTLE && waited < embra_boot::gpu::SETTLE + Duration::from_secs(1), "{waited:?}");
        assert_eq!(settled.without_card, ["0000:08:00.0"]);
        assert_eq!(settled.nodes, 0, "no GPU of NVIDIA's registered: no node");
        assert_eq!(host.left, ["nvidia_drm modeset=1 fbdev=1"], "the load still running is left to the reaper");
        assert_eq!(settled.not_started, ["nvidia_uvm"], "and the one after it is not started");
    }

    /// A normal boot of PID 1 loads the modules; `embra.gpu=0`, a
    /// maintenance boot and a run that is not PID 1 load none.
    #[test]
    fn the_modules_load_at_a_normal_boot_and_not_with_embra_gpu_0_or_in_a_maintenance_boot() {
        assert!(loads_at_this_boot(true, BootMode::Normal, true));
        assert!(!loads_at_this_boot(true, BootMode::Normal, false), "embra.gpu=0");
        assert!(!loads_at_this_boot(false, BootMode::Normal, true), "not PID 1");
        for mode in [BootMode::Update, BootMode::Backup, BootMode::Restore, BootMode::Install] {
            assert!(!loads_at_this_boot(true, mode, true), "{mode:?}");
        }
    }
}
