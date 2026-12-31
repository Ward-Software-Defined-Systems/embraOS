//! The GPU meter's reader: how busy each GPU of the machine is, and its
//! memory. Two programs read through it: embra-web for the status strip
//! (`/api/status`, `system.gpus`; its sampler runs every five seconds) and
//! the brain for `system_status`, which asks once ([`Sampler::read_once`]).
//!
//! A GPU is read by its kernel driver's own figures:
//!
//! - **amdgpu**: sysfs, `gpu_busy_percent` and `mem_info_{vram,gtt}_{used,total}`
//!   of the PCI device. A GPU whose runtime power state is `suspended` is
//!   said asleep and not read: a read must not wake it.
//! - **i915**: the render engine's busy time that every client of the GPU
//!   reports in its file's `fdinfo` (`drm-engine-render: <ns> ns`), summed
//!   over the clients present in two samples and divided by the time
//!   between them. A client with several files is counted once
//!   (`drm-client-id`), and one that left between the samples counts for
//!   nothing, never a negative figure.
//! - **xe**: the same files, in GPU cycles (`drm-cycles-rcs` over
//!   `drm-total-cycles-rcs`); read only while the GPU is `active`, since every
//!   read of its `fdinfo` wakes it.
//! - **nvidia**: `nvidia-smi`'s answer for its GPUs (`package/embra-nvidia`),
//!   asked once a sample for all of them and given [`NVIDIA_SMI_WAIT`]; not
//!   asked while every NVIDIA GPU is `suspended`, since a query wakes it.
//!
//! A GPU with no reader (virtio-gpu, QEMU's standard VGA, the firmware's
//! framebuffer) is left out, so a virtual machine's own card has no reading.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The kernel's list of graphics cards.
pub const SYSFS_DRM: &str = "/sys/class/drm";
/// The kernel's records of the processes: an Intel GPU's use is read from
/// its clients' files there.
pub const PROC: &str = "/proc";

/// How long apart the two samples of [`Sampler::read_once`] are.
pub const ONCE_GAP: Duration = Duration::from_millis(500);

/// One GPU's reading.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    /// The PCI address: `0000:c5:00.0`.
    pub id: String,
    /// The kernel driver: `amdgpu`, `i915`, `xe`, `nvidia`.
    pub driver: String,
    /// What the driver calls the GPU, where it says (amdgpu's
    /// `product_name`, nvidia-smi's `name`).
    pub name: Option<String>,
    /// How busy it is, 0 to 100; `None` until two samples exist, and for a
    /// GPU that is asleep.
    pub busy_pct: Option<f64>,
    /// Its runtime power state is `suspended`: it was not read.
    pub asleep: bool,
    pub vram_used_bytes: Option<u64>,
    pub vram_total_bytes: Option<u64>,
    pub gtt_used_bytes: Option<u64>,
    pub gtt_total_bytes: Option<u64>,
}

/// What one client's `fdinfo` says of a GPU.
#[derive(Clone, Debug, Default, PartialEq)]
struct ClientUse {
    driver: String,
    pdev: String,
    client: u64,
    /// i915: the render engine's busy time, in nanoseconds.
    render_ns: Option<u64>,
    /// xe: the render engine's busy cycles and the GPU's cycles.
    cycles: Option<(u64, u64)>,
}

/// One `fdinfo` file's lines (`key:\tvalue`) as a client's use of a GPU;
/// `None` for a file that is not a GPU client's.
fn parse_fdinfo(text: &str) -> Option<ClientUse> {
    let mut use_ = ClientUse::default();
    let (mut cycles, mut total) = (None, None);
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        let number = |v: &str| v.split_whitespace().next().and_then(|n| n.parse::<u64>().ok());
        match key.trim() {
            "drm-driver" => use_.driver = value.to_string(),
            "drm-pdev" => use_.pdev = value.to_string(),
            "drm-client-id" => use_.client = number(value)?,
            "drm-engine-render" => use_.render_ns = number(value),
            "drm-cycles-rcs" => cycles = number(value),
            "drm-total-cycles-rcs" => total = number(value),
            _ => {}
        }
    }
    use_.cycles = cycles.zip(total);
    (!use_.driver.is_empty() && !use_.pdev.is_empty()).then_some(use_)
}

