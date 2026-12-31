//! The keeper of the model server (native models, experimental).
//!
//! One `llama-server` runs while the settings on STATE name a model
//! (`embra_boot::native_model`): on a UNIX socket root alone reaches and on no
//! port, with the model's file and the window the settings give it. The
//! brain writes the settings (`/native use`, `/native off`); the keeper
//! follows them at every tick of the reconcile loop and writes what it sees
//! to the status under `/run`, which the brain reads.
//!
//! The model server is no service of the supervisor's. A service is started
//! once and awaited until it answers, and the loop stands still meanwhile; a
//! model's load takes as long as its file is large and its disk is slow, and
//! a model server that ends must never be a reason to stop the machine. So
//! the keeper never waits for it: one tick starts the server, a later tick
//! finds it answering. A load is never ended for being slow.
//!
//! - A start needs the model's file verified (`native_model::installed`: the
//!   record the updater wrote still describes the file). Nothing is hashed
//!   here.
//! - The model's image file (its projector) is given to the server when it
//!   is verified the same way: the model then reads images, and the status
//!   says so. Without it the model is started all the same and reads text.
//!   Whether the file is there is part of what the keeper follows: when it
//!   arrives, or goes, the server is ended and started again, as for other
//!   settings.
//! - A server that ends before it answered is started again at the next
//!   tick, [`UNREADY_EXITS_MAX`] times; after that nothing more is tried
//!   until the settings change. One that ends after it answered (the kernel
//!   ended it for memory, a crash) is started again, and the count begins
//!   anew.
//! - The kernel is told to end the model server first when memory runs out
//!   (`oom_score_adj`): the database and the brain stay.
//! - `embra.native=0` on the kernel line starts none in this boot.
//! - Which CPU backend the server's loader takes on this processor is asked
//!   of the server's own program, when a server is first started in a boot
//!   (`native::BACKEND_QUESTION`): a second, short run that loads no model.
//!   It is not waited for either; a later tick reads its answer, and the
//!   status carries the name from then on. The server itself does not say
//!   it at the verbosity it runs at.
//!
//! The server gets no environment (the brain's holds the provider keys) and
//! no way to load anything but the model's own files; the question gets no
//! environment and names no file. Neither can bring a kernel module in
//! ([`server_program`]): a GPU's module is embrad's to load.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use embra_boot::native_model::{self as native, Installed, Part, ServiceState, Status, Wanted};
use embra_boot::virtual_gpu;
use tokio::process::{Child, Command};
use tracing::{info, warn};

/// How often a server may end before it answered, for one state of the
/// settings.
pub(crate) const UNREADY_EXITS_MAX: u32 = 3;
/// The prompt the server reads in one step. A stop (the brain closes the
/// request) is looked at between steps: with llama.cpp's own 2,048 a stop
/// took 14 s to be noticed while a long prompt was read on the build
/// server, with 512 it took 5 s, at the same reading speed.
const BATCH: u32 = 512;
/// How long a probe waits for the server's answer. The server answers its
/// health at once, loading or not; a probe that gets none is "not yet".
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// The log is cut back to its last [`LOG_KEEP`] bytes when it passes this:
/// it is on the ephemeral tmpfs, and the server writes lines for every
/// request.
const LOG_MAX: u64 = 8 * 1024 * 1024;
const LOG_KEEP: u64 = 1024 * 1024;
/// How much of the log's end is read for the line an exit is explained by.
const LOG_LAST_LINE_WINDOW: u64 = 4096;
/// The kernel ends the process with the highest score first.
const OOM_SCORE_ADJ: &str = "1000";
/// Why no model server runs while the kernel line switches native models off.
const SWITCHED_OFF: &str = "native models are switched off on the kernel line (embra.native=0)";
/// The reason the first record of a boot gives for a model that is asked
/// for ([`Keeper::announce`]): the reconcile loop, which starts the server,
/// begins once the services are up.
pub(crate) const BEFORE_THE_SERVICES: &str = "embrad starts the model server once the services are up";
/// How many ticks the program's answer to the backend's question is looked
/// for before the question is ended: two minutes. With the CPU backends alone
/// the program answers in a fraction of a second (20 ms once its files were
/// read, about a second before). It loads the GPU backends as well, and their
/// libraries are read first: in a VM's boot an answer took 8 s with Vulkan's
/// and 16 s with CUDA's as well, from a disk far faster than a USB stick. A
/// start that waits for the list waits as long as the question runs: the
/// wait ends at the answer, and a model started on the processor stays there
/// until its next start.
pub(crate) const BACKEND_TICKS_MAX: u32 = 24;

/// How often a start asks the program once more because its last answer left
/// out a GPU this machine has for it ([`missing_gpu`]). llama.cpp's Vulkan
/// backend gives up as a whole on any error of its start, so one device's
/// failure costs the list every device, and nothing in the answer says why.
/// One more question costs the start one more look.
pub(crate) const REASKS_A_START: u32 = 1;

/// How many answers of a boot may leave out a GPU that the image perhaps has
/// no driver to run a model on ([`Missing::sure`]) before the program is
/// taken at its word: the first is asked about once more, the second stands.
const UNSURE_MISSES_MAX: u32 = 2;

/// How many lines of an answer that left a GPU out go to the log with it.
const ANSWER_LINES_LOGGED: usize = 12;

/// The kernel drivers whose GPUs the image's Vulkan drivers run a model on,
/// each with Mesa's name for its Vulkan driver: RADV on amdgpu's GPUs, ANV on
/// Intel's under i915 and under xe, Venus on a virtual machine's virtio-gpu
/// (sysfs names such a card's device driver by its transport).
/// `buildroot/external.mk` builds the three, in both images, and
/// `assert_mesa_runtime` holds each to them (guard
/// `the_vulkan_table_names_the_drivers_the_image_is_held_to`). ANV runs
/// Intel's GPUs from Skylake on: an older one is under i915 too, and is
/// rightly on no list. A virtio-gpu counts where its hypervisor offers it
/// Vulkan, which the card itself says ([`vulkan_gpus`]).
const VULKAN_DRIVERS: [(&str, &str); 5] = [("amdgpu", "amd"), ("i915", "intel"), ("xe", "intel"), ("virtio-pci", "virtio"), ("virtio-mmio", "virtio")];

/// The GPU backends of the server's build, by their files in the backends'
/// directory: Vulkan's for AMD's and Intel's GPUs, CUDA's for NVIDIA's.
const VULKAN_BACKEND_FILE: &str = "libggml-vulkan.so";
const CUDA_BACKEND_FILE: &str = "libggml-cuda.so";
const GPU_BACKEND_FILES: [&str; 2] = [VULKAN_BACKEND_FILE, CUDA_BACKEND_FILE];
/// How much of the answer is read: three lines, the loader's among them.
const BACKEND_ANSWER_MAX: u64 = 64 * 1024;

/// Where the keeper reads and writes; a test passes its own.
#[derive(Clone, Debug)]
pub(crate) struct Paths {
    pub settings: PathBuf,
    pub status: PathBuf,
    pub models: PathBuf,
    pub log: PathBuf,
    pub server: PathBuf,
    /// Where the program's answer to the backend's question is written,
    /// until it is read.
    pub backend_answer: PathBuf,
    /// The server's backends ([`native::BACKEND_DIR`]): whether the build has
    /// a GPU backend.
    pub backend_dir: PathBuf,
    /// The device nodes: whether the kernel has a GPU's.
    pub dev: PathBuf,
    /// The kernel's DRM class in sysfs: which driver a render node's device
    /// has.
    pub sys_drm: PathBuf,
    /// Where the server's GPU drivers keep what they compile
    /// ([`native::SHADER_CACHE_DIR`]).
    pub cache: PathBuf,
    /// What a virtual machine's own card offers, asked of its render node
    /// ([`embra_boot::virtual_gpu::ask`]); a test has cards of its own.
    pub ask_card: crate::display::Ask,
    /// The socket the server listens on and the keeper asks at
    /// ([`native::SOCKET_PATH`]).
    pub socket: PathBuf,
    /// The server's key ([`native::KEY_PATH`]): made anew at every start,
    /// handed to the server by its path.
    pub key: PathBuf,
}

impl Paths {
    pub(crate) fn os() -> Self {
        Paths {
            settings: PathBuf::from(native::SETTINGS_PATH),
            status: PathBuf::from(native::STATUS_PATH),
            models: PathBuf::from(native::MODELS_DIR),
            log: PathBuf::from(native::LOG_PATH),
            server: PathBuf::from(native::SERVER_PATH),
            // Beside the status, on the same tmpfs.
            backend_answer: PathBuf::from(native::STATUS_PATH).with_file_name("native-model-backend-answer"),
            backend_dir: PathBuf::from(native::BACKEND_DIR),
            dev: PathBuf::from("/dev"),
            sys_drm: PathBuf::from("/sys/class/drm"),
            cache: PathBuf::from(native::SHADER_CACHE_DIR),
            ask_card: virtual_gpu::ask,
            socket: PathBuf::from(native::SOCKET_PATH),
            key: PathBuf::from(native::KEY_PATH),
        }
    }
}

/// What the settings said at a tick.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Followed {
    /// The record could not be taken: the reason.
    Refused(String),
    /// No model is asked for.
    Nothing,
    /// A model and its window, and whether its image file is there to be
    /// given to the server.
    Model(Wanted, bool),
}

struct Server {
    child: Child,
    wanted: Wanted,
    /// It was started with the model's image file.
    images: bool,
    /// It answered its health once.
    ready: bool,
    /// The GPU it runs the model on; `None`, the processor.
    device: Option<native::Device>,
}

/// `CAP_SYS_MODULE` (the kernel's `linux/capability.h`): to load and unload
/// kernel modules.
const CAP_SYS_MODULE: libc::c_ulong = 16;
/// `CAP_MKNOD`: to make a device's node.
const CAP_MKNOD: libc::c_ulong = 27;
/// What the server's program may not do, with the reason in
/// [`server_program`].
const NOT_THE_SERVERS: [libc::c_ulong; 2] = [CAP_SYS_MODULE, CAP_MKNOD];

