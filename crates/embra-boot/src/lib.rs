//! The boot contract embra-init, embrad and embra-update share: the slot the
//! kernel line names, where a partition is by its GPT name, GRUB's
//! environment block on the EFI System Partition, the A/B state it carries,
//! the release stamp a slot ships with, the boot console a message for the
//! operator goes to (the serial line and the display both) and a prompt reads
//! from, the network cards of the machine, the lease embrad records and the
//! console URLs that follow from it, the web console's access token on STATE,
//! what embrad made of the clock at boot (and the date arithmetic that
//! reads the release stamp's build time), and what an installer needs: the
//! layout, the medium, the disks. The native models (experimental) have
//! their contract here too: the catalogue, and the records embrad, the brain
//! and the updater pass each other. So has the licence the OS is released
//! under: where its text is in the root filesystem, and its version line. So
//! have the programs the brain reads a PDF with, which the image check holds
//! a root filesystem to, and what a virtual machine's own GPU offers its
//! guest, which embrad asks of the card. So has disk encryption: what a
//! volume is, the mappings STATE and DATA are opened as, and the one builder
//! of a cryptsetup call. So has the swarm (experimental): the ports and the
//! group its service speaks on, where its files are, the operator's setting
//! and embrad's record of the service. So has embraOS-QNM (experimental):
//! its service's port and files, the operator's settings and embrad's record
//! of the service; the web console's two pages, with
//! the URLs the banner prints for each; what a program is handed of its
//! parent's descriptors; which URL the updater may fetch from; and where the
//! soul's seal stands on STATE. No runtime
//! and no dependency but `libc`: embra-init runs it from the initramfs,
//! before anything else exists.

pub mod clock;
pub mod cmdline;
pub mod console;
pub mod console_login;
pub mod disks;
pub mod documents;
pub mod esp;
pub mod exec;
pub mod gpu;
pub mod gpu_meter;
pub mod grubenv;
pub mod layout;
pub mod license;
pub mod loopdev;
pub mod luks;
pub mod mdns;
pub mod media;
pub mod names;
pub mod native_model;
pub mod net;
pub mod net_lease;
pub mod net_settings;
pub mod next_boot;
pub mod partitions;
mod private_file;
pub mod qnm;
pub mod release;
pub mod seal;
pub mod slot;
pub mod virtual_gpu;
pub mod vt;
pub mod web_token;
pub mod whole;
pub mod wifi;
pub mod state;
pub mod status;
pub mod swarm;
pub mod update_source;
pub mod web;

pub use clock::ClockStatus;
pub use cmdline::{BootMode, Cmdline, CmdlineError, KioskGpu, KioskMode, KioskPaint, TimeServer};
pub use grubenv::{GrubEnv, GrubEnvError};
pub use release::{Release, ReleaseError};
pub use slot::Slot;
pub use state::{BootState, SlotStatus};
pub use status::{BootStatus, DisplayConsole, FailedJob, Job};