/// The GPU's busy share between two samples of its clients, from the
/// render engine's time (i915): each client's growth, for the clients in
/// both, over the time between the samples. A client counted twice in one
/// sample (several files) is counted once; one that left counts nothing.
fn busy_from_ns(before: &HashMap<u64, u64>, after: &HashMap<u64, u64>, elapsed: Duration) -> Option<f64> {
    let span = elapsed.as_nanos() as f64;
    if span <= 0.0 {
        return None;
    }
    let busy: u64 = after.iter().filter_map(|(client, now)| before.get(client).map(|then| now.saturating_sub(*then))).sum();
    Some((busy as f64 / span * 100.0).clamp(0.0, 100.0))
}

/// As [`busy_from_ns`], in GPU cycles (xe): the clients' busy cycles over
/// the GPU's cycles in the same span.
fn busy_from_cycles(before: &HashMap<u64, (u64, u64)>, after: &HashMap<u64, (u64, u64)>) -> Option<f64> {
    let (mut busy, mut span) = (0u64, 0u64);
    for (client, (now_busy, now_total)) in after {
        if let Some((then_busy, then_total)) = before.get(client) {
            busy = busy.saturating_add(now_busy.saturating_sub(*then_busy));
            span = span.max(now_total.saturating_sub(*then_total));
        }
    }
    (span > 0).then(|| (busy as f64 / span as f64 * 100.0).clamp(0.0, 100.0))
}

/// A GPU of the machine: its PCI address, its driver, its device directory.
#[derive(Clone, Debug, PartialEq)]
struct Gpu {
    pci: String,
    driver: String,
    device: PathBuf,
}

/// The drivers this meter reads.
const READ: &[&str] = &["amdgpu", "i915", "xe", "nvidia"];

/// The program that answers for NVIDIA's GPUs, and what it is asked: one line
/// a GPU, without a header or units.
const NVIDIA_SMI: &str = "/usr/bin/nvidia-smi";
const NVIDIA_SMI_ARGS: [&str; 2] = ["--query-gpu=pci.bus_id,name,utilization.gpu,memory.used,memory.total", "--format=csv,noheader,nounits"];
/// How long nvidia-smi is given; a sample goes on without its figures after.
const NVIDIA_SMI_WAIT: Duration = Duration::from_secs(2);

/// What nvidia-smi says of one GPU.
#[derive(Clone, Debug, PartialEq)]
struct NvidiaFigures {
    /// The PCI address as sysfs writes it: a four-digit domain, lower case.
    pci: String,
    name: Option<String>,
    busy_pct: Option<f64>,
    vram_used_bytes: Option<u64>,
    vram_total_bytes: Option<u64>,
}

/// nvidia-smi's answer, a line a GPU: `00000000:08:00.0, NVIDIA GeForce RTX
/// 3080 Ti, 3, 1024, 12288` (the bus id with an eight-digit domain, the
/// memory in MiB). A field it cannot give (`[N/A]`) is no figure.
fn parse_nvidia_smi(text: &str) -> Vec<NvidiaFigures> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(',').map(str::trim).collect();
            let (bus, rest) = fields.split_first()?;
            let (numbers, name) = (rest.get(rest.len().checked_sub(3)?..)?, rest.get(..rest.len().checked_sub(3)?)?);
            let (domain, place) = bus.split_once(':')?;
            let pci = format!("{:04x}:{}", u32::from_str_radix(domain, 16).ok()?, place.to_ascii_lowercase());
            let number = |i: usize| numbers.get(i).and_then(|v| v.parse::<f64>().ok());
            let mib = |i: usize| number(i).filter(|v| *v >= 0.0).map(|v| (v * 1_048_576.0) as u64);
            let name = name.join(", ");
            Some(NvidiaFigures {
                pci,
                name: (!name.is_empty()).then_some(name),
                busy_pct: number(0).map(|p| p.clamp(0.0, 100.0)),
                vram_used_bytes: mib(1),
                vram_total_bytes: mib(2),
            })
        })
        .collect()
}