/// The server's program, for the server and for the question: without an
/// environment, and unable to bring a kernel module in, as is every program
/// it starts. NVIDIA's libraries, which the CUDA backend brings into the
/// program, do so in two ways when a program of root's starts and the
/// module is not loaded: they make `/dev/nvidiactl` and open it, at which
/// the kernel itself asks for the module of that device number, and they
/// run `modprobe` for `nvidia-uvm`. On a machine with no such GPU that was
/// the module loaded and refused at every start, sixteen error lines of the
/// kernel each time; under `embra.gpu=0` on a machine with one it was the
/// module loaded all the same, and the model on the GPU at the server's next
/// start. embrad alone loads a GPU's module and makes its nodes (`gpu.rs`),
/// and a program that finds them needs neither capability.
///
/// The two leave the bounding set between the fork and the exec: a program
/// of root's has no capability its bounding set lacks, and the set is
/// inherited and never grows.
fn server_program(server: &Path) -> Command {
    let mut command = Command::new(server);
    command.env_clear();
    embra_boot::exec::stdio_alone(command.as_std_mut());
    // SAFETY: the closure runs in the child between the fork and the exec and
    // makes two system calls, prctl and geteuid, both async-signal-safe; it
    // allocates nothing and takes no lock.
    unsafe {
        command.pre_exec(|| {
            let none: libc::c_ulong = 0;
            for capability in NOT_THE_SERVERS {
                // Only root changes its bounding set. Another user's program
                // (a test's stand-in) has no capability to lose.
                if libc::prctl(libc::PR_CAPBSET_DROP, capability, none, none, none) != 0 && libc::geteuid() == 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    command
}

/// Where the server's GPU drivers keep what they compile, each in a
/// directory of its own under `cache`: Mesa's shaders and CUDA's kernels
/// from PTX. The server has no `HOME`, and without these each driver would
/// look under root's home on the read-only root and keep nothing: Mesa
/// says so in the server's log (`Failed to create /root/.cache for shader
/// cache (Read-only file system)---disabling`), and every start compiled
/// again what the model's first calls needed. Measured with llama.cpp
/// 1.1.1's Vulkan backend: 51 of the 58 pipelines the 4B's start and first
/// calls compile took Mesa's RADV 3.3 s for the Radeon 8060S's GPU (gfx1151,
/// compiled on a Ryzen 7 5800X), and 5 ms from its cache; on NVIDIA's own
/// Vulkan driver the 58 took 25 s, and 31 ms from its cache.
fn cache_env(cache: &Path) -> [(&'static str, PathBuf); 2] {
    [("MESA_SHADER_CACHE_DIR", cache.join("mesa")), ("CUDA_CACHE_PATH", cache.join("cuda"))]
}

/// Whether this machine may run a model on a GPU: the server's build has a
/// GPU backend, and the kernel a GPU's node (a DRM render node, NVIDIA's
/// device).
fn gpu_may_run(paths: &Paths) -> bool {
    let backend = GPU_BACKEND_FILES.iter().any(|file| paths.backend_dir.join(file).exists());
    backend && (has_render_node(paths) || has_nvidia_node(paths))
}

/// The kernel has a DRM render node: a GPU a Vulkan driver may serve.
fn has_render_node(paths: &Paths) -> bool {
    std::fs::read_dir(paths.dev.join("dri")).is_ok_and(|d| d.flatten().any(|e| e.file_name().to_string_lossy().starts_with("renderD")))
}

/// NVIDIA's device is there: embrad loaded its module and made its nodes.
fn has_nvidia_node(paths: &Paths) -> bool {
    paths.dev.join("nvidia0").exists()
}

/// The render nodes whose GPU one of the image's Vulkan drivers runs
/// ([`VULKAN_DRIVERS`]), each as `renderD128 (amdgpu)`: sysfs names the
/// kernel driver of a node's device. A virtual machine's own card is one of
/// them only where its hypervisor offers it Vulkan: the card is asked, and
/// one that offers none, or that cannot be asked, runs no model and is
/// missed by nobody.
fn vulkan_gpus(paths: &Paths) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(paths.dev.join("dri")) else { return Vec::new() };
    let mut found: Vec<String> = dir
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("renderD") {
                return None;
            }
            let driver = std::fs::read_link(paths.sys_drm.join(&name).join("device/driver")).ok()?.file_name()?.to_string_lossy().into_owned();
            if !VULKAN_DRIVERS.iter().any(|(kernel, _)| *kernel == driver) {
                return None;
            }
            if let Some(kind) = virtual_gpu::Kind::of_driver(&driver) {
                let offers_vulkan = (paths.ask_card)(kind, &entry.path()).is_ok_and(|offer| offer.vulkan);
                if !offers_vulkan {
                    return None;
                }
            }
            Some(format!("{name} ({driver})"))
        })
        .collect();
    found.sort();
    found
}

/// A GPU this machine has for the server's program and its answer leaves
/// out.
#[derive(Debug, PartialEq, Eq)]
struct Missing {
    /// In words, for the log.
    what: String,
    /// The GPU is one the program runs a model on: it is asked about again
    /// with every start. Otherwise it may be one no driver of the image
    /// runs a model on, and the program is asked once more and then taken
    /// at its word for the boot ([`UNSURE_MISSES_MAX`]).
    sure: bool,
}

/// What the program's answer leaves out that this machine has for it;
/// `None` when nothing is missing. Three cases, each read from the kernel's
/// nodes and from the answer itself:
///
/// - The list did not come: the program was ended, or it ended before its
///   list (`how`).
/// - NVIDIA's device is there, which embrad makes for a module it loaded,
///   and the list names no CUDA device.
/// - The kernel has a render node under a driver the image has a Vulkan
///   driver for ([`VULKAN_DRIVERS`]), and the list names no Vulkan device.
///   llama.cpp's Vulkan backend gives up as a whole on any error of its
///   start, and Vulkan's own loader calls it an error when no driver finds
///   a GPU: an answer has no line that tells a failure from a machine whose
///   GPU no driver runs. So this one is not sure.
fn missing_gpu(paths: &Paths, answer: &str, devices: &[native::Device], how: &str) -> Option<Missing> {
    let built = |file: &str| paths.backend_dir.join(file).exists();
    let vulkan = if built(VULKAN_BACKEND_FILE) { vulkan_gpus(paths) } else { Vec::new() };
    let nvidia = built(CUDA_BACKEND_FILE) && has_nvidia_node(paths);
    if vulkan.is_empty() && !nvidia {
        return None;
    }
    if !native::answer_has_the_list(answer) {
        return Some(Missing { what: format!("its list of GPUs did not come ({how})"), sure: true });
    }
    let lists = |prefix: &str| devices.iter().any(|d| d.name.starts_with(prefix));
    let cuda = nvidia && !lists("CUDA");
    let mut what = Vec::new();
    if cuda {
        what.push("no CUDA device is on its list, and NVIDIA's device node is there".to_string());
    }
    if !vulkan.is_empty() && !lists("Vulkan") {
        what.push(format!("no Vulkan device is on its list, and the kernel has {}", vulkan.join(", ")));
    }
    (!what.is_empty()).then(|| Missing { what: what.join("; "), sure: cuda })
}

/// A device in the words of a log line and of `/native`.
fn device_words(device: Option<&native::Device>) -> String {
    match device {
        Some(d) => format!("on {} ({})", d.name, d.description),
        None => "on the processor".to_string(),
    }
}

/// Where the question to the server's own program stands: which CPU backend
/// its loader takes on this processor, and which GPUs it can run a model on.
/// A processor does not change while the machine runs: a program that named
/// its backend is asked again only for a GPU its answer left out
/// ([`missing_gpu`]).
enum Backend {
    /// Nobody asked yet: the tick that finds a server running asks.
    Unasked,
    /// The question runs: the program, and the ticks it was looked at since.
    Asked(Child, u32),
    /// The program answered and named one (`haswell`, `armv8.2_2`):
    /// [`Keeper::backend_name`] holds it.
    Named,
    /// The program named none, or could not be asked. The next start of a
    /// server asks once more.
    Unnamed,
}

pub(crate) struct Keeper {
    enabled: bool,
    paths: Paths,
    /// The settings as the last tick read them.
    followed: Option<Followed>,
    server: Option<Server>,
    /// Exits since the settings changed, for the status.
    exits: u32,
    /// Exits since the settings changed or a server answered.
    unready_exits: u32,
    /// How the last run ended, or why a start failed; empty when a server
    /// answered since, and when the settings changed.
    last_end: String,
    /// The same in a few words, for the sentence of a server that is left
    /// alone, which says the rest itself.
    last_how: String,
    /// What was last written, so that a tick with nothing new writes nothing.
    published: Option<Status>,
    backend: Backend,
    /// The backend the program named last, for the status. A processor does
    /// not change while the machine runs, so the name stands while the
    /// program is asked again for its GPUs.
    backend_name: Option<String>,
    /// How many ticks the program's answer is looked for
    /// ([`BACKEND_TICKS_MAX`]; a test sets its own).
    backend_ticks_max: u32,
    /// A model may run on a GPU in this boot (`embra.nativegpu`).
    gpu: bool,
    /// The GPUs the program listed last; `None` before its first answer.
    devices: Option<Vec<native::Device>>,
    /// The last answer left out a GPU this machine has for it
    /// ([`missing_gpu`]): the next start asks once more.
    missed: bool,
    /// How many answers of this boot left out a GPU that is not sure
    /// ([`UNSURE_MISSES_MAX`]).
    unsure_misses: u32,
    /// How often the start that is due asked once more
    /// ([`REASKS_A_START`]).
    reasked_for_start: u32,
    /// A question had to be ended in this boot: no start waits for one
    /// again. The program is still asked, beside the server.
    ended_once: bool,
    /// A server on a GPU ended before it answered: the next start of these
    /// settings is on the processor.
    gpu_failed: bool,
    /// The boot asks for the draft (`embra.nativedraft=on`): a model whose
    /// file carries the block is started with [`draft_args`].
    draft: bool,
}

/// The server's arguments: one file, one name, one window, one slot, on its
/// socket (a `--host` that ends in `.sock` is a path to llama.cpp's server,
/// which then opens no port), without the web page, and no web page of any
/// origin answered
/// (`--cors-origins localhost`: same-origin requests alone, and a request
/// without an `Origin`, which is every one of the brain's and embrad's; the
/// server's default, `*`, answers a page of any site the machine's browser
/// shows, and its log says so at every start); the GPU it runs the model on, or none,
/// with the model fitted into that GPU's memory as llama.cpp fits it, a
/// margin of it left free (`native::FIT_TARGET_MIB`). Every one is named,
/// so that no default of a later llama.cpp moves the server.
pub(crate) fn server_args(wanted: &Wanted, paths: &Paths, images: bool, device: Option<&native::Device>) -> Vec<String> {
    let fit_target = native::FIT_TARGET_MIB.to_string();
    let key = paths.key.to_string_lossy();
    [
        "--host",
        &paths.socket.to_string_lossy(),
        "-m",
        &wanted.model.file_path(&paths.models).to_string_lossy(),
        "-a",
        wanted.model.id,
        "-c",
        &wanted.context.to_string(),
        "-np",
        "1",
        "-b",
        &BATCH.to_string(),
        "--ctx-checkpoints",
        &native::CHECKPOINTS_MAX.to_string(),
        "--cache-ram",
        // What it may keep of earlier prompts: a function of the window,
        // which the brain reads too when it says what a model takes.
        &wanted.model.cache_mib(wanted.context).to_string(),
        // The build has no web page; the switch says so to the server too.
        // `--no-webui` is the name llama.cpp 1.0.0 calls deprecated.
        "--no-ui",
        "--cors-origins",
        "localhost",
        "--device",
        device.map_or("none", |d| d.name.as_str()),
        "--fit",
        "on",
        "--fit-target",
        &fit_target,
        // The key by its path: an argument is read by any process.
        "--api-key-file",
        &key,
    ]
    .iter()
    .map(|s| s.to_string())
    .chain(if images { image_args(wanted, paths) } else { Vec::new() })
    .collect()
}

/// What the server is told more in a boot that asks for the draft
/// (`embra.nativedraft=on`), for a model whose file carries the block
/// (`NativeModel::drafts`): the model drafts tokens ahead of itself from
/// that block and checks a draft in one step, with llama.cpp's own number
/// of tokens a draft. Nothing for another model, whose server would end at
/// its start. A boot has to ask because a draft wrote slower wherever it was
/// measured but once: Qwen4 35B-A3B on a processor (every setting of the
/// draft slower than none), the same model shared between a 12 GB GPU and
/// the processor (3.6 to 18 tokens a second against 23 to 30), and the 4B
/// whole on that GPU as fast as without, faster in one long answer.
pub(crate) fn draft_args(model: &native::NativeModel) -> Vec<String> {
    if model.drafts { vec!["--spec-type".to_string(), "draft-mtp".to_string()] } else { Vec::new() }
}

/// What the server is told of the model's image file: the file, and how
/// many tokens it makes of an image, the fewest and the most alike
/// (`NativeModel::image_tokens`).
fn image_args(wanted: &Wanted, paths: &Paths) -> Vec<String> {
    let tokens = wanted.model.image_tokens.to_string();
    vec![
        "--mmproj".to_string(),
        wanted.model.path_of(Part::Images, &paths.models).to_string_lossy().into_owned(),
        "--image-min-tokens".to_string(),
        tokens.clone(),
        "--image-max-tokens".to_string(),
        tokens,
    ]
}

/// How a run ended, in words: the exit code, or the signal with what it
/// usually means here.
fn ended_words(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(9)) => "signal 9: killed, by the kernel when memory ran out or by hand".to_string(),
        (None, Some(4)) => "signal 4: an instruction this processor does not have".to_string(),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "no status".to_string(),
    }
}

/// The last line of the log that says something, for an exit's reason.
fn last_log_line(log: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(log).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(LOG_LAST_LINE_WINDOW))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    String::from_utf8_lossy(&tail).lines().rev().map(str::trim).find(|line| !line.is_empty()).map(str::to_string)
}

/// Cut the log back to its end when it passed [`LOG_MAX`].
pub(crate) fn trim_log(log: &Path) {
    cut_back(log, LOG_MAX, LOG_KEEP);
}

/// A log that passed `max` bytes cut back to its last `keep`. Its program
/// appends, so what it writes next follows what is kept.
pub(crate) fn cut_back(log: &Path, max: u64, keep: u64) {
    use std::io::{Read, Seek, SeekFrom, Write};
    let Ok(len) = std::fs::metadata(log).map(|m| m.len()) else { return };
    if len <= max {
        return;
    }
    let Ok(mut file) = crate::supervisor::log_again().read(true).append(true).open(log) else { return };
    let mut kept = Vec::new();
    if file.seek(SeekFrom::Start(len.saturating_sub(keep))).is_err() || file.read_to_end(&mut kept).is_err() {
        return;
    }
    if file.set_len(0).is_ok() {
        let size = |bytes: u64| if bytes >= 1 << 20 { format!("{} MiB", bytes >> 20) } else { format!("{} KiB", bytes >> 10) };
        let _ = writeln!(file, "[embrad] the log passed {}; its last {} follows", size(max), size(keep));
        let _ = file.write_all(&kept);
    }
}

/// The start of a small file as text: the program's answer. Empty when it
/// cannot be read.
fn read_start(path: &Path, max: u64) -> String {
    use std::io::Read;
    let mut start = Vec::new();
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.take(max).read_to_end(&mut start);
    }
    String::from_utf8_lossy(&start).into_owned()
}

/// Why no server runs for settings that could not be taken.
fn not_taken(reason: &str) -> String {
    format!("the settings were not taken ({reason})")
}

/// The status to write, or `None` when it is what was written last. `since`
/// says when the state began: it moves when anything of the state does, and
/// stays when the one thing new is the backend's name, which arrives a tick
/// after the server it is about and is no new state.
fn to_publish(last: Option<&Status>, mut status: Status, now: u64) -> Option<Status> {
    let Some(last) = last else {
        status.since = now;
        return Some(status);
    };
    status.since = last.since;
    if *last == status {
        return None;
    }
    let but_for_the_backend = Status { backend: last.backend.clone(), ..status.clone() };
    if but_for_the_backend != *last {
        status.since = now;
    }
    Some(status)
}

/// What embrad's log says right before it asks a server without its key
/// (`refuses_without_key`): the server logs that request as `Invalid API
/// Key`, and this line says beside it that the request is embrad's check,
/// made once a server answers, and no other process's: the brain sends the
/// key with every request.
pub(crate) const KEYLESS_CHECK_LINE: &str = "native model: asking the model server for /props without its key, which it must refuse: its log says \"Invalid API Key\" for this request, embrad's check that the key is in force";

/// Whether the server refuses a request that carries no key: `GET /props`,
/// which llama.cpp answers only with the key once the model is loaded.
/// `Some(true)` for 401, `Some(false)` for an answer, `None` without one.
async fn refuses_without_key(socket: &Path) -> Option<bool> {
    let head = head_of(socket, "/props").await?;
    Some(head.lines().next()?.split_whitespace().nth(1)? == "401")
}

/// One question to the server's health: whether it answers 200. Loading, it
/// answers 503; not listening yet, there is no socket, or nobody at it.
async fn answers(socket: &Path) -> bool {
    head_of(socket, "/health").await.is_some_and(|head| crate::supervisor::is_http_200(&head))
}

/// The beginning of the server's answer to a `GET` that carries no key;
/// `None` when none came in [`PROBE_TIMEOUT`].
async fn head_of(socket: &Path, path: &str) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let ask = async {
        let mut stream = tokio::net::UnixStream::connect(socket).await.ok()?;
        stream.write_all(format!("GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").as_bytes()).await.ok()?;
        let mut buf = vec![0u8; 1024];
        let n = stream.read(&mut buf).await.ok()?;
        Some(String::from_utf8_lossy(&buf[..n]).into_owned())
    };
    tokio::time::timeout(PROBE_TIMEOUT, ask).await.ok().flatten()
}

impl Keeper {
    /// The keeper of this machine; `enabled` and `gpu` are the kernel line's
    /// words (`Cmdline::native`, `Cmdline::native_gpu`).
    pub(crate) fn new(enabled: bool, gpu: bool) -> Self {
        Self::with_paths(enabled, gpu, Paths::os())
    }

    pub(crate) fn with_paths(enabled: bool, gpu: bool, paths: Paths) -> Self {
        Keeper {
            enabled,
            paths,
            followed: None,
            server: None,
            exits: 0,
            unready_exits: 0,
            last_end: String::new(),
            last_how: String::new(),
            published: None,
            backend: Backend::Unasked,
            backend_name: None,
            backend_ticks_max: BACKEND_TICKS_MAX,
            gpu,
            devices: None,
            missed: false,
            unsure_misses: 0,
            reasked_for_start: 0,
            ended_once: false,
            gpu_failed: false,
            draft: false,
        }
    }

    /// Whether this boot asks for the draft (`Cmdline::native_draft`).
    pub(crate) fn drafting(mut self, draft: bool) -> Self {
        self.draft = draft;
        self
    }

    /// The server's process.
    pub(crate) fn pid(&self) -> Option<u32> {
        self.server.as_ref().and_then(|s| s.child.id())
    }

    /// The keeper's processes, for the reaper to leave alone: the server,
    /// and the program while it is asked for its backend.
    pub(crate) fn pids(&self) -> Vec<u32> {
        let asked = match &self.backend {
            Backend::Asked(program, _) => program.id(),
            Backend::Unasked | Backend::Named | Backend::Unnamed => None,
        };
        self.pid().into_iter().chain(asked).collect()
    }

    /// The settings as the keeper follows them.
    fn settings(&self) -> Followed {
        match native::read_settings(&self.paths.settings) {
            Err(reason) => Followed::Refused(reason),
            Ok(None) => Followed::Nothing,
            Ok(Some(wanted)) => Followed::Model(wanted, native::installed_part(wanted.model, Part::Images, &self.paths.models) == Installed::Verified),
        }
    }

    /// The first record of a boot, written before any service starts
    /// (`Supervisor::announce_model_server`): what the settings ask, as the
    /// first look will find it, with nothing started and no program asked.
    /// A model that can be started is `starting`. The brain starts after
    /// this and reads the record from its first request on: without one it
    /// took the machine for one without embrad and sent the request where
    /// nobody listens until the reconcile loop's first look has started the
    /// server (a resume briefing at a boot did, and was cut).
    pub(crate) fn announce(&mut self) {
        if !self.enabled {
            self.publish(ServiceState::Disabled, None, SWITCHED_OFF.to_string());
            return;
        }
        match self.settings() {
            Followed::Refused(reason) => self.publish(ServiceState::Unavailable, None, not_taken(&reason)),
            Followed::Nothing => self.publish(ServiceState::Off, None, String::new()),
            Followed::Model(wanted, _) => match self.file_of(&wanted) {
                Ok(()) => self.publish(ServiceState::Starting, Some(wanted), BEFORE_THE_SERVICES.to_string()),
                Err(why) => self.publish(ServiceState::Unavailable, Some(wanted), why),
            },
        }
    }