/// nvidia-smi's answer on this machine, or nothing when it is not there,
/// fails, or has not answered within [`NVIDIA_SMI_WAIT`] (it is then ended).
fn run_nvidia_smi() -> Option<String> {
    answer_of(NVIDIA_SMI, &NVIDIA_SMI_ARGS)
}

/// What the program prints. It is given no environment: the web console's
/// holds the access token, the brain's the GitHub token and the bearers of
/// the local servers.
fn answer_of(program: &str, args: &[&str]) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(program).args(args).env_clear().stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let deadline = Instant::now() + NVIDIA_SMI_WAIT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let mut out = String::new();
                child.stdout.take()?.take(64 * 1024).read_to_string(&mut out).ok()?;
                return Some(out);
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            _ => return None,
        }
    }
}

/// The GPUs of the machine with a reader, one a PCI device, in PCI order.
fn gpus(sysfs_drm: &Path) -> Vec<Gpu> {
    let Ok(dir) = std::fs::read_dir(sysfs_drm) else { return Vec::new() };
    let mut list: Vec<Gpu> = Vec::new();
    for entry in dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(n) = name.strip_prefix("card") else { continue };
        if n.is_empty() || !n.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(device) = std::fs::canonicalize(entry.path().join("device")) else { continue };
        let base = |p: &Path| std::fs::read_link(p).ok().and_then(|t| t.file_name().map(|f| f.to_string_lossy().into_owned())).unwrap_or_default();
        let (driver, bus) = (base(&device.join("driver")), base(&device.join("subsystem")));
        let pci = device.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        if bus == "pci" && READ.contains(&driver.as_str()) && !list.iter().any(|g| g.pci == pci) {
            list.push(Gpu { pci, driver, device });
        }
    }
    list.sort_by(|a, b| a.pci.cmp(&b.pci));
    list
}

/// Whether the GPU's runtime power state is `suspended`.
fn asleep(device: &Path) -> bool {
    std::fs::read_to_string(device.join("power/runtime_status")).is_ok_and(|s| s.trim() == "suspended")
}

/// The GPU's runtime power state is `active` (an xe GPU is read then alone).
fn active(device: &Path) -> bool {
    std::fs::read_to_string(device.join("power/runtime_status")).is_ok_and(|s| s.trim() == "active")
}

fn read_u64(path: &Path) -> Option<u64> {
    std::fs::read_to_string(path).ok().and_then(|s| s.trim().parse().ok())
}

/// An amdgpu GPU's own figures from sysfs.
fn read_amdgpu(gpu: &Gpu) -> Reading {
    let d = &gpu.device;
    let name = std::fs::read_to_string(d.join("product_name")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    Reading {
        id: gpu.pci.clone(),
        driver: gpu.driver.clone(),
        name,
        busy_pct: read_u64(&d.join("gpu_busy_percent")).map(|p| (p as f64).clamp(0.0, 100.0)),
        asleep: false,
        vram_used_bytes: read_u64(&d.join("mem_info_vram_used")),
        vram_total_bytes: read_u64(&d.join("mem_info_vram_total")),
        gtt_used_bytes: read_u64(&d.join("mem_info_gtt_used")),
        gtt_total_bytes: read_u64(&d.join("mem_info_gtt_total")),
    }
}

/// The DRM nodes of a GPU (`card1`, `renderD129`): the entries of the
/// kernel's list whose device is `device`.
fn nodes_of(sysfs_drm: &Path, device: &Path) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(sysfs_drm) else { return Vec::new() };
    dir.flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let node = (name.starts_with("card") || name.starts_with("renderD")) && !name.contains('-');
            (node && std::fs::canonicalize(entry.path().join("device")).is_ok_and(|d| d == device)).then_some(name)
        })
        .collect()
}

/// The use of every client of the nodes in `wanted`, from
/// `/proc/<pid>/fdinfo` of the files open on them (`/proc/<pid>/fd/<n>` →
/// `/dev/dri/<node>`). A file on any other node is not read: an xe GPU that
/// sleeps is woken by a read of its clients' `fdinfo`.
fn clients(proc_root: &Path, wanted: &HashSet<String>) -> Vec<ClientUse> {
    let Ok(procs) = std::fs::read_dir(proc_root) else { return Vec::new() };
    let mut found = Vec::new();
    for pid in procs.flatten() {
        let name = pid.file_name();
        if !name.to_string_lossy().chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(pid.path().join("fd")) else { continue };
        for fd in fds.flatten() {
            let node = std::fs::read_link(fd.path()).ok().filter(|t| t.starts_with("/dev/dri/")).and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()));
            if !node.is_some_and(|n| wanted.contains(&n)) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(pid.path().join("fdinfo").join(fd.file_name()))
                && let Some(use_) = parse_fdinfo(&text)
            {
                found.push(use_);
            }
        }
    }
    found
}

/// The reader's memory between samples: each GPU's clients as last read,
/// and when. A meter keeps one and samples it at its own pace; a caller that
/// asks once takes [`Sampler::read_once`].
pub struct Sampler {
    sysfs_drm: PathBuf,
    proc_root: PathBuf,
    ns: HashMap<String, (Instant, HashMap<u64, u64>)>,
    cycles: HashMap<String, HashMap<u64, (u64, u64)>>,
    /// nvidia-smi's answer ([`run_nvidia_smi`]; a stand-in in a test).
    nvidia_smi: Box<dyn FnMut() -> Option<String> + Send>,
}

impl Sampler {
    /// A sampler over a kernel's list of cards and its records of the
    /// processes: [`SYSFS_DRM`] and [`PROC`] on the machine, a stand-in tree
    /// in a test.
    pub fn new(sysfs_drm: PathBuf, proc_root: PathBuf) -> Self {
        Sampler { sysfs_drm, proc_root, ns: HashMap::new(), cycles: HashMap::new(), nvidia_smi: Box::new(run_nvidia_smi) }
    }

    /// This machine's.
    pub fn of_this_machine() -> Self {
        Sampler::new(PathBuf::from(SYSFS_DRM), PathBuf::from(PROC))
    }