    /// One look at the settings and at the server. Never waits for a model
    /// to load; ending a server takes its grace at most.
    pub(crate) async fn tick(&mut self) {
        if !self.enabled {
            self.publish(ServiceState::Disabled, None, SWITCHED_OFF.to_string());
            return;
        }
        // Whatever the settings say by now: a program that was asked is
        // looked at until it has answered, and collected.
        self.look_at_the_answer().await;
        let followed = self.settings();
        if self.followed.as_ref() != Some(&followed) {
            // Other settings: what ran for the ones before ends, and every
            // count begins again.
            self.stop().await;
            (self.exits, self.unready_exits) = (0, 0);
            self.last_end.clear();
            self.last_how.clear();
            self.gpu_failed = false;
            self.followed = Some(followed.clone());
        }
        let wanted = match followed {
            Followed::Refused(reason) => {
                self.publish(ServiceState::Unavailable, None, not_taken(&reason));
                return;
            }
            Followed::Nothing => {
                self.publish(ServiceState::Off, None, String::new());
                return;
            }
            Followed::Model(wanted, images) => (wanted, images),
        };
        let (wanted, images) = wanted;
        self.look_at_the_server().await;
        // Why no server can be started for these settings now, when one cannot.
        let mut waits_for = None;
        let mut starting = false;
        if self.server.is_none() && self.unready_exits < UNREADY_EXITS_MAX {
            match self.file_of(&wanted) {
                Ok(()) if self.waits_for_the_devices() => starting = true,
                Ok(()) => self.start(wanted, images),
                Err(why) => waits_for = Some(why),
            }
        }
        if self.server.is_some() && matches!(self.backend, Backend::Unasked) {
            self.ask_for_the_backend();
        }
        trim_log(&self.paths.log);
        let (state, reason) = match (&self.server, waits_for) {
            (Some(server), _) if server.ready => (ServiceState::Ready, String::new()),
            // A start after an exit says how the run before ended.
            (Some(_), _) => (ServiceState::Loading, self.last_end.clone()),
            (None, Some(why)) => (ServiceState::Unavailable, why),
            (None, None) if starting => (ServiceState::Starting, "the model server's program is asked which GPU it can run the model on".to_string()),
            (None, None) if self.unready_exits >= UNREADY_EXITS_MAX => (
                ServiceState::Halted,
                format!(
                    "the model server ended {} times before it answered ({}); nothing more is tried until the settings change",
                    self.unready_exits, self.last_how
                ),
            ),
            // A start that failed, below the count.
            (None, None) => (ServiceState::Unavailable, self.last_end.clone()),
        };
        self.publish(state, Some(wanted), reason);
    }

    /// Whether the model's file can be started from: verified, as the record
    /// beside it says. The error is the sentence the status carries: what is
    /// wrong with the file, or that a job is at it (`native::job_running`).
    ///
    /// Before the file, the model's terms: a model that comes with a policy
    /// on its use is loaded only where the operator accepted it
    /// (`native::terms_of`: the brain records it, beside the settings).
    /// A STATE that was restored from before the acceptance has the files
    /// on DATA and no record: the server is not started, and the status
    /// says the two commands. An acceptance is found at the next tick.
    fn file_of(&self, wanted: &Wanted) -> Result<(), String> {
        let id = wanted.model.id;
        if !native::terms_settled(wanted.model, &native::terms_dir(&self.paths.settings)) {
            return Err(native::terms_open_words(wanted.model).unwrap_or_else(|| format!("the terms of {id} are not accepted on this machine")));
        }
        let at_work = native::job_running(&self.paths.models);
        match native::installed(wanted.model, &self.paths.models) {
            Installed::Verified => Ok(()),
            Installed::No | Installed::Partial(_) if at_work => Err(format!("{id} is being installed")),
            Installed::Unverified(_) if at_work => Err(format!("{id} is being checked")),
            Installed::No => Err(format!("{id} is not installed")),
            Installed::Partial(_) => Err(format!("{id} is not installed: its download stopped")),
            // With the way on: a turn, `/native` and the provider pill
            // carry this sentence.
            Installed::Unverified(why) => Err(format!("{id} cannot be used: {why}; /native install {id} checks it again and replaces a file that is not this release's")),
        }
    }

    /// Whether a start waits for the program's list of GPUs, on a machine
    /// that may run a model on one. The program is asked here: for the first
    /// start of a boot, and once more for a start while its last answer left
    /// out a GPU this machine has for it ([`REASKS_A_START`]). The start
    /// waits as long as the question runs, which
    /// [`Keeper::look_at_the_answer`] bounds. Once a question had to be
    /// ended, no start of this boot waits again: the program is asked beside
    /// the server then ([`Keeper::start`]), and its answer serves the start
    /// after it.
    fn waits_for_the_devices(&mut self) -> bool {
        if !self.gpu || self.ended_once || !gpu_may_run(&self.paths) {
            return false;
        }
        if self.devices.is_some() && !self.missed {
            return false;
        }
        if matches!(self.backend, Backend::Asked(..)) {
            return true;
        }
        if self.devices.is_some() {
            if self.reasked_for_start >= REASKS_A_START {
                return false;
            }
            self.reasked_for_start += 1;
        }
        self.ask_for_the_backend();
        matches!(self.backend, Backend::Asked(..))
    }

    /// Whether the server ended, and whether one that loads answers by now.
    async fn look_at_the_server(&mut self) {
        let Some(server) = &mut self.server else { return };
        match server.child.try_wait() {
            Ok(Some(status)) => {
                use std::os::unix::process::ExitStatusExt;
                let mut how = ended_words(status);
                // What it said last explains an error and a crash. Killed, it
                // said nothing about it: its last line is an ordinary one.
                if status.signal() != Some(libc::SIGKILL)
                    && let Some(line) = last_log_line(&self.paths.log)
                {
                    how.push_str(&format!("; its last line: {line}"));
                }
                let reason = format!("the model server ended ({how})");
                warn!("native model: {reason}");
                self.last_how = how;
                self.exits += 1;
                if !server.ready {
                    self.unready_exits += 1;
                    // One that could not run the model on its GPU is started
                    // on the processor next.
                    if let Some(device) = &server.device {
                        warn!("native model: the model server ended before it answered {}; it is started on the processor next", device_words(Some(device)));
                        self.gpu_failed = true;
                    }
                }
                self.last_end = reason;
                self.server = None;
            }
            Ok(None) => {
                if !server.ready && answers(&self.paths.socket).await {
                    // Its key in force: a request without it is refused. A
                    // server that answers one is ended, and the next start
                    // has a new key; one that does not say yet is asked at
                    // the next look.
                    info!("{KEYLESS_CHECK_LINE}");
                    match refuses_without_key(&self.paths.socket).await {
                        Some(true) => {}
                        None => return,
                        Some(false) => {
                            let reason = "the model server answered a request without its key, and was ended".to_string();
                            warn!("native model: {reason}");
                            self.last_how = "it answered without its key".to_string();
                            self.last_end = reason;
                            self.exits += 1;
                            self.unready_exits += 1;
                            self.stop().await;
                            return;
                        }
                    }
                    server.ready = true;
                    self.unready_exits = 0;
                    self.last_end.clear();
                    self.last_how.clear();
                    info!("native model: {} answers on {}", server.wanted.model.id, self.paths.socket.display());
                }
            }
            Err(e) => warn!("native model: the model server's state could not be read: {e}"),
        }
    }

    /// Ask the server's program which backend its loader takes on this
    /// processor ([`native::BACKEND_QUESTION`]): a run of its own, without
    /// an environment, its two streams into one small file. Not waited for.
    fn ask_for_the_backend(&mut self) {
        if let Some(dir) = self.paths.backend_answer.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let answer = std::fs::File::create(&self.paths.backend_answer).and_then(|f| Ok((f.try_clone()?, f)));
        let asked = answer.and_then(|(out, err)| {
            server_program(&self.paths.server)
                .args(native::BACKEND_QUESTION)
                .stdin(Stdio::null())
                .stdout(Stdio::from(out))
                .stderr(Stdio::from(err))
                .kill_on_drop(true)
                .spawn()
        });
        self.backend = match asked {
            Ok(program) => Backend::Asked(program, 0),
            Err(e) => {
                warn!("native model: {} could not be asked which backend it takes on this processor ({e})", self.paths.server.display());
                let _ = std::fs::remove_file(&self.paths.backend_answer);
                // Nor which GPUs it can run on: the processor, then.
                self.devices.get_or_insert_with(Vec::new);
                Backend::Unnamed
            }
        };
    }

    /// Whether the program that was asked has answered, and what. One that
    /// has not ended after [`BACKEND_TICKS_MAX`] ticks is ended.
    async fn look_at_the_answer(&mut self) {
        let limit = self.backend_ticks_max;
        let Backend::Asked(program, ticks) = &mut self.backend else { return };
        let how = match program.try_wait() {
            Ok(Some(status)) => ended_words(status),
            Ok(None) if ticks.saturating_add(1) < limit => {
                *ticks += 1;
                return;
            }
            Ok(None) => {
                // Killed and collected here: it is this process's child.
                let _ = program.kill().await;
                self.ended_once = true;
                format!("it had not ended after {limit} looks and was ended")
            }
            Err(e) => format!("its state could not be read: {e}"),
        };
        let answer = read_start(&self.paths.backend_answer, BACKEND_ANSWER_MAX);
        let _ = std::fs::remove_file(&self.paths.backend_answer);
        let devices = native::devices_of_answer(&answer);
        // A GPU this machine has for the program and the answer leaves out:
        // said with the answer's own lines, and asked for once more.
        let missing = if self.gpu { missing_gpu(&self.paths, &answer, &devices, &how) } else { None };
        self.missed = match &missing {
            None => false,
            Some(missing) if missing.sure => true,
            Some(_) => {
                self.unsure_misses += 1;
                self.unsure_misses < UNSURE_MISSES_MAX
            }
        };
        if let Some(missing) = &missing {
            let server = self.paths.server.display();
            if self.missed {
                warn!("native model: asked which GPUs it can run a model on, {server} left out one this machine has: {}; it is asked once more", missing.what);
                for line in answer.lines().map(str::trim).filter(|line| !line.is_empty()).take(ANSWER_LINES_LOGGED) {
                    warn!("native model: its answer: {}", native::one_line(line));
                }
            } else if self.unsure_misses == UNSURE_MISSES_MAX {
                info!(
                    "native model: asked again, {server} says the same ({}); it is taken at its word for this boot: not every GPU of these kernel drivers has a driver in the image that runs a model",
                    missing.what
                );
            }
        }
        if native::answer_has_the_list(&answer) {
            if self.devices.as_ref() != Some(&devices) {
                let listed: Vec<String> = devices.iter().map(|d| format!("{} ({}, {} MiB{})", d.name, d.description, d.total_mib, if d.unified { ", the machine's memory" } else { "" })).collect();
                info!("native model: the model server can run a model on {}", if listed.is_empty() { "no GPU".to_string() } else { listed.join(", ") });
            }
            self.devices = Some(devices);
        } else {
            // No list: what an earlier answer listed stands, and a start
            // that waited goes on without one.
            self.devices.get_or_insert_with(Vec::new);
        }
        self.backend = match native::backend_of_answer(&answer) {
            Some(name) => {
                if self.backend_name.as_deref() != Some(name) {
                    info!(
                        "native model: on this processor the model server takes the {name} backend ({}/{}{name}{})",
                        native::BACKEND_DIR,
                        native::BACKEND_FILE_PREFIX,
                        native::BACKEND_FILE_SUFFIX
                    );
                    self.backend_name = Some(name.to_string());
                }
                Backend::Named
            }
            None => {
                let said = answer.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("nothing");
                warn!(
                    "native model: {} named no backend when asked ({how}; it said: {}){}",
                    self.paths.server.display(),
                    native::one_line(said),
                    if self.backend_name.is_none() { "; the status carries none" } else { "" }
                );
                Backend::Unnamed
            }
        };
    }

    /// Start the server for `wanted`, with the model's image file when
    /// `images` says it is there. A start that fails counts as a run that
    /// ended before it answered.
    fn start(&mut self, wanted: Wanted, images: bool) {
        let log = {
            use std::os::unix::fs::OpenOptionsExt;
            // Root's alone, as every service's log.
            crate::supervisor::log_again().create(true).append(true).mode(0o600).open(&self.paths.log)
        };
        let (out, err) = match log.and_then(|f| Ok((f.try_clone()?, f))) {
            Ok((a, b)) => (Stdio::from(a), Stdio::from(b)),
            Err(_) => (Stdio::null(), Stdio::null()),
        };
        // The GPU the program listed first by `chosen_device`, unless the
        // line says no GPU or one ended before it answered.
        let device = if self.gpu && !self.gpu_failed { self.devices.as_deref().and_then(native::chosen_device).cloned() } else { None };
        let drafts = self.draft && wanted.model.drafts;
        let cache = cache_env(&self.paths.cache);
        for (_, dir) in &cache {
            if let Err(e) = std::fs::create_dir_all(dir) {
                warn!("native model: {} cannot keep what the GPU's driver compiles ({e}); it compiles it again at the next start", dir.display());
            }
        }
        // The key first: a server is not started without one.
        if let Err(e) = crate::credentials::make_key(&self.paths.key) {
            self.not_started(
                format!("its key could not be written ({}: {e})", self.paths.key.display()),
                format!("the model server's key could not be written ({}: {e}); it is not started", self.paths.key.display()),
            );
            return;
        }
        // Then its place, which has to be free: a server that was killed
        // leaves its socket's file behind, and the next one could not listen
        // there. The key's directory, which is there by now, is root's alone.
        if let Err(e) = std::fs::remove_file(&self.paths.socket)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            self.not_started(
                format!("its socket's place could not be cleared ({}: {e})", self.paths.socket.display()),
                format!("the place of the model server's socket could not be cleared ({}: {e}); it is not started", self.paths.socket.display()),
            );
            return;
        }
        let mut command = server_program(&self.paths.server);
        command
            .envs(cache)
            .args(server_args(&wanted, &self.paths, images, device.as_ref()))
            .args(if self.draft { draft_args(wanted.model) } else { Vec::new() })
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .kill_on_drop(true);
        match command.spawn() {
            Ok(child) => {
                if let Some(pid) = child.id()
                    && let Err(e) = std::fs::write(format!("/proc/{pid}/oom_score_adj"), OOM_SCORE_ADJ)
                {
                    warn!("native model: the kernel was not told to end the model server first ({e})");
                }
                info!(
                    "native model: started {} for {} with a window of {} tokens, {}, {}{} (pid {})",
                    self.paths.server.display(),
                    wanted.model.id,
                    wanted.context,
                    if images { "with its image file" } else { "to read text alone: its image file is not installed" },
                    device_words(device.as_ref()),
                    if drafts { ", drafting from its own block (embra.nativedraft=on)" } else { "" },
                    child.id().map_or_else(|| "unknown".to_string(), |pid| pid.to_string())
                );
                self.server = Some(Server { child, wanted, images, ready: false, device });
                self.reasked_for_start = 0;
                // Asked once more beside this start, by the tick the start
                // belongs to: a program that named no backend, and one whose
                // list is still wanted on a machine where no start waits for
                // it any more.
                let list_wanted = self.gpu && self.ended_once && (self.missed || self.devices.is_none());
                if matches!(self.backend, Backend::Unnamed) || (list_wanted && !matches!(self.backend, Backend::Asked(..))) {
                    self.backend = Backend::Unasked;
                }
            }
            Err(e) => self.not_started(
                format!("it could not be started, {}: {e}", self.paths.server.display()),
                format!("the model server could not be started ({}: {e})", self.paths.server.display()),
            ),
        }
    }

    /// A start that came to nothing counts as a run that ended before it
    /// answered: `how` stands in the sentence of a server that is left
    /// alone, `end` is the status's reason.
    fn not_started(&mut self, how: String, end: String) {
        warn!("native model: {end}");
        self.last_how = how;
        self.last_end = end;
        self.exits += 1;
        self.unready_exits += 1;
    }

    /// End the server, if one runs: SIGTERM, then the grace every service
    /// gets.
    pub(crate) async fn stop(&mut self) {
        // In place, as the swarm service's keeper stops its own: a tick
        // that is dropped while this waits leaves the child with the
        // keeper, where one taken out first was killed with the tick.
        if let Some(server) = self.server.as_mut() {
            info!("native model: stopping the model server ({})", server.wanted.model.id);
            crate::supervisor::stop_one(&mut server.child, "the model server", crate::supervisor::STOP_GRACE).await;
        }
        self.server = None;
    }

    /// Write the status when it is not what was written last
    /// ([`to_publish`]).
    fn publish(&mut self, state: ServiceState, wanted: Option<Wanted>, reason: String) {
        let mut status = Status::of(state, 0);
        status.model = wanted.map(|w| w.model);
        status.context = wanted.map(|w| w.context);
        status.pid = if state.runs() { self.pid() } else { None };
        status.images = state.runs() && self.server.as_ref().is_some_and(|server| server.images);
        // The backend is said of a server that runs, once the program named it.
        status.backend = if state.runs() { self.backend_name.clone() } else { None };
        // The GPU is said of a server that runs on one.
        status.device = if state.runs() { self.server.as_ref().and_then(|s| s.device.clone()) } else { None };
        status.exits = self.exits;
        status.reason = native::one_line(&reason);
        let Some(status) = to_publish(self.published.as_ref(), status, native::uptime_secs()) else { return };
        if let Err(e) = native::write_status(&self.paths.status, &status) {
            warn!("native model: the status could not be written to {} ({e})", self.paths.status.display());
        }
        self.published = Some(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The server's program is made ready in one place, for the server and
    /// for the question, and that place takes from it the two capabilities
    /// by which a kernel module is brought in: the kernel's `CAP_SYS_MODULE`
    /// and `CAP_MKNOD`, dropped from the bounding set before the exec. What
    /// the drop does is a thing of the kernel's and of root's, shown in a VM
    /// with the image (the change log's entry); as the tests' user the
    /// stand-ins of the tests below start through it all the same.
    #[test]
    fn the_servers_program_is_started_in_one_place_and_can_load_no_kernel_module() {
        let source = include_str!("native_model.rs");
        let code = source.split("\nmod tests {").next().expect("the code before the tests");
        assert_eq!(code.matches("Command::new(").count(), 1, "one place starts a program here");
        let made = code.split("\nfn server_program(server: &Path) -> Command {\n").nth(1).expect("server_program").split("\n}\n").next().expect("its body");
        assert!(made.contains("Command::new(server)") && made.contains("command.env_clear();"), "the program, without an environment");
        assert!(made.contains("for capability in NOT_THE_SERVERS {") && made.contains("libc::prctl(libc::PR_CAPBSET_DROP, capability, none, none, none) != 0 && libc::geteuid() == 0"), "each capability leaves the bounding set");
        assert!(made.contains("command.pre_exec(") && made.contains("return Err(std::io::Error::last_os_error());"), "before the exec, and root's program that keeps one is not started");
        assert_eq!(NOT_THE_SERVERS, [16, 27], "linux/capability.h: CAP_SYS_MODULE and CAP_MKNOD");
        assert_eq!(code.matches("server_program(&self.paths.server)").count(), 2, "the server and the question");
        assert_eq!(code.matches(".env_clear()").count(), 1, "no second place clears an environment: there is no second program");
    }

    /// The server holds none of embrad's descriptors.
    #[tokio::test]
    async fn the_server_is_handed_none_of_embrads_descriptors() {
        use crate::supervisor::test_support::{CHILDREN, Passing, passes_on};
        let _children = CHILDREN.lock().await;
        let passing = Passing::new();
        assert!(passes_on(Command::new("/bin/sh"), passing.0).await, "it goes through an exec");
        assert!(!passes_on(server_program(Path::new("/bin/sh")), passing.0).await);
    }

    /// A scratch directory with a model installed and verified, a stand-in
    /// server, and the keeper's paths in it. The stand-in writes its
    /// arguments and its environment down, then does what `behaviour` says.
    struct Rig {
        dir: PathBuf,
        paths: Paths,
    }

    const MODEL: &native::NativeModel = &native::CATALOGUE[0];

    /// What the image's own build answers on a processor with AVX2: the
    /// list's two lines on one stream, the loader's line on the other.
    const NAMES_HASWELL: &str = "echo 'Available devices:'\necho '0.00.427.675 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-haswell.so' >&2\necho '  (none)'";

    impl Rig {
        fn new(tag: &str, behaviour: &str) -> Rig {
            let dir = std::env::temp_dir().join(format!("embrad-native-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let paths = Paths {
                settings: dir.join("state/native-model/settings"),
                status: dir.join("run/native-model-status"),
                models: dir.join("models"),
                log: dir.join("native-model.log"),
                server: dir.join("llama-server"),
                backend_answer: dir.join("run/native-model-backend-answer"),
                backend_dir: dir.join("llama-cpp"),
                dev: dir.join("dev"),
                sys_drm: dir.join("sys/class/drm"),
                cache: dir.join("cache"),
                ask_card: card_of_the_rig,
                // Nobody listens there until a test does.
                socket: dir.join("run/keys/model-server.sock"),
                key: dir.join("run/keys/model-server.key"),
            };
            std::fs::create_dir_all(dir.join("run")).unwrap();
            let rig = Rig { dir, paths };
            rig.install();
            rig.server_does(behaviour);
            rig
        }

        /// The model's image file with its record, the same way.
        fn install_images(&self) {
            let path = MODEL.path_of(Part::Images, &self.paths.models);
            let file = std::fs::File::create(&path).unwrap();
            file.set_len(MODEL.images.bytes).unwrap();
            let record = native::Verified::of_part(MODEL, Part::Images, &file.metadata().unwrap());
            native::write_verified(&MODEL.verified_of(Part::Images, &self.paths.models), &record).unwrap();
            assert_eq!(native::installed_part(MODEL, Part::Images, &self.paths.models), Installed::Verified);
        }

        /// The model's file with the record that vouches for it. The file
        /// has the catalogue's size and no bytes on disk (a hole): a start
        /// compares the size and the time and reads nothing.
        fn install(&self) {
            self.install_model(MODEL);
        }

        /// The same for any model of the catalogue.
        fn install_model(&self, model: &'static native::NativeModel) {
            std::fs::create_dir_all(model.dir(&self.paths.models)).unwrap();
            let path = model.file_path(&self.paths.models);
            let file = std::fs::File::create(&path).unwrap();
            file.set_len(model.bytes).unwrap();
            let record = native::Verified::of(model, &file.metadata().unwrap());
            native::write_verified(&model.verified_path(&self.paths.models), &record).unwrap();
            assert_eq!(native::installed(model, &self.paths.models), Installed::Verified);
        }

        fn server_does(&self, behaviour: &str) {
            self.program_does(behaviour, NAMES_HASWELL);
        }

        /// The stand-in program. Asked for its backend
        /// ([`native::BACKEND_QUESTION`]) it writes the question and its
        /// environment down and does what `asked` says; started as a server
        /// it writes its arguments and its environment down and does what
        /// `behaviour` says. The two leave their marks in files of their
        /// own: a question is no start.
        fn program_does(&self, behaviour: &str, asked: &str) {
            let script = format!(
                "#!/bin/sh\ncase \" $* \" in *' --list-devices '*)\nprintf '%s\\n' \"$@\" > '{dir}/question'\nenv > '{dir}/question-env'\necho asked >> '{dir}/questions'\n{asked}\nexit 0 ;;\nesac\nprintf '%s\\n' \"$@\" > '{dir}/args'\nenv > '{dir}/env'\necho started >> '{dir}/starts'\n{behaviour}\n",
                dir = self.dir.display()
            );
            std::fs::write(&self.paths.server, script).unwrap();
            std::fs::set_permissions(&self.paths.server, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// A keeper that looks for the program's answer as long as a test
        /// goes on: the tests that are not about that limit.
        fn patient_keeper(&self) -> Keeper {
            let mut keeper = self.keeper();
            keeper.backend_ticks_max = u32::MAX;
            keeper
        }

        fn questions(&self) -> usize {
            std::fs::read_to_string(self.dir.join("questions")).map(|s| s.lines().count()).unwrap_or(0)
        }

        /// Wait until the stand-in has counted `count` questions. It counts
        /// one before it answers it, and a shell takes its time to get there:
        /// a test whose keeper ends a question after a few looks waits for
        /// this first, or the look that ends it could come before the count.
        async fn asked(&self, count: usize) {
            for _ in 0..5_000 {
                if self.questions() >= count {
                    return;
                }
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("the stand-in was not asked {count} times");
        }

        /// Wait until what the program that was asked wrote so far holds
        /// `words`: what a question that hangs says before it hangs.
        async fn said(&self, words: &str) {
            for _ in 0..5_000 {
                if std::fs::read_to_string(&self.paths.backend_answer).is_ok_and(|answer| answer.contains(words)) {
                    return;
                }
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("the program that was asked never said {words:?}");
        }

        /// Tick until the program that was asked has ended and the keeper
        /// has read its answer: its run is not the keeper's to await.
        async fn answered(&self, keeper: &mut Keeper) {
            for _ in 0..5_000 {
                keeper.tick().await;
                if !matches!(keeper.backend, Backend::Asked(..) | Backend::Unasked) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("the program that was asked for its backend never answered");
        }

        fn want(&self, wanted: Option<&Wanted>) {
            native::write_settings(&self.paths.settings, wanted).unwrap();
        }

        fn keeper(&self) -> Keeper {
            Keeper::with_paths(true, true, self.paths.clone())
        }

        /// The machine has an AMD GPU: the build's Vulkan backend, and a
        /// render node whose device is amdgpu's.
        fn has_gpu(&self) {
            self.has_render_node("renderD128", "amdgpu");
        }

        /// The build's Vulkan backend, and a render node whose device has
        /// the kernel driver `driver`, as sysfs shows it: a link to the
        /// driver's directory.
        fn has_render_node(&self, node: &str, driver: &str) {
            std::fs::create_dir_all(&self.paths.backend_dir).unwrap();
            std::fs::write(self.paths.backend_dir.join("libggml-vulkan.so"), b"").unwrap();
            std::fs::create_dir_all(self.paths.dev.join("dri")).unwrap();
            std::fs::write(self.paths.dev.join("dri").join(node), b"").unwrap();
            let device = self.paths.sys_drm.join(node).join("device");
            let drivers = self.dir.join("sys/bus/pci/drivers").join(driver);
            std::fs::create_dir_all(&device).unwrap();
            std::fs::create_dir_all(&drivers).unwrap();
            let _ = std::fs::remove_file(device.join("driver"));
            std::os::unix::fs::symlink(&drivers, device.join("driver")).unwrap();
        }

        /// What the virtual machine's card at `node` offers, in the words
        /// [`card_of_the_rig`] reads: `vulkan`, `gl`, both, or neither.
        fn card_offers(&self, node: &str, offer: &str) {
            std::fs::write(self.paths.dev.join("dri").join(node), offer).unwrap();
        }

        /// The machine has an NVIDIA card whose module is loaded: the
        /// build's CUDA backend and NVIDIA's device node.
        fn has_nvidia(&self) {
            std::fs::create_dir_all(&self.paths.backend_dir).unwrap();
            std::fs::write(self.paths.backend_dir.join("libggml-cuda.so"), b"").unwrap();
            std::fs::create_dir_all(&self.paths.dev).unwrap();
            std::fs::write(self.paths.dev.join("nvidia0"), b"").unwrap();
        }

        fn args(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("args")).unwrap_or_default().lines().map(str::to_string).collect()
        }

        /// What the last start was given after `--device`.
        fn device_arg(&self) -> String {
            let args = self.args();
            args[args.iter().position(|a| a == "--device").expect("--device") + 1].clone()
        }

        /// What the program does when it is asked, by how often it was
        /// asked so far: `first` the first `times` times, `later` after.
        /// The stand-in counts a question before it answers it.
        fn asked_by_turn(&self, times: usize, first: &str, later: &str) -> String {
            format!("if [ \"$(wc -l < '{}/questions')\" -le {times} ]; then\n{first}\nelse\n{later}\nfi", self.dir.display())
        }

        fn status(&self) -> Status {
            native::read_status(&self.paths.status).unwrap().expect("a status was written")
        }

        fn starts(&self) -> usize {
            std::fs::read_to_string(self.dir.join("starts")).map(|s| s.lines().count()).unwrap_or(0)
        }

        /// Wait until the stand-in has written its files: its start is not
        /// the keeper's to await.
        async fn started(&self, count: usize) {
            for _ in 0..2_000 {
                if self.starts() >= count && self.dir.join("env").exists() {
                    return;
                }
                tokio::task::yield_now().await;
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("the stand-in server did not start {count} times");
        }

        /// A health endpoint on the rig's socket: it answers every request
        /// with the status line it was last given, but `/props` without a
        /// key, which it refuses as the server with its key does. The
        /// stand-in for the server opens no socket itself, and each start
        /// of it clears the place: a test listens after a start.
        fn health(&self, status_line: &'static str) -> Health {
            self.health_with(status_line, false)
        }

        /// The same, answering `/props` without a key when `open`: a
        /// server whose key is not in force.
        fn health_with(&self, status_line: &'static str, open: bool) -> Health {
            use std::io::{Read, Write};
            let listener = std::os::unix::net::UnixListener::bind(&self.paths.socket).unwrap();
            let line = std::sync::Arc::new(std::sync::Mutex::new(status_line));
            let answering = line.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut request = [0u8; 512];
                    let n = stream.read(&mut request).unwrap_or(0);
                    let request = String::from_utf8_lossy(&request[..n]).to_ascii_lowercase();
                    let keyless_props = request.starts_with("get /props") && !request.contains("authorization:");
                    let status_line = if keyless_props && !open { "HTTP/1.1 401 Unauthorized" } else { *answering.lock().unwrap() };
                    let _ = stream.write_all(format!("{status_line}\r\ncontent-length: 2\r\n\r\n{{}}").as_bytes());
                }
            });
            Health(line)
        }
    }

    struct Health(std::sync::Arc<std::sync::Mutex<&'static str>>);

    impl Health {
        fn answers(&self, status_line: &'static str) {
            *self.0.lock().unwrap() = status_line;
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn the_server_is_told_to_listen_on_its_socket_and_to_load_one_file() {
        let paths = Paths::os();
        let args = server_args(&Wanted::new(MODEL), &paths, false, None);
        assert_eq!(
            args,
            [
                "--host", "/run/embra/keys/model-server.sock",
                "-m", "/embra/data/models/qwen3.8-27b/Qwen3.8-27B-Q4_K_M.gguf",
                "-a", "qwen3.8-27b",
                "-c", "65536",
                "-np", "1",
                "-b", "512",
                "--ctx-checkpoints", "32",
                "--cache-ram", "9111",
                "--no-ui",
                "--cors-origins", "localhost",
                "--device", "none",
                "--fit", "on",
                "--fit-target", "1024",
                "--api-key-file", "/run/embra/keys/model-server.key",
            ]
        );
        // On a GPU: its name, the rest the same.
        let gpu = native::Device { name: "Vulkan0".into(), description: "AMD Radeon 8060S Graphics".into(), total_mib: 98304, free_mib: 97000, unified: true };
        let on_gpu = server_args(&Wanted::new(MODEL), &paths, false, Some(&gpu));
        let at = on_gpu.iter().position(|a| a == "--device").unwrap();
        assert_eq!((on_gpu[at + 1].as_str(), on_gpu.len()), ("Vulkan0", args.len()));
        // With the model's image file: the same, then the file and the
        // tokens of an image, the fewest and the most alike.
        let seeing = server_args(&Wanted::new(MODEL), &paths, true, None);
        assert_eq!(seeing[..args.len()], args[..]);
        assert_eq!(
            seeing[args.len()..],
            ["--mmproj", "/embra/data/models/qwen3.8-27b/mmproj-Qwen3.8-27B-F16.gguf", "--image-min-tokens", "1024", "--image-max-tokens", "1024"]
        );
        // No flag that opens a port, reaches outside the machine or loads
        // a file that is not the model's own: an image reaches the server
        // in the request (the brain sends its bytes), never by a path or an
        // address.
        for flag in [
            "--port",
            "--hf-repo", "-hf", "--model-url", "-mu", "--mmproj-url", "-mmu", "--media-path", "--media-allow-private-urls",
            "--api-key", "--ssl-key-file", "--models-dir", "--webui", "--ui", "--no-webui",
        ] {
            assert!(!args.iter().any(|a| a == flag) && !seeing.iter().any(|a| a == flag), "{flag}");
        }
        // The prompt cache follows the window (`native::cache_mib`: one
        // prompt that fills it, with every checkpoint it can have), and the
        // checkpoints are the number the limit counts with.
        let small = server_args(&Wanted { model: MODEL, context: 4_096 }, &paths, false, None);
        assert_eq!(small[small.iter().position(|a| a == "--cache-ram").unwrap() + 1], MODEL.cache_mib(4_096).to_string());
        assert_eq!(small[small.iter().position(|a| a == "--cache-ram").unwrap() + 1], "5211");
        assert_eq!(small[small.iter().position(|a| a == "--ctx-checkpoints").unwrap() + 1], native::CHECKPOINTS_MAX.to_string());
    }

    #[test]
    fn an_exit_is_said_in_words() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(ended_words(std::process::ExitStatus::from_raw(1 << 8)), "exit code 1");
        assert_eq!(ended_words(std::process::ExitStatus::from_raw(0)), "exit code 0");
        assert!(ended_words(std::process::ExitStatus::from_raw(9)).starts_with("signal 9: killed"));
        assert!(ended_words(std::process::ExitStatus::from_raw(4)).contains("this processor does not have"));
        assert_eq!(ended_words(std::process::ExitStatus::from_raw(11)), "signal 11");
    }

    /// The keeper stops the model server in place, as the swarm service's
    /// keeper stops its own: a tick that is dropped while the stop waits
    /// leaves the child with the keeper, and the shutdown's own stop gives
    /// it the rest of its grace. Taken out first, the child was dropped
    /// with the tick and killed at once (the second look, 2026-12-17).
    #[tokio::test]
    async fn a_stop_that_is_dropped_midway_leaves_the_model_server_its_grace() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let dir = std::env::temp_dir().join(format!("embrad-native-stop-midway-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ended = dir.join("ended");
        let script = format!("trap 'sleep 0.4; echo by-itself > {}; exit 0' TERM; echo ready; while :; do sleep 0.05; done", ended.display());
        let mut child = Command::new("/bin/sh").arg("-c").arg(script).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let mut said = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(said.next_line().await.unwrap().as_deref(), Some("ready"));
        let mut keeper = Keeper::new(true, false);
        keeper.server = Some(Server { child, wanted: Wanted { model: MODEL, context: 4_096 }, images: false, ready: true, device: None });

        assert!(tokio::time::timeout(Duration::from_millis(100), keeper.stop()).await.is_err(), "the server takes longer than that to end");
        assert!(keeper.server.is_some(), "the child is the keeper's still");
        keeper.stop().await;
        assert!(keeper.server.is_none());
        assert_eq!(std::fs::read_to_string(&ended).unwrap_or_default().trim(), "by-itself", "it ended by itself, inside its grace");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_model_asked_for_is_off_and_the_kernel_lines_switch_is_disabled() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("off", "exec sleep 30");
        let mut keeper = rig.keeper();
        keeper.tick().await;
        assert_eq!(rig.status().state, ServiceState::Off, "no settings file");
        rig.want(None);
        keeper.tick().await;
        assert_eq!((rig.status().state, rig.starts()), (ServiceState::Off, 0), "a record that names no model");

        // Switched off on the kernel line: the settings are not even read.
        rig.want(Some(&Wanted::new(MODEL)));
        let mut disabled = Keeper::with_paths(false, true, rig.paths.clone());
        disabled.tick().await;
        let status = rig.status();
        assert_eq!((status.state, status.model), (ServiceState::Disabled, None));
        assert!(status.reason.contains("embra.native=0"), "{}", status.reason);
        assert_eq!(rig.starts(), 0);

        // Settings that are no record start nothing and say why.
        std::fs::write(&rig.paths.settings, "model=qwen3.8-27b\nthreads=8\n").unwrap();
        keeper.tick().await;
        let status = rig.status();
        assert_eq!(status.state, ServiceState::Unavailable);
        assert!(status.reason.contains("the settings were not taken") && status.reason.contains("threads=8"), "{}", status.reason);
        assert_eq!(rig.starts(), 0);
    }

    #[tokio::test]
    async fn a_model_asked_for_is_started_without_an_environment_and_found_answering_later() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("ready", "exec sleep 30");
        rig.want(Some(&Wanted { model: MODEL, context: 32_768 }));
        // A secret in this process's environment, as the brain's has.
        // SAFETY: the tests that spawn children hold one lock; no other thread reads the environment meanwhile.
        unsafe { std::env::set_var("EMBRA_NATIVE_TEST_SECRET", "sk-never") };
        let mut keeper = rig.patient_keeper();
        keeper.tick().await;
        rig.started(1).await;
        // The question is asked in the same tick, with the same nothing.
        for _ in 0..5_000 {
            if rig.questions() >= 1 && rig.dir.join("question-env").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        unsafe { std::env::remove_var("EMBRA_NATIVE_TEST_SECRET") };
        let status = rig.status();
        assert_eq!((status.state, status.model, status.context), (ServiceState::Loading, Some(MODEL), Some(32_768)));
        assert_eq!(status.pid, keeper.pid());
        assert!(status.pid.is_some() && status.exits == 0 && status.reason.is_empty());

        let args = std::fs::read_to_string(rig.dir.join("args")).unwrap();
        let args: Vec<&str> = args.lines().collect();
        assert_eq!(args, server_args(&Wanted { model: MODEL, context: 32_768 }, &rig.paths, false, None));
        assert!(!rig.status().images, "no image file is installed: the model reads text");
        let env = std::fs::read_to_string(rig.dir.join("env")).unwrap();
        assert!(!env.contains("EMBRA_NATIVE_TEST_SECRET") && !env.contains("sk-never"), "{env}");
        assert!(!env.lines().any(|l| l.starts_with("HOME=") || l.starts_with("PATH=/")), "nothing is handed on: {env}");
        // But where its GPU drivers keep what they compile: there, and made.
        for (key, dir) in [("MESA_SHADER_CACHE_DIR", "mesa"), ("CUDA_CACHE_PATH", "cuda")] {
            let dir = rig.paths.cache.join(dir);
            assert!(env.lines().any(|l| l == format!("{key}={}", dir.display())), "{key}: {env}");
            assert!(dir.is_dir(), "{} is made before the start", dir.display());
        }
        let asked_env = std::fs::read_to_string(rig.dir.join("question-env")).unwrap();
        assert!(!asked_env.contains("sk-never") && !asked_env.lines().any(|l| l.starts_with("HOME=") || l.starts_with("PATH=/")), "{asked_env}");

        // The program's answer arrives a tick or more after the start: the
        // status names the backend then, and the state it is about began
        // when it began.
        let began = status.since;
        rig.answered(&mut keeper).await;
        let status = rig.status();
        assert_eq!((status.state, status.backend.as_deref(), status.since), (ServiceState::Loading, Some("haswell"), began));

        // Not answering yet: nothing changes, and nothing is written again.
        let written = std::fs::metadata(&rig.paths.status).unwrap().modified().unwrap();
        keeper.tick().await;
        assert_eq!(rig.status().state, ServiceState::Loading);
        assert_eq!(std::fs::metadata(&rig.paths.status).unwrap().modified().unwrap(), written);

        // Loading, the server answers 503: still loading.
        let health = rig.health("HTTP/1.1 503 Service Unavailable");
        keeper.tick().await;
        assert_eq!(rig.status().state, ServiceState::Loading);

        health.answers("HTTP/1.1 200 OK");
        keeper.tick().await;
        let status = rig.status();
        assert_eq!((status.state, status.pid), (ServiceState::Ready, keeper.pid()));
        assert_eq!(rig.starts(), 1, "one start");

        // No model asked for any more: the server ends.
        let pid = keeper.pid().unwrap();
        rig.want(None);
        keeper.tick().await;
        assert_eq!((rig.status().state, keeper.pid()), (ServiceState::Off, None));
        assert!(!Path::new(&format!("/proc/{pid}")).exists(), "the server's process is gone");
    }

    /// A model whose image file is installed is started with it, and the
    /// status says that it reads images. An image file that arrives while
    /// the model runs without one ends that server and starts another with
    /// the file, as other settings do; one that goes does the same.
    #[tokio::test]
    async fn the_image_file_is_given_to_the_server_when_it_is_there_and_its_coming_starts_the_server_again() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("images", "exec sleep 30");
        let wanted = Wanted::new(MODEL);
        rig.want(Some(&wanted));
        let mut keeper = rig.keeper();
        keeper.tick().await;
        rig.started(1).await;
        let read_args = || -> Vec<String> { std::fs::read_to_string(rig.dir.join("args")).unwrap().lines().map(str::to_string).collect() };
        assert_eq!(read_args(), server_args(&wanted, &rig.paths, false, None));
        assert!(!rig.status().images);
        let first = keeper.pid().unwrap();

        // Nothing new: nothing is started again.
        keeper.tick().await;
        assert_eq!((rig.starts(), keeper.pid()), (1, Some(first)));

        // The image file arrives (an install brought it): the next tick ends
        // the server that reads text, and starts one with the file.
        rig.install_images();
        keeper.tick().await;
        rig.started(2).await;
        assert_ne!(keeper.pid(), Some(first));
        assert!(!Path::new(&format!("/proc/{first}")).exists(), "the server without the file is gone");
        let args = read_args();
        assert_eq!(args, server_args(&wanted, &rig.paths, true, None));
        assert!(args.windows(2).any(|pair| pair[0] == "--mmproj" && pair[1].ends_with("/qwen3.8-27b/mmproj-Qwen3.8-27B-F16.gguf")), "{args:?}");
        let status = rig.status();
        assert!(status.images && status.exits == 0, "a start for other settings is no exit: {status:?}");
        assert_eq!(native::read_status(&rig.paths.status).unwrap().unwrap().to_text().lines().filter(|line| *line == "images=yes").count(), 1);

        // The file goes (a check found it changed and removed it): text again.
        let second = keeper.pid().unwrap();
        std::fs::remove_file(MODEL.path_of(Part::Images, &rig.paths.models)).unwrap();
        keeper.tick().await;
        rig.started(3).await;
        assert_ne!(keeper.pid(), Some(second));
        assert_eq!(read_args(), server_args(&wanted, &rig.paths, false, None));
        assert!(!rig.status().images);
        keeper.stop().await;
    }

    #[tokio::test]
    async fn a_server_that_ends_before_it_answers_is_tried_three_times_and_then_left() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("budget", "echo 'error: failed to load model' >&2\nexit 1");
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.keeper();
        // A tick starts it; the next finds it ended and starts it again.
        for start in 1..=3 {
            keeper.tick().await;
            rig.started(start).await;
            // The stand-in has ended by the time its last line is in the log.
            for _ in 0..2_000 {
                if keeper.server.as_mut().is_some_and(|s| s.child.try_wait().ok().flatten().is_some()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        keeper.tick().await;
        let status = rig.status();
        assert_eq!((status.state, status.exits, status.pid), (ServiceState::Halted, 3, None));
        assert_eq!(
            status.reason,
            "the model server ended 3 times before it answered (exit code 1; its last line: error: failed to load model); nothing more is tried until the settings change"
        );
        for _ in 0..5 {
            keeper.tick().await;
        }
        assert_eq!(rig.starts(), 3, "no fourth start");

        // Other settings: the count begins again.
        rig.server_does("exec sleep 30");
        rig.want(Some(&Wanted { model: MODEL, context: 8_192 }));
        keeper.tick().await;
        rig.started(4).await;
        let status = rig.status();
        assert_eq!((status.state, status.exits, status.context), (ServiceState::Loading, 0, Some(8_192)));
        keeper.stop().await;
    }

    #[tokio::test]
    async fn changed_settings_end_the_server_and_start_one_for_the_new_ones() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("changed", "exec sleep 30");
        rig.want(Some(&Wanted { model: MODEL, context: 8_192 }));
        let mut keeper = rig.keeper();
        keeper.tick().await;
        rig.started(1).await;
        let first = keeper.pid().unwrap();

        rig.want(Some(&Wanted { model: MODEL, context: 16_384 }));
        keeper.tick().await;
        rig.started(2).await;
        let second = keeper.pid().unwrap();
        assert_ne!(first, second);
        assert!(!Path::new(&format!("/proc/{first}")).exists(), "the server of the settings before is gone");
        let args = std::fs::read_to_string(rig.dir.join("args")).unwrap();
        assert!(args.contains("\n16384\n"), "{args}");
        assert_eq!((rig.status().state, rig.status().context), (ServiceState::Loading, Some(16_384)));
        keeper.stop().await;
        assert_eq!(keeper.pid(), None);
    }

    #[tokio::test]
    async fn a_file_nobody_vouches_for_is_not_started() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("unverified", "exec sleep 30");
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.keeper();

        // Changed since it was checked: another size than the record's.
        std::fs::write(MODEL.file_path(&rig.paths.models), b"GGUF and more").unwrap();
        keeper.tick().await;
        let status = rig.status();
        assert_eq!((status.state, status.model), (ServiceState::Unavailable, Some(MODEL)));
        assert_eq!(
            status.reason,
            "qwen3.8-27b cannot be used: the file changed since it was checked; /native install qwen3.8-27b checks it again and replaces a file that is not this release's"
        );

        // Never checked.
        std::fs::remove_file(MODEL.verified_path(&rig.paths.models)).unwrap();
        keeper.tick().await;
        assert_eq!(
            rig.status().reason,
            "qwen3.8-27b cannot be used: the file was never checked; /native install qwen3.8-27b checks it again and replaces a file that is not this release's"
        );

        // A stopped download, and nothing at all.
        std::fs::rename(MODEL.file_path(&rig.paths.models), MODEL.partial_path(&rig.paths.models)).unwrap();
        keeper.tick().await;
        assert_eq!(rig.status().reason, "qwen3.8-27b is not installed: its download stopped");
        std::fs::remove_dir_all(MODEL.dir(&rig.paths.models)).unwrap();
        keeper.tick().await;
        assert_eq!(rig.status().reason, "qwen3.8-27b is not installed");
        assert_eq!(rig.starts(), 0, "nothing was started");

        // A job at the models (an install, an import): the status says so, whatever is there so far.
        let job = native::job_lock(&rig.paths.models).unwrap().expect("the lock is free");
        keeper.tick().await;
        assert_eq!(rig.status().reason, "qwen3.8-27b is being installed");
        std::fs::create_dir_all(MODEL.dir(&rig.paths.models)).unwrap();
        std::fs::write(MODEL.partial_path(&rig.paths.models), b"GG").unwrap();
        keeper.tick().await;
        assert_eq!(rig.status().reason, "qwen3.8-27b is being installed");
        std::fs::rename(MODEL.partial_path(&rig.paths.models), MODEL.file_path(&rig.paths.models)).unwrap();
        keeper.tick().await;
        assert_eq!(rig.status().reason, "qwen3.8-27b is being checked");
        drop(job);
        assert_eq!(rig.starts(), 0, "nothing was started");

        // Installed and verified while the settings stand: the next tick starts it,
        // and what was wrong before is no reason of the run that loads.
        rig.install();
        keeper.tick().await;
        rig.started(1).await;
        let status = rig.status();
        assert_eq!((status.state, status.reason.as_str()), (ServiceState::Loading, ""));
        keeper.stop().await;
    }

    /// A model that comes with a policy on its use is not loaded where the
    /// operator has not accepted it, whatever stands on DATA: a STATE from
    /// before the acceptance, or a record of another date of the policy.
    /// The status carries the two commands, and the acceptance is found at
    /// the next tick with no change of the settings.
    #[tokio::test]
    async fn a_model_whose_terms_are_not_accepted_is_not_started() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("terms", "exec sleep 30");
        let inkling = native::by_id("inkling-2-mini").unwrap();
        rig.install_model(inkling);
        rig.want(Some(&Wanted::new(inkling)));
        let mut keeper = rig.keeper();
        let open = "inkling-2-mini comes with its maker's Model Acceptable Use Policy, which is not accepted on this machine: /native terms inkling-2-mini shows it, and /native accept inkling-2-mini accepts it";

        keeper.tick().await;
        let status = rig.status();
        assert_eq!((status.state, status.model, status.reason.as_str()), (ServiceState::Unavailable, Some(inkling), open));
        // An acceptance of the policy at another date is not one of this release's reading.
        let terms = native::terms_dir(&rig.paths.settings);
        std::fs::create_dir_all(&terms).unwrap();
        std::fs::write(native::terms_path(&terms, inkling), "policy=Model Acceptable Use Policy\nreviewed=March 1, 2026\nat=5\nby=console\n").unwrap();
        keeper.tick().await;
        assert_eq!(rig.status().reason, open);
        assert_eq!(rig.starts(), 0, "nothing was started");

        // Accepted: the next tick starts the server, and the settings were not touched.
        native::accept_terms(inkling, &terms, 1_764_183_000, "console").unwrap().unwrap();
        keeper.tick().await;
        rig.started(1).await;
        let status = rig.status();
        assert_eq!((status.state, status.model, status.reason.as_str()), (ServiceState::Loading, Some(inkling), ""));
        keeper.stop().await;

        // A model with its licence alone never meets the question.
        rig.want(Some(&Wanted::new(MODEL)));
        keeper.tick().await;
        rig.started(2).await;
        assert_eq!(rig.status().state, ServiceState::Loading);
        keeper.stop().await;
    }

    /// The server is handed its key by the file's path, never by the key:
    /// a new key at every start, in a file its owner's alone (0600) under a
    /// directory root's alone (0700).
    #[tokio::test]
    async fn the_model_server_is_handed_its_key_as_a_file_and_never_as_an_argument() {
        use std::os::unix::fs::PermissionsExt;
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("key", "exec sleep 30");
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.keeper();
        keeper.tick().await;
        rig.started(1).await;
        let args = rig.args();
        let at = args.iter().position(|a| a == "--api-key-file").expect("the key's file is named");
        assert_eq!(Path::new(&args[at + 1]), rig.paths.key);
        let key = native::read_key(&rig.paths.key).expect("a key");
        assert_eq!((key.len(), key.chars().all(|c| c.is_ascii_hexdigit())), (32, true));
        assert!(!args.iter().any(|a| a.contains(&key)), "no argument carries the key");
        assert!(!args.iter().any(|a| a == "--api-key"));
        assert_eq!(std::fs::metadata(&rig.paths.key).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(rig.paths.key.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        // Started again: another key.
        keeper.stop().await;
        keeper.tick().await;
        rig.started(2).await;
        assert_ne!(native::read_key(&rig.paths.key).as_deref(), Some(key.as_str()));
        keeper.stop().await;
    }

    /// A key that cannot be written starts no server, and the status says
    /// why: a link where the keys' directory is to be is refused.
    #[tokio::test]
    async fn a_model_server_whose_key_cannot_be_written_is_not_started() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("nokey", "exec sleep 30");
        let elsewhere = rig.dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, rig.paths.key.parent().unwrap()).unwrap();
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.keeper();
        keeper.tick().await;
        assert_eq!(rig.starts(), 0, "no start without a key");
        let status = rig.status();
        assert_eq!(status.state, ServiceState::Unavailable);
        assert!(status.reason.starts_with("the model server's key could not be written (") && status.reason.ends_with("it is not started"), "{}", status.reason);
        assert!(std::fs::read_dir(&elsewhere).unwrap().next().is_none(), "nothing written where the link leads");
    }

    /// The place of the server's socket is cleared before each start: what a
    /// server that was killed left there is not taken for the new one, and
    /// where something stands that cannot be taken away no server is started
    /// and the status says why.
    #[tokio::test]
    async fn what_stands_at_the_servers_place_before_its_start_is_not_taken_for_it() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("place", "exec sleep 30");
        rig.want(Some(&Wanted::new(MODEL)));
        std::fs::create_dir_all(rig.paths.socket.parent().unwrap()).unwrap();
        let _before = rig.health("HTTP/1.1 200 OK");
        let mut keeper = rig.keeper();
        keeper.tick().await;
        rig.started(1).await;
        assert!(!rig.paths.socket.exists(), "the new server finds its place free");
        keeper.tick().await;
        assert_eq!(rig.status().state, ServiceState::Loading, "nobody answers for the server that was started");
        keeper.stop().await;

        let rig = Rig::new("taken", "exec sleep 30");
        rig.want(Some(&Wanted::new(MODEL)));
        std::fs::create_dir_all(&rig.paths.socket).unwrap();
        let mut keeper = rig.keeper();
        keeper.tick().await;
        assert_eq!(rig.starts(), 0);
        let status = rig.status();
        assert_eq!((status.state, status.exits), (ServiceState::Unavailable, 1));
        assert!(status.reason.starts_with("the place of the model server's socket could not be cleared (") && status.reason.ends_with("it is not started"), "{}", status.reason);
    }

    /// embrad says in its own log, right before it, that the one request
    /// without the key is its check, so that the server's `Invalid API Key`
    /// for it has its explanation beside it.
    #[test]
    fn the_keyless_check_is_said_in_embrads_log_right_before_it_is_made() {
        let source = include_str!("native_model.rs");
        let at = source.find("match refuses_without_key(&self.paths.socket).await").expect("the check");
        let said = source[..at].rfind("info!(\"{KEYLESS_CHECK_LINE}\");").expect("the line before it");
        assert!(source[said..at].lines().count() <= 2, "said right before the check");
        for words in ["/props", "without its key", "Invalid API Key", "embrad's check"] {
            assert!(KEYLESS_CHECK_LINE.contains(words), "{words}");
        }
    }

    /// A server that answers a request without its key is ended, the status
    /// says so, and it is never taken for ready: each start has a new key,
    /// and after the keeper's starts it is left, as one that ends before it
    /// answers is.
    #[tokio::test]
    async fn a_model_server_that_answers_without_its_key_is_ended_and_said() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("open", "exec sleep 30");
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.keeper();
        for start in 1..=3 {
            keeper.tick().await;
            rig.started(start).await;
            assert_ne!(rig.status().state, ServiceState::Ready, "start {start}");
            let _open = rig.health_with("HTTP/1.1 200 OK", true);
        }
        keeper.tick().await;
        let status = rig.status();
        assert_eq!((status.state, rig.starts()), (ServiceState::Halted, 3));
        assert!(keeper.server.is_none(), "it was ended");
        assert!(status.reason.contains("it answered without its key"), "{}", status.reason);
    }

    #[tokio::test]
    async fn a_server_that_cannot_be_started_counts_as_one_that_ended() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("nobinary", "exec sleep 30");
        std::fs::remove_file(&rig.paths.server).unwrap();
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.keeper();
        keeper.tick().await;
        let status = rig.status();
        assert_eq!((status.state, status.exits), (ServiceState::Unavailable, 1));
        assert!(status.reason.starts_with("the model server could not be started ("), "{}", status.reason);
        keeper.tick().await;
        keeper.tick().await;
        let status = rig.status();
        assert_eq!((status.state, status.exits), (ServiceState::Halted, 3));
        assert!(status.reason.starts_with("the model server ended 3 times before it answered (it could not be started, "), "{}", status.reason);
        assert!(status.reason.ends_with("); nothing more is tried until the settings change"), "{}", status.reason);
    }

    #[tokio::test]
    async fn a_server_that_ends_after_it_answered_is_started_again_and_the_count_begins_anew() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("again", "exec sleep 30");
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.keeper();
        for round in 1..=4u32 {
            keeper.tick().await;
            rig.started(round as usize).await;
            let _ready = rig.health("HTTP/1.1 200 OK");
            keeper.tick().await;
            assert_eq!(rig.status().state, ServiceState::Ready, "round {round}");
            // The kernel ends it, as it does when memory runs out.
            let pid = keeper.pid().unwrap();
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL).unwrap();
            for _ in 0..2_000 {
                if keeper.server.as_mut().is_some_and(|s| s.child.try_wait().ok().flatten().is_some()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        keeper.tick().await;
        rig.started(5).await;
        let status = rig.status();
        assert_eq!((status.state, status.exits), (ServiceState::Loading, 4), "four exits, each after an answer: never left");
        assert_eq!(status.reason, "the model server ended (signal 9: killed, by the kernel when memory ran out or by hand)", "no last line of one that was killed");
        keeper.stop().await;
    }

    /// The program is asked once in a boot, by the fixed question; the
    /// status names the backend while a server runs, across starts for
    /// other settings, and names none when no server runs.
    #[tokio::test]
    async fn the_backend_is_asked_of_the_program_once_and_the_status_names_it_while_a_server_runs() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("backend", "exec sleep 30");
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.patient_keeper();
        assert_eq!(keeper.pids(), Vec::<u32>::new());
        keeper.tick().await;
        rig.started(1).await;
        // Both are this process's children, and the reaper leaves both alone.
        let server = keeper.pid().unwrap();
        let pids = keeper.pids();
        assert!(pids.len() == 2 && pids[0] == server && pids[1] != server, "the server and the program that is asked: {pids:?}");
        assert_eq!(rig.status().backend, None, "nobody has answered yet");

        rig.answered(&mut keeper).await;
        assert_eq!(rig.status().backend.as_deref(), Some("haswell"));
        assert_eq!(keeper.pids(), vec![server], "the program that answered is collected");
        let question = std::fs::read_to_string(rig.dir.join("question")).unwrap();
        assert_eq!(question.lines().collect::<Vec<_>>(), native::BACKEND_QUESTION);
        assert!(!rig.paths.backend_answer.exists(), "the answer is read and removed");
        // A question is no start: the server's own marks are the server's.
        let args = std::fs::read_to_string(rig.dir.join("args")).unwrap();
        assert_eq!(args.lines().collect::<Vec<_>>(), server_args(&Wanted::new(MODEL), &rig.paths, false, None));
        assert_eq!((rig.starts(), rig.questions()), (1, 1));

        // Other settings: another server, and the same processor. Nobody is
        // asked again, and the first status of the new server names it.
        rig.want(Some(&Wanted { model: MODEL, context: 8_192 }));
        keeper.tick().await;
        rig.started(2).await;
        let status = rig.status();
        assert_eq!((status.state, status.context, status.backend.as_deref()), (ServiceState::Loading, Some(8_192), Some("haswell")));
        assert_eq!(status.to_text().lines().filter(|line| *line == "backend=haswell").count(), 1);
        keeper.tick().await;
        assert_eq!(rig.questions(), 1);

        // No server, no backend to say anything of.
        rig.want(None);
        keeper.tick().await;
        let status = rig.status();
        assert_eq!((status.state, status.backend.as_deref()), (ServiceState::Off, None));
        assert!(!status.to_text().contains("backend="));
        assert_eq!(rig.questions(), 1);
    }

    /// A program that names no backend leaves the status without one, and
    /// is asked once more at the next start of a server.
    #[tokio::test]
    async fn a_program_that_names_no_backend_is_asked_again_at_the_next_start() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("unnamed", "exec sleep 30");
        rig.program_does("exec sleep 30", "echo 'Available devices:'\necho '  (none)'");
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.patient_keeper();
        keeper.tick().await;
        rig.started(1).await;
        rig.answered(&mut keeper).await;
        assert!(matches!(keeper.backend, Backend::Unnamed));
        assert_eq!((rig.status().state, rig.status().backend), (ServiceState::Loading, None));
        assert!(!rig.paths.backend_answer.exists());
        // The same server goes on: nobody is asked at every tick.
        for _ in 0..3 {
            keeper.tick().await;
        }
        assert_eq!(rig.questions(), 1);

        // A start for other settings asks once more, and this time the
        // program names one.
        rig.server_does("exec sleep 30");
        rig.want(Some(&Wanted { model: MODEL, context: 8_192 }));
        keeper.tick().await;
        rig.started(2).await;
        rig.answered(&mut keeper).await;
        assert_eq!((rig.questions(), rig.status().backend.as_deref()), (2, Some("haswell")));
        keeper.stop().await;
    }

    /// A program that does not end is looked at a few times and then ended:
    /// the reaper is not kept from its sweep by a child nobody collects.
    #[tokio::test]
    async fn a_question_that_does_not_end_is_ended_after_its_looks() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("stuck", "exec sleep 30");
        rig.program_does("exec sleep 30", "exec sleep 30");
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.keeper();
        keeper.backend_ticks_max = 3;
        keeper.tick().await;
        rig.started(1).await;
        let server = keeper.pid().unwrap();
        let asked = keeper.pids().into_iter().find(|pid| *pid != server).expect("the program is asked");
        // Two looks leave it; the third ends it.
        keeper.tick().await;
        keeper.tick().await;
        assert!(matches!(keeper.backend, Backend::Asked(_, 2)));
        assert!(Path::new(&format!("/proc/{asked}")).exists());
        keeper.tick().await;
        assert!(matches!(keeper.backend, Backend::Unnamed));
        assert!(!Path::new(&format!("/proc/{asked}")).exists(), "the program that was asked is gone");
        assert_eq!(keeper.pids(), vec![server]);
        assert_eq!((rig.status().state, rig.status().backend), (ServiceState::Loading, None));
        assert!(!rig.paths.backend_answer.exists());
        keeper.stop().await;
    }

    /// With native models switched off nobody is asked, and a machine that
    /// keeps no model loaded asks nobody either.
    #[tokio::test]
    async fn nobody_is_asked_while_no_server_is_started() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("unasked", "exec sleep 30");
        let mut keeper = rig.keeper();
        rig.want(None);
        for _ in 0..3 {
            keeper.tick().await;
        }
        rig.want(Some(&Wanted::new(MODEL)));
        let mut disabled = Keeper::with_paths(false, true, rig.paths.clone());
        for _ in 0..3 {
            disabled.tick().await;
        }
        assert_eq!((rig.starts(), rig.questions()), (0, 0));
        assert!(matches!(keeper.backend, Backend::Unasked) && matches!(disabled.backend, Backend::Unasked));
    }

    /// `since` is when the state began: it moves with the state, and stays
    /// when the backend's name is all that is new.
    /// What a machine with an AMD processor's Radeon answers: the Vulkan
    /// backend's line for its device, the list, the loader's line.
    const NAMES_STRIX: &str = "echo '0.00.010.390 D ggml_vulkan: 0 = AMD Radeon 8060S Graphics (RADV GFX1151) (radv) | uma: 1 | fp16: 1' >&2\necho 'Available devices:'\necho '0.00.427.675 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-zen4.so' >&2\necho '  Vulkan0: AMD Radeon 8060S Graphics (RADV GFX1151) (98304 MiB, 97012 MiB free)'";

    /// The same machine when no Vulkan device came: the processor's backend
    /// and a list with nothing on it. llama.cpp writes no line that tells a
    /// Vulkan backend that failed from one that found no GPU.
    const NAMES_NONE_ZEN4: &str = "echo 'Available devices:'\necho '0.00.427.675 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-zen4.so' >&2\necho '  (none)'";

    /// What a machine with an NVIDIA card answers.
    const NAMES_CUDA: &str = "echo '0.00.9 I load_backend: loaded CUDA backend from /usr/lib/llama-cpp/libggml-cuda.so' >&2\necho 'Available devices:'\necho '0.00.427.675 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-haswell.so' >&2\necho '  CUDA0: NVIDIA GeForce RTX 3080 Ti (12288 MiB, 11850 MiB free)'";

    /// Tick until the keeper starts the stand-in server once more, then wait
    /// for the mark of that start, the one that makes `count`. The look that
    /// starts it is the last one taken: a server that ends at once would be
    /// found ended and started again by the next look, before a shell that
    /// takes its time had written the mark of the first. The looks run out
    /// after a minute at the least, which no runner reaches: each start is a
    /// shell's, and the questions before it are too.
    async fn tick_until_started(rig: &Rig, keeper: &mut Keeper, count: usize) {
        let before = keeper.pid();
        for _ in 0..60_000 {
            keeper.tick().await;
            if keeper.pid().is_some_and(|pid| Some(pid) != before) {
                return rig.started(count).await;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("the server was not started {count} times");
    }

    /// On a machine that may run a model on a GPU, the first start waits for
    /// the program's list, in the state that says so, then runs the model on
    /// the GPU the list gives, and the status names it.
    #[tokio::test]
    async fn on_a_machine_with_a_gpu_the_server_waits_for_the_list_and_runs_the_model_on_its_gpu() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("gpu", "exec sleep 30");
        rig.has_gpu();
        rig.program_does("exec sleep 30", NAMES_STRIX);
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.patient_keeper();
        keeper.tick().await;
        let first = rig.status();
        assert_eq!((rig.starts(), first.state, first.pid), (0, ServiceState::Starting, None), "no start before the list");
        assert!(first.reason.contains("which GPU"), "{}", first.reason);
        tick_until_started(&rig, &mut keeper, 1).await;
        let args = rig.args();
        let at = args.iter().position(|a| a == "--device").expect("--device");
        assert_eq!(args[at + 1], "Vulkan0");
        keeper.tick().await;
        let device = rig.status().device.expect("the status names the GPU");
        assert_eq!((device.name.as_str(), device.unified, device.total_mib), ("Vulkan0", true, 98304));
        assert_eq!(rig.questions(), 1, "the list is asked for once");
        keeper.stop().await;
    }

    /// Before the services start, the record the brain reads says what the
    /// settings ask, with no server started and no program asked: the brain
    /// starts after it, and a request it sends early (a resume briefing at a
    /// boot) finds a server that is coming and waits for it. Without a record
    /// the brain took the machine for one without embrad and sent the request
    /// where nobody listened yet. The first look goes on from there as it
    /// always did.
    #[tokio::test]
    async fn the_first_record_of_a_boot_is_written_before_the_services_and_starts_nothing() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("announce", "exec sleep 30");
        rig.has_gpu();
        rig.program_does("exec sleep 30", NAMES_STRIX);
        // Nothing asked for.
        rig.keeper().announce();
        assert_eq!((rig.status().state, rig.status().model), (ServiceState::Off, None));

        // A model: coming, with its window, and nothing done yet.
        let wanted = Wanted::new(MODEL);
        rig.want(Some(&wanted));
        let mut keeper = rig.patient_keeper();
        keeper.announce();
        let first = rig.status();
        assert_eq!((first.state, first.model, first.context, first.pid), (ServiceState::Starting, Some(MODEL), Some(wanted.context), None));
        assert_eq!(first.reason, BEFORE_THE_SERVICES);
        assert!(keeper.pids().is_empty() && matches!(keeper.backend, Backend::Unasked), "nothing started and nothing asked");
        assert_eq!((rig.starts(), rig.questions()), (0, 0));
        // The reconcile loop's first look: the program is asked for its
        // list, as at any boot, and the server started on the GPU it names.
        keeper.tick().await;
        let looked = rig.status();
        assert_eq!((looked.state, looked.model), (ServiceState::Starting, Some(MODEL)));
        assert!(looked.reason.contains("which GPU"), "{}", looked.reason);
        tick_until_started(&rig, &mut keeper, 1).await;
        keeper.stop().await;

        // A model whose file is not there: said at once, as the first look says it.
        let other = native::by_id("qwen4-35b-a3b").expect("in the catalogue");
        rig.want(Some(&Wanted::new(other)));
        rig.keeper().announce();
        let first = rig.status();
        assert_eq!((first.state, first.model, first.reason.as_str()), (ServiceState::Unavailable, Some(other), "qwen4-35b-a3b is not installed"));
        // Settings this release cannot take.
        std::fs::write(&rig.paths.settings, "model=not-a-model\n").unwrap();
        rig.keeper().announce();
        let first = rig.status();
        assert_eq!(first.state, ServiceState::Unavailable);
        assert!(first.reason.starts_with("the settings were not taken ("), "{}", first.reason);
        // Native models switched off on the kernel line.
        Keeper::with_paths(false, true, rig.paths.clone()).announce();
        assert_eq!((rig.status().state, rig.status().reason.as_str()), (ServiceState::Disabled, SWITCHED_OFF));

        // And `main` writes it before it starts the services, the brain among them.
        let main = include_str!("main.rs");
        let announce = main.find("supervisor.announce_model_server();").expect("main writes the first record");
        let services = main.find("supervisor.start_all()").expect("main starts the services");
        assert!(announce < services, "the first record comes before the services");
    }

    /// `embra.nativedraft=on`: a model whose file carries the block is
    /// started with the draft's two words after every other argument, and
    /// a boot without the word starts it as before. A model whose file has
    /// no such block is given none in either boot.
    #[tokio::test]
    async fn embra_nativedraft_on_starts_a_model_that_carries_the_block_with_the_draft() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        assert!(MODEL.drafts, "the rig's model carries the block");
        assert_eq!(draft_args(MODEL), ["--spec-type", "draft-mtp"]);
        let inkling = native::by_id("inkling-2-mini").unwrap();
        assert!(draft_args(inkling).is_empty(), "a file without the block is asked for no draft");
        for (asked, tag) in [(true, "draft"), (false, "nodraft")] {
            let rig = Rig::new(tag, "exec sleep 30");
            rig.want(Some(&Wanted::new(MODEL)));
            let mut keeper = Keeper::with_paths(true, false, rig.paths.clone()).drafting(asked);
            keeper.backend_ticks_max = u32::MAX;
            keeper.tick().await;
            rig.started(1).await;
            let plain = server_args(&Wanted::new(MODEL), &rig.paths, false, None);
            let mut expected = plain.clone();
            if asked {
                expected.extend(draft_args(MODEL));
            }
            assert_eq!(rig.args(), expected, "asked: {asked}");
            assert_eq!(rig.args().iter().any(|a| a == "--spec-type"), asked);
            keeper.stop().await;
        }
    }

    /// `embra.nativegpu=off`: no wait and no GPU, on the same machine.
    #[tokio::test]
    async fn embra_nativegpu_off_starts_the_server_at_once_on_the_processor() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("nogpu", "exec sleep 30");
        rig.has_gpu();
        rig.program_does("exec sleep 30", NAMES_STRIX);
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = Keeper::with_paths(true, false, rig.paths.clone());
        keeper.backend_ticks_max = u32::MAX;
        keeper.tick().await;
        rig.started(1).await;
        let args = rig.args();
        assert_eq!(args[args.iter().position(|a| a == "--device").unwrap() + 1], "none");
        keeper.tick().await;
        assert_eq!(rig.status().device, None);
        keeper.stop().await;
    }

    /// A server that ends before it answered on its GPU is started on the
    /// processor next; settings that change give the GPU its turn again.
    #[tokio::test]
    async fn a_server_that_ends_before_it_answers_on_its_gpu_is_started_next_on_the_processor() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("gpufail", "exit 3");
        rig.has_gpu();
        rig.program_does("exit 3", NAMES_STRIX);
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.patient_keeper();
        tick_until_started(&rig, &mut keeper, 1).await;
        let device_of = |args: &[String]| args[args.iter().position(|a| a == "--device").unwrap() + 1].clone();
        assert_eq!(device_of(&rig.args()), "Vulkan0");
        tick_until_started(&rig, &mut keeper, 2).await;
        assert_eq!(device_of(&rig.args()), "none", "the next start is on the processor");
        rig.want(Some(&Wanted { model: MODEL, context: 32_768 }));
        tick_until_started(&rig, &mut keeper, 3).await;
        assert_eq!(device_of(&rig.args()), "Vulkan0", "other settings: the GPU again");
        keeper.stop().await;
    }

    /// A program that does not answer holds a start back as long as its
    /// question runs, and the server then starts on the processor with the
    /// program asked once more beside it. That answer serves the next start,
    /// which asks nobody and waits for nobody.
    #[tokio::test]
    async fn a_question_that_has_to_be_ended_holds_one_start_back_and_its_second_answer_serves_the_next() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("gpuwait", "exec sleep 30");
        rig.has_gpu();
        rig.program_does("exec sleep 30", &rig.asked_by_turn(1, "exec sleep 30", NAMES_STRIX));
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.keeper();
        keeper.backend_ticks_max = 4;
        // The look that asks, and the three the question is left alone for.
        // The stand-in counts the question before it hangs: the looks wait
        // for that count, or the one that ends it could come first.
        for look in 0..4 {
            keeper.tick().await;
            if look == 0 {
                rig.asked(1).await;
            }
            assert_eq!((rig.starts(), rig.status().state), (0, ServiceState::Starting), "look {look}");
        }
        // The look that ends it starts the server, on the processor.
        keeper.tick().await;
        rig.started(1).await;
        assert_eq!(rig.device_arg(), "none");
        assert!(keeper.ended_once && keeper.missed, "a list that did not come is one that is missing");
        // Asked again beside that start, and the server stays where it is.
        // That answer is looked for as long as it takes: the bound on looks
        // was the first question's to test.
        keeper.backend_ticks_max = u32::MAX;
        rig.answered(&mut keeper).await;
        assert_eq!((rig.questions(), rig.starts()), (2, 1));
        assert!(!keeper.missed);
        keeper.tick().await;
        assert_eq!(rig.status().device, None, "a model started on the processor stays there until its next start");
        // The next start takes the GPU of that answer at once.
        rig.want(Some(&Wanted { model: MODEL, context: 8_192 }));
        keeper.tick().await;
        rig.started(2).await;
        assert_eq!((rig.device_arg().as_str(), rig.questions()), ("Vulkan0", 2));
        keeper.stop().await;
    }

    /// After a question that had to be ended, no start of the boot waits for
    /// one again: the program is asked beside each start while its list is
    /// wanted, and the backend it named stays in the status meanwhile.
    #[tokio::test]
    async fn no_start_waits_again_after_a_question_was_ended_and_the_backends_name_stays() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("gpuhang", "exec sleep 30");
        rig.has_gpu();
        // It names its backend and never comes to its list.
        let hangs = "echo '0.00.427.675 I load_backend: loaded CPU backend from /usr/lib/llama-cpp/libggml-cpu-zen4.so' >&2\nexec sleep 30";
        rig.program_does("exec sleep 30", hangs);
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.keeper();
        keeper.backend_ticks_max = 2;
        // The look that asks. The question names its backend before it
        // hangs: the looks that end it wait for that.
        keeper.tick().await;
        rig.said("load_backend").await;
        // The looks that end it: the last starts the server on the processor
        // and asks again beside it. No look is taken after that one here: a
        // look counts toward the second question's own bound.
        for _ in 0..keeper.backend_ticks_max {
            keeper.tick().await;
        }
        assert!(keeper.pid().is_some(), "the look that ended the question started the server");
        rig.started(1).await;
        // Asked again beside the start: that question counts itself before
        // it hangs too.
        rig.asked(2).await;
        assert_eq!((rig.device_arg().as_str(), rig.questions()), ("none", 2), "the processor, and asked again beside the start");
        assert!(matches!(keeper.backend, Backend::Asked(..)));
        assert_eq!(rig.status().backend.as_deref(), Some("zen4"), "the name of the first answer, while the program is asked again");
        // Other settings: a start at once, in the look that sees them.
        rig.want(Some(&Wanted { model: MODEL, context: 8_192 }));
        keeper.tick().await;
        rig.started(2).await;
        assert_eq!((rig.status().state, rig.device_arg().as_str()), (ServiceState::Loading, "none"));
        keeper.stop().await;
    }

    /// llama.cpp's Vulkan backend gives up as a whole on any error of its
    /// start. An answer with no Vulkan device, on a machine whose render node
    /// is amdgpu's, has left the GPU out: the program is asked once more for
    /// the same start, and the model runs on the GPU the second answer lists.
    #[tokio::test]
    async fn a_start_asks_once_more_for_a_gpu_the_answer_left_out_and_takes_the_one_the_second_answer_lists() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("gpumiss", "exec sleep 30");
        rig.has_gpu();
        rig.program_does("exec sleep 30", &rig.asked_by_turn(1, NAMES_NONE_ZEN4, NAMES_STRIX));
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.patient_keeper();
        keeper.tick().await;
        assert_eq!((rig.starts(), rig.status().state), (0, ServiceState::Starting));
        tick_until_started(&rig, &mut keeper, 1).await;
        assert_eq!((rig.device_arg().as_str(), rig.questions()), ("Vulkan0", 2));
        assert!(!keeper.missed);
        keeper.tick().await;
        let status = rig.status();
        assert_eq!((status.device.map(|d| d.name), status.backend.as_deref()), (Some("Vulkan0".to_string()), Some("zen4")));
        keeper.stop().await;
    }

    /// A Vulkan device that is missing twice is the program's word for the
    /// boot: the image has no driver that runs a model on every GPU under
    /// these kernel drivers (an Intel GPU from before Skylake). The first
    /// start costs one more question, and no later start asks or waits.
    #[tokio::test]
    async fn a_vulkan_device_that_is_missing_twice_is_the_programs_word_for_the_boot() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("gpugone", "exec sleep 30");
        rig.has_render_node("renderD128", "i915");
        rig.program_does("exec sleep 30", NAMES_NONE_ZEN4);
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.patient_keeper();
        tick_until_started(&rig, &mut keeper, 1).await;
        assert_eq!((rig.device_arg().as_str(), rig.questions()), ("none", 2));
        assert!(!keeper.missed && keeper.unsure_misses == UNSURE_MISSES_MAX);
        rig.want(Some(&Wanted { model: MODEL, context: 8_192 }));
        keeper.tick().await;
        rig.started(2).await;
        assert_eq!((rig.device_arg().as_str(), rig.questions()), ("none", 2), "no question and no wait at the next start");
        keeper.stop().await;
    }

    /// The rig's cards: a node's file says what its card offers (`vulkan`,
    /// `gl`). A node that says `refuses`, and one asked as another kind
    /// than a virtio-gpu, answers with an error, as a card does whose driver
    /// is another's.
    fn card_of_the_rig(kind: virtual_gpu::Kind, node: &Path) -> std::io::Result<virtual_gpu::Offer> {
        let said = std::fs::read_to_string(node)?;
        if said.contains("refuses") || !matches!(kind, virtual_gpu::Kind::VirtioGpu) {
            return Err(std::io::Error::other("the card refuses"));
        }
        Ok(virtual_gpu::Offer { gl: said.contains("gl"), vulkan: said.contains("vulkan") })
    }

    /// A virtual machine's card whose hypervisor offers it no Vulkan asks for
    /// nothing: one question a boot, as before.
    #[tokio::test]
    async fn a_virtual_machines_card_that_offers_no_vulkan_is_asked_about_once_a_boot() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("gpuvirt", "exec sleep 30");
        rig.has_render_node("renderD128", "virtio-pci");
        rig.program_does("exec sleep 30", NAMES_NONE_ZEN4);
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.patient_keeper();
        keeper.tick().await;
        assert_eq!((rig.starts(), rig.status().state), (0, ServiceState::Starting), "the first start waits all the same");
        tick_until_started(&rig, &mut keeper, 1).await;
        assert_eq!((rig.device_arg().as_str(), rig.questions()), ("none", 1));
        assert!(!keeper.missed && keeper.unsure_misses == 0);
        keeper.stop().await;
    }

    /// NVIDIA's device node with no CUDA device on the list is a GPU left
    /// out for sure: one more question for the start, the GPU of the second
    /// answer, and with a GPU that stays left out one more question at every
    /// start. `embra.nativegpu=off` asks for nothing of the kind.
    #[tokio::test]
    async fn nvidias_device_without_a_cuda_device_on_the_list_is_asked_for_again_at_every_start() {
        let _children = crate::supervisor::test_support::CHILDREN.lock().await;
        let rig = Rig::new("cudamiss", "exec sleep 30");
        rig.has_nvidia();
        rig.program_does("exec sleep 30", &rig.asked_by_turn(1, NAMES_HASWELL, NAMES_CUDA));
        rig.want(Some(&Wanted::new(MODEL)));
        let mut keeper = rig.patient_keeper();
        tick_until_started(&rig, &mut keeper, 1).await;
        assert_eq!((rig.device_arg().as_str(), rig.questions()), ("CUDA0", 2));
        keeper.stop().await;

        let gone = Rig::new("cudagone", "exec sleep 30");
        gone.has_nvidia();
        gone.program_does("exec sleep 30", NAMES_HASWELL);
        gone.want(Some(&Wanted::new(MODEL)));
        let mut keeper = gone.patient_keeper();
        tick_until_started(&gone, &mut keeper, 1).await;
        assert_eq!((gone.device_arg().as_str(), gone.questions()), ("none", 1 + REASKS_A_START as usize));
        for _ in 0..3 {
            keeper.tick().await;
        }
        assert_eq!(gone.questions(), 2, "nobody is asked while the server runs");
        gone.want(Some(&Wanted { model: MODEL, context: 8_192 }));
        tick_until_started(&gone, &mut keeper, 2).await;
        assert_eq!((gone.device_arg().as_str(), gone.questions()), ("none", 3), "one more question for the next start");
        assert!(keeper.missed);
        keeper.stop().await;

        let off = Rig::new("cudaoff", "exec sleep 30");
        off.has_nvidia();
        off.program_does("exec sleep 30", NAMES_HASWELL);
        off.want(Some(&Wanted::new(MODEL)));
        let mut keeper = Keeper::with_paths(true, false, off.paths.clone());
        keeper.backend_ticks_max = u32::MAX;
        keeper.tick().await;
        off.started(1).await;
        off.answered(&mut keeper).await;
        assert!(!keeper.missed, "with the GPU switched off nothing is missing");
        assert_eq!((off.device_arg().as_str(), off.questions()), ("none", 1));
        keeper.stop().await;
    }

    /// What is missing is read from the kernel's nodes and from the answer.
    #[test]
    fn a_gpu_is_missing_when_its_node_is_there_and_the_answer_has_nothing_for_it() {
        let _children = crate::supervisor::test_support::CHILDREN.blocking_lock();
        let rig = Rig::new("missing", "exit 0");
        let answer = |script: &str| -> String {
            script.lines().filter_map(|line| line.strip_prefix("echo '")).map(|rest| rest.split('\'').next().unwrap_or("")).collect::<Vec<_>>().join("\n")
        };
        let none = answer(NAMES_NONE_ZEN4);
        let sure = |what: &str| Some(Missing { what: what.to_string(), sure: true });
        let unsure = |what: &str| Some(Missing { what: what.to_string(), sure: false });
        // No GPU's node: nothing can be missing, whatever the answer says.
        assert_eq!(missing_gpu(&rig.paths, &none, &[], "exit code 0"), None);
        assert_eq!(missing_gpu(&rig.paths, "", &[], "signal 11"), None);
        // A render node of a driver the image has no Vulkan driver for
        // (VMware's), and a virtual machine's virtio-gpu that offers no
        // Vulkan, one that offers OpenGL alone and one that cannot be asked:
        // the same.
        rig.has_render_node("renderD129", "vmwgfx");
        assert_eq!(vulkan_gpus(&rig.paths), Vec::<String>::new());
        assert_eq!(missing_gpu(&rig.paths, &none, &[], "exit code 0"), None);
        rig.has_render_node("renderD129", "virtio-pci");
        for offer in ["", "gl", "refuses"] {
            rig.card_offers("renderD129", offer);
            assert_eq!(vulkan_gpus(&rig.paths), Vec::<String>::new(), "{offer:?}");
            assert_eq!(missing_gpu(&rig.paths, &none, &[], "exit code 0"), None, "{offer:?}");
        }
        // One that offers Vulkan is a GPU the image's Venus driver runs a
        // model on, on either transport: a list without a Vulkan device
        // leaves it out, not for sure, and the host's GPU on the list is
        // enough.
        for (offer, driver) in [("vulkan", "virtio-pci"), ("gl vulkan", "virtio-mmio")] {
            rig.has_render_node("renderD129", driver);
            rig.card_offers("renderD129", offer);
            assert_eq!(vulkan_gpus(&rig.paths), [format!("renderD129 ({driver})")]);
            assert_eq!(missing_gpu(&rig.paths, &none, &[], "exit code 0"), unsure(&format!("no Vulkan device is on its list, and the kernel has renderD129 ({driver})")));
        }
        let venus = "Available devices:\n  Vulkan0: Virtio-GPU Venus (NVIDIA GeForce RTX 3080 Ti) (12288 MiB, 12000 MiB free)\n";
        assert_eq!(missing_gpu(&rig.paths, venus, &native::devices_of_answer(venus), "exit code 0"), None);
        std::fs::remove_file(rig.paths.dev.join("dri/renderD129")).unwrap();
        // amdgpu's and i915's: a list without a Vulkan device leaves them
        // out, not for sure.
        rig.has_render_node("renderD128", "amdgpu");
        rig.has_render_node("renderD130", "i915");
        assert_eq!(vulkan_gpus(&rig.paths), ["renderD128 (amdgpu)", "renderD130 (i915)"]);
        assert_eq!(missing_gpu(&rig.paths, &none, &[], "exit code 0"), unsure("no Vulkan device is on its list, and the kernel has renderD128 (amdgpu), renderD130 (i915)"));
        let strix = answer(NAMES_STRIX);
        assert_eq!(missing_gpu(&rig.paths, &strix, &native::devices_of_answer(&strix), "exit code 0"), None, "one Vulkan device on the list is enough");
        assert_eq!(missing_gpu(&rig.paths, "", &[], "signal 11"), sure("its list of GPUs did not come (signal 11)"));
        // NVIDIA's node beside them: sure, and each named.
        rig.has_nvidia();
        assert_eq!(
            missing_gpu(&rig.paths, &none, &[], "exit code 0"),
            sure("no CUDA device is on its list, and NVIDIA's device node is there; no Vulkan device is on its list, and the kernel has renderD128 (amdgpu), renderD130 (i915)")
        );
        let cuda = answer(NAMES_CUDA);
        assert_eq!(
            missing_gpu(&rig.paths, &cuda, &native::devices_of_answer(&cuda), "exit code 0"),
            unsure("no Vulkan device is on its list, and the kernel has renderD128 (amdgpu), renderD130 (i915)"),
            "CUDA's device is on the list"
        );
        // Without the build's backend for it, a node asks for nothing.
        std::fs::remove_file(rig.paths.backend_dir.join("libggml-vulkan.so")).unwrap();
        assert_eq!(missing_gpu(&rig.paths, &cuda, &native::devices_of_answer(&cuda), "exit code 0"), None);
    }

    /// The kernel drivers of the table are the ones the image has a Vulkan
    /// driver for: Mesa's names in the image check's own line, which is one
    /// for both architectures.
    #[test]
    fn the_vulkan_table_names_the_drivers_the_image_is_held_to() {
        let script = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/lib/image-common.sh")).unwrap();
        let line = script.lines().find(|l| l.trim_start().starts_with("gallium=\"")).expect("assert_mesa_runtime's line of drivers");
        let vulkan: Vec<&str> = line.split("vulkan=\"").nth(1).and_then(|r| r.split('"').next()).expect("its Vulkan list").split(',').collect();
        for (kernel, mesa) in VULKAN_DRIVERS {
            assert!(vulkan.contains(&mesa), "{kernel}'s Vulkan driver {mesa} is not in the image's ({vulkan:?})");
        }
        for mesa in &vulkan {
            assert!(VULKAN_DRIVERS.iter().any(|(_, m)| m == mesa), "the image builds the Vulkan driver {mesa}, and no kernel driver of the table is its");
        }
        let external = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/external.mk")).unwrap();
        assert!(external.contains(&format!("-Dvulkan-drivers={}", vulkan.join(","))), "buildroot/external.mk builds another list than the image check reads");
    }

    #[test]
    fn the_backends_name_arriving_is_no_new_state() {
        let mut loading = Status::of(ServiceState::Loading, 0);
        (loading.model, loading.context, loading.pid) = (Some(MODEL), Some(65_536), Some(412));
        // The first status is stamped.
        let first = to_publish(None, loading.clone(), 100).unwrap();
        assert_eq!(first.since, 100);
        // The same again: nothing to write, however late.
        assert_eq!(to_publish(Some(&first), loading.clone(), 160), None);
        // The name arrives: written, and the state began when it began.
        let named = Status { backend: Some("haswell".to_string()), ..loading.clone() };
        let second = to_publish(Some(&first), named.clone(), 160).unwrap();
        assert_eq!((second.since, second.backend.as_deref()), (100, Some("haswell")));
        assert_eq!(to_publish(Some(&second), named.clone(), 200), None);
        // The state moves: stamped anew, with the name or without.
        let ready = Status { state: ServiceState::Ready, ..named.clone() };
        assert_eq!(to_publish(Some(&second), ready.clone(), 200).unwrap().since, 200);
        let both = Status { state: ServiceState::Ready, ..named };
        assert_eq!(to_publish(Some(&first), both, 300).unwrap().since, 300, "the name and the state at once");
        // The name goes with the server it was said of: a new state.
        let off = Status::of(ServiceState::Off, 0);
        assert_eq!(to_publish(Some(&second), off, 400).unwrap().since, 400);
    }

    #[test]
    fn the_log_is_cut_back_to_its_end() {
        let dir = std::env::temp_dir().join(format!("embrad-native-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("native-model.log");
        std::fs::write(&log, "short\n").unwrap();
        trim_log(&log);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "short\n", "under the limit it is left");
        assert_eq!(last_log_line(&log).as_deref(), Some("short"));

        let mut long = vec![b'a'; (LOG_MAX + 10) as usize];
        long.extend_from_slice(b"\nthe last line\n\n");
        std::fs::write(&log, &long).unwrap();
        trim_log(&log);
        let kept = std::fs::read(&log).unwrap();
        assert!(kept.len() as u64 > LOG_KEEP && (kept.len() as u64) < LOG_KEEP + 200, "{}", kept.len());
        assert!(kept.starts_with(b"[embrad] the log passed 8 MiB; its last 1 MiB follows\n"));
        assert_eq!(last_log_line(&log).as_deref(), Some("the last line"));
        assert_eq!(last_log_line(&dir.join("none")), None);

        // A log with limits of its own.
        let small = dir.join("wlan0.log");
        std::fs::write(&small, [vec![b'a'; 300 * 1024], b"\nthe end\n".to_vec()].concat()).unwrap();
        cut_back(&small, 256 * 1024, 64 * 1024);
        let kept = std::fs::read(&small).unwrap();
        assert!(kept.starts_with(b"[embrad] the log passed 256 KiB; its last 64 KiB follows\n") && kept.ends_with(b"\nthe end\n"));
        assert!((64 * 1024..65 * 1024).contains(&kept.len()), "{}", kept.len());

        // A link at the log's place is not followed: the file it names is not cut back.
        let elsewhere = dir.join("elsewhere");
        std::fs::write(&elsewhere, &long).unwrap();
        std::fs::remove_file(&log).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &log).unwrap();
        trim_log(&log);
        assert_eq!(std::fs::read(&elsewhere).unwrap().len(), long.len(), "what a link names is left as it is");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