    /// One reading of every GPU with a reader, at `now`.
    pub fn sample(&mut self, now: Instant) -> Vec<Reading> {
        let gpus = gpus(&self.sysfs_drm);
        // The nodes whose clients are read: an i915 GPU's while it is awake,
        // an xe GPU's while it is active; amdgpu's figures are sysfs's.
        let wanted: HashSet<String> = gpus
            .iter()
            .filter(|g| match g.driver.as_str() {
                "i915" => !asleep(&g.device),
                "xe" => active(&g.device),
                _ => false,
            })
            .flat_map(|g| nodes_of(&self.sysfs_drm, &g.device))
            .collect();
        let all = if wanted.is_empty() { Vec::new() } else { clients(&self.proc_root, &wanted) };
        // NVIDIA's GPUs: one question for all of them, none while every one
        // of them sleeps.
        let nvidia = if gpus.iter().any(|g| g.driver == "nvidia" && !asleep(&g.device)) {
            (self.nvidia_smi)().map(|text| parse_nvidia_smi(&text)).unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut readings = Vec::new();
        for gpu in &gpus {
            if asleep(&gpu.device) {
                self.ns.remove(&gpu.pci);
                self.cycles.remove(&gpu.pci);
                readings.push(Reading { id: gpu.pci.clone(), driver: gpu.driver.clone(), name: None, busy_pct: None, asleep: true, vram_used_bytes: None, vram_total_bytes: None, gtt_used_bytes: None, gtt_total_bytes: None });
                continue;
            }
            let mut reading = match gpu.driver.as_str() {
                "amdgpu" => read_amdgpu(gpu),
                _ => Reading { id: gpu.pci.clone(), driver: gpu.driver.clone(), name: None, busy_pct: None, asleep: false, vram_used_bytes: None, vram_total_bytes: None, gtt_used_bytes: None, gtt_total_bytes: None },
            };
            if gpu.driver == "nvidia"
                && let Some(figures) = nvidia.iter().find(|f| f.pci == gpu.pci)
            {
                reading.name = figures.name.clone();
                reading.busy_pct = figures.busy_pct;
                reading.vram_used_bytes = figures.vram_used_bytes;
                reading.vram_total_bytes = figures.vram_total_bytes;
            }
            let mine = all.iter().filter(|c| c.pdev == gpu.pci && c.driver == gpu.driver);
            match gpu.driver.as_str() {
                "i915" => {
                    let mut now_ns: HashMap<u64, u64> = HashMap::new();
                    for c in mine {
                        if let Some(ns) = c.render_ns {
                            let held = now_ns.entry(c.client).or_insert(0);
                            *held = (*held).max(ns);
                        }
                    }
                    if let Some((then, before)) = self.ns.get(&gpu.pci) {
                        reading.busy_pct = busy_from_ns(before, &now_ns, now.saturating_duration_since(*then));
                    }
                    self.ns.insert(gpu.pci.clone(), (now, now_ns));
                }
                "xe" if active(&gpu.device) => {
                    let mut now_cycles: HashMap<u64, (u64, u64)> = HashMap::new();
                    for c in mine {
                        if let Some(pair) = c.cycles {
                            let held = now_cycles.entry(c.client).or_insert((0, 0));
                            *held = ((held.0).max(pair.0), (held.1).max(pair.1));
                        }
                    }
                    if let Some(before) = self.cycles.get(&gpu.pci) {
                        reading.busy_pct = busy_from_cycles(before, &now_cycles);
                    }
                    self.cycles.insert(gpu.pci.clone(), now_cycles);
                }
                _ => {}
            }
            readings.push(reading);
        }
        readings
    }
    /// The readings for a caller that asks once and keeps no sampler: one
    /// sample at `now`, and, where a GPU's busy share is its clients' growth
    /// between two samples (i915, xe), a second one at the time `later`
    /// returns, which is where the caller waits. A machine whose GPUs give
    /// their own figures (amdgpu, nvidia) is sampled once and `later` is not
    /// called.
    pub fn once(mut self, now: Instant, later: impl FnOnce() -> Instant) -> Vec<Reading> {
        let readings = self.sample(now);
        if self.ns.is_empty() && self.cycles.is_empty() {
            return readings;
        }
        self.sample(later())
    }

    /// [`Sampler::once`] on the clock: the second sample [`ONCE_GAP`] after
    /// the first. It blocks for that long on a machine with an Intel GPU
    /// that is awake, and for nvidia-smi's answer on one with an NVIDIA GPU.
    pub fn read_once(self) -> Vec<Reading> {
        self.once(Instant::now(), || {
            std::thread::sleep(ONCE_GAP);
            Instant::now()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const I915: &str = "pos:\t0\nflags:\t02100002\ndrm-driver:\ti915\ndrm-client-id:\t7\ndrm-pdev:\t0000:00:02.0\ndrm-engine-render:\t9288864723 ns\ndrm-engine-copy:\t2035071108 ns\n";
    const XE: &str = "drm-driver:\txe\ndrm-client-id:\t3\ndrm-pdev:\t0000:00:02.0\ndrm-cycles-rcs:\t28257900\ndrm-total-cycles-rcs:\t7655183225\ndrm-cycles-bcs:\t0\n";

    /// The web console's environment holds the access token and the brain's
    /// the GitHub token: the program that is asked gets neither.
    #[test]
    fn the_program_that_is_asked_for_the_figures_is_given_no_environment() {
        assert!(std::env::vars_os().next().is_some(), "this test has one to hand on");
        assert_eq!(answer_of("/usr/bin/env", &[]).as_deref(), Some(""));
        assert_eq!(answer_of("/usr/bin/env", &["A=b"]).as_deref(), Some("A=b\n"), "it is what the program prints");
    }

    #[test]
    fn an_fdinfo_file_is_read_as_a_clients_use_of_its_gpu() {
        let i915 = parse_fdinfo(I915).expect("an i915 client");
        assert_eq!((i915.driver.as_str(), i915.pdev.as_str(), i915.client, i915.render_ns), ("i915", "0000:00:02.0", 7, Some(9_288_864_723)));
        let xe = parse_fdinfo(XE).expect("an xe client");
        assert_eq!(xe.cycles, Some((28_257_900, 7_655_183_225)));
        assert_eq!(parse_fdinfo("pos:\t0\nflags:\t02\nmnt_id:\t26\n"), None, "a file that is no GPU client's");
    }

    /// The render engine's growth over the span, each client once; a client
    /// that left counts for nothing, never a negative figure.
    #[test]
    fn i915_busy_is_the_render_engines_growth_over_the_span_and_never_negative() {
        let before = HashMap::from([(7, 1_000_000_000), (9, 5_000_000_000)]);
        let after = HashMap::from([(7, 1_250_000_000), (11, 9_000_000_000)]);
        let busy = busy_from_ns(&before, &after, Duration::from_secs(1)).expect("a figure");
        assert!((busy - 25.0).abs() < 1e-9, "{busy}: client 7's quarter of a second; 9 left, 11 is new");
        let went_back = HashMap::from([(7, 500_000_000)]);
        assert_eq!(busy_from_ns(&before, &went_back, Duration::from_secs(1)), Some(0.0), "a counter that went back is nothing");
        let swamped = HashMap::from([(7, 9_000_000_000)]);
        assert_eq!(busy_from_ns(&before, &swamped, Duration::from_secs(1)), Some(100.0), "clamped");
        assert_eq!(busy_from_ns(&before, &after, Duration::ZERO), None);
    }

    #[test]
    fn xe_busy_is_the_clients_cycles_over_the_gpus_cycles() {
        let before = HashMap::from([(3, (1_000, 100_000)), (4, (0, 100_000))]);
        let after = HashMap::from([(3, (21_000, 200_000)), (4, (30_000, 200_000))]);
        assert_eq!(busy_from_cycles(&before, &after), Some(50.0));
        assert_eq!(busy_from_cycles(&before, &HashMap::new()), None, "no client in both samples: no figure");
    }

    /// A stand-in machine: an amdgpu GPU awake, one asleep, and a card of
    /// QEMU's that has no reader.
    #[cfg(unix)]
    #[test]
    fn an_amdgpu_gpu_is_read_from_sysfs_one_asleep_is_not_and_a_virtual_card_is_left_out() {
        let root = std::env::temp_dir().join(format!("embra-boot-gpu-meter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let drm = root.join("class/drm");
        std::fs::create_dir_all(&drm).unwrap();
        for (card, pci, driver, bus, state) in [
            ("card0", "0000:c5:00.0", "amdgpu", "pci", "active"),
            ("card1", "0000:03:00.0", "amdgpu", "pci", "suspended"),
            ("card2", "0000:00:01.0", "bochs-drm", "pci", "active"),
        ] {
            let device = root.join("devices").join(pci);
            std::fs::create_dir_all(device.join("power")).unwrap();
            std::fs::write(device.join("power/runtime_status"), state).unwrap();
            std::os::unix::fs::symlink(root.join("bus").join(bus).join("drivers").join(driver), device.join("driver")).unwrap();
            std::os::unix::fs::symlink(root.join("bus").join(bus), device.join("subsystem")).unwrap();
            std::fs::create_dir_all(drm.join(card)).unwrap();
            std::os::unix::fs::symlink(&device, drm.join(card).join("device")).unwrap();
            for (file, value) in [("gpu_busy_percent", "37"), ("mem_info_vram_used", "1073741824"), ("mem_info_vram_total", "17179869184"), ("mem_info_gtt_used", "268435456"), ("mem_info_gtt_total", "68719476736"), ("product_name", "")] {
                std::fs::write(device.join(file), value).unwrap();
            }
        }
        let mut sampler = Sampler::new(drm.clone(), root.join("no-proc"));
        let readings = sampler.sample(Instant::now());
        assert_eq!(readings.len(), 2, "the virtual card has no reader: {readings:?}");
        let awake = &readings[1];
        assert_eq!((awake.id.as_str(), awake.busy_pct, awake.asleep, awake.vram_used_bytes, awake.gtt_total_bytes, awake.name.as_deref()), ("0000:c5:00.0", Some(37.0), false, Some(1 << 30), Some(64 << 30), None));
        let sleeping = &readings[0];
        assert_eq!((sleeping.id.as_str(), sleeping.asleep, sleeping.busy_pct, sleeping.vram_used_bytes), ("0000:03:00.0", true, None, None), "asleep and not read");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A stand-in `/proc` with one process holding a file on each of two
    /// render nodes and one elsewhere: only the wanted node's client is read.
    #[cfg(unix)]
    fn proc_tree(root: &Path, i915_ns: u64) {
        let pid = root.join("proc/100");
        let _ = std::fs::remove_dir_all(&pid);
        std::fs::create_dir_all(pid.join("fd")).unwrap();
        std::fs::create_dir_all(pid.join("fdinfo")).unwrap();
        for (fd, target, info) in [
            ("3", "/dev/dri/renderD128", format!("drm-driver:\ti915\ndrm-client-id:\t7\ndrm-pdev:\t0000:00:02.0\ndrm-engine-render:\t{i915_ns} ns\n")),
            ("4", "/dev/dri/renderD129", XE.to_string()),
            ("5", "/dev/null", "pos:\t0\n".to_string()),
        ] {
            std::os::unix::fs::symlink(target, pid.join("fd").join(fd)).unwrap();
            std::fs::write(pid.join("fdinfo").join(fd), info).unwrap();
        }
        std::fs::create_dir_all(root.join("proc/self")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn only_the_clients_of_the_nodes_that_may_be_read_are_read() {
        let root = std::env::temp_dir().join(format!("embra-boot-gpu-clients-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        proc_tree(&root, 1);
        let wanted = HashSet::from(["renderD128".to_string()]);
        let found = clients(&root.join("proc"), &wanted);
        assert_eq!(found.iter().map(|c| c.driver.as_str()).collect::<Vec<_>>(), ["i915"], "the xe node's file is not read: {found:?}");
        assert!(clients(&root.join("proc"), &HashSet::new()).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An i915 GPU read end to end: its node found through sysfs, its
    /// client's render time over two samples.
    #[cfg(unix)]
    #[test]
    fn an_i915_gpu_is_read_from_its_clients_over_two_samples() {
        let root = std::env::temp_dir().join(format!("embra-boot-gpu-i915-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let device = root.join("devices/0000:00:02.0");
        std::fs::create_dir_all(device.join("power")).unwrap();
        std::fs::write(device.join("power/runtime_status"), "active").unwrap();
        std::os::unix::fs::symlink(root.join("bus/pci/drivers/i915"), device.join("driver")).unwrap();
        std::os::unix::fs::symlink(root.join("bus/pci"), device.join("subsystem")).unwrap();
        let drm = root.join("class/drm");
        for node in ["card0", "renderD128"] {
            std::fs::create_dir_all(drm.join(node)).unwrap();
            std::os::unix::fs::symlink(&device, drm.join(node).join("device")).unwrap();
        }
        let mut sampler = Sampler::new(drm, root.join("proc"));
        let start = Instant::now();
        proc_tree(&root, 1_000_000_000);
        let first = sampler.sample(start);
        assert_eq!((first.len(), first[0].driver.as_str(), first[0].busy_pct), (1, "i915", None), "one sample: no figure yet");
        proc_tree(&root, 1_500_000_000);
        let second = sampler.sample(start + Duration::from_secs(2));
        assert_eq!(second[0].busy_pct, Some(25.0), "half a second of render time in two");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// nvidia-smi's lines: the bus id as sysfs writes it, the memory in
    /// bytes, a field it cannot give as no figure, a line that is not one
    /// left out.
    #[test]
    fn nvidia_smis_answer_is_read_as_each_gpus_figures() {
        let read = parse_nvidia_smi("00000000:08:00.0, NVIDIA GeForce RTX 3080 Ti, 3, 1024, 12288\n00000000:0A:00.0, NVIDIA A2, [N/A], [N/A], 15356\nNo devices were found\n");
        assert_eq!(
            read,
            [
                NvidiaFigures { pci: "0000:08:00.0".into(), name: Some("NVIDIA GeForce RTX 3080 Ti".into()), busy_pct: Some(3.0), vram_used_bytes: Some(1 << 30), vram_total_bytes: Some(12 << 30) },
                NvidiaFigures { pci: "0000:0a:00.0".into(), name: Some("NVIDIA A2".into()), busy_pct: None, vram_used_bytes: None, vram_total_bytes: Some(15356 << 20) },
            ]
        );
        assert!(parse_nvidia_smi("").is_empty());
    }

    /// An NVIDIA GPU is read through nvidia-smi, asked once a sample; while
    /// every NVIDIA GPU sleeps nobody asks it.
    #[cfg(unix)]
    #[test]
    fn an_nvidia_gpu_is_read_through_nvidia_smi_and_nobody_asks_while_it_sleeps() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = std::env::temp_dir().join(format!("embra-boot-gpu-nvidia-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let device = root.join("devices/0000:08:00.0");
        std::fs::create_dir_all(device.join("power")).unwrap();
        std::fs::write(device.join("power/runtime_status"), "active").unwrap();
        std::os::unix::fs::symlink(root.join("bus/pci/drivers/nvidia"), device.join("driver")).unwrap();
        std::os::unix::fs::symlink(root.join("bus/pci"), device.join("subsystem")).unwrap();
        let drm = root.join("class/drm");
        std::fs::create_dir_all(drm.join("card1")).unwrap();
        std::os::unix::fs::symlink(&device, drm.join("card1").join("device")).unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let mut sampler = Sampler::new(drm, root.join("proc"));
        let count = asked.clone();
        sampler.nvidia_smi = Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Some("00000000:08:00.0, NVIDIA GeForce RTX 3080 Ti, 41, 2048, 12288\n".to_string())
        });
        let readings = sampler.sample(Instant::now());
        assert_eq!(readings.len(), 1);
        let r = &readings[0];
        assert_eq!((r.driver.as_str(), r.name.as_deref(), r.busy_pct, r.vram_used_bytes, r.vram_total_bytes, r.gtt_total_bytes), ("nvidia", Some("NVIDIA GeForce RTX 3080 Ti"), Some(41.0), Some(2 << 30), Some(12 << 30), None));
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        std::fs::write(device.join("power/runtime_status"), "suspended").unwrap();
        let readings = sampler.sample(Instant::now());
        assert!(readings[0].asleep && readings[0].busy_pct.is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 1, "not asked while it sleeps");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A caller that asks once: a machine whose GPU gives its own figures is
    /// sampled once and nobody waits; one with an i915 GPU awake is sampled
    /// again at the time the wait returns, and the figure is the growth
    /// between the two.
    #[cfg(unix)]
    #[test]
    fn a_caller_that_asks_once_takes_a_second_sample_only_where_a_figure_needs_two() {
        let root = std::env::temp_dir().join(format!("embra-boot-gpu-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let card = |tree: &str, pci: &str, driver: &str, nodes: &[&str]| {
            let device = root.join(tree).join("devices").join(pci);
            std::fs::create_dir_all(device.join("power")).unwrap();
            std::fs::write(device.join("power/runtime_status"), "active").unwrap();
            std::os::unix::fs::symlink(root.join("bus/pci/drivers").join(driver), device.join("driver")).unwrap();
            std::os::unix::fs::symlink(root.join("bus/pci"), device.join("subsystem")).unwrap();
            let drm = root.join(tree).join("class/drm");
            for node in nodes {
                std::fs::create_dir_all(drm.join(node)).unwrap();
                std::os::unix::fs::symlink(&device, drm.join(node).join("device")).unwrap();
            }
            (drm, device)
        };
        // amdgpu alone: its own figure at once.
        let (drm, device) = card("amd", "0000:c5:00.0", "amdgpu", &["card0", "renderD128"]);
        std::fs::write(device.join("gpu_busy_percent"), "37").unwrap();
        let start = Instant::now();
        let readings = Sampler::new(drm, root.join("proc")).once(start, || panic!("nobody waits for a GPU that gives its own figure"));
        assert_eq!((readings.len(), readings[0].busy_pct), (1, Some(37.0)));
        // i915: the second sample, at the time the wait returns.
        let (drm, _) = card("intel", "0000:00:02.0", "i915", &["card0", "renderD128"]);
        proc_tree(&root, 1_000_000_000);
        let readings = Sampler::new(drm, root.join("proc")).once(start, || {
            proc_tree(&root, 1_500_000_000);
            start + Duration::from_secs(2)
        });
        assert_eq!((readings.len(), readings[0].driver.as_str(), readings[0].busy_pct), (1, "i915", Some(25.0)), "half a second of render time in two");
        let _ = std::fs::remove_dir_all(&root);
    }
}
