//! The kernel command line: the slot GRUB booted, a maintenance mode, a
//! trial boot, and the `embra.*` knobs embrad reads. The last occurrence of
//! a knob wins, so an entry of the boot menu and the string run-qemu.sh
//! appends can both override GRUB's defaults.

use crate::slot::Slot;
use std::ffi::OsString;
use std::fmt;

/// Where the kernel publishes its command line.
pub const PATH: &str = "/proc/cmdline";

/// What PID 1 keeps of the environment the kernel hands init: the two
/// variables the kernel sets itself, `HOME` and `TERM` (`envp_init` in its
/// `init/main.c`). Every other `KEY=value` is one the boot line carried,
/// since the kernel passes each undotted option with a value to init's
/// environment. That includes a `PATH`, which the kernel never sets: none
/// is kept, and a program started by its name alone is looked for in the C
/// library's default directories. embrad reads `EMBRA_PROVIDER`, the API
/// keys and the bearers from its environment, and the C library's loader
/// reads `LD_PRELOAD`, `LD_LIBRARY_PATH`, `LD_AUDIT` and `GLIBC_TUNABLES`
/// before a dynamically linked program's own code runs. So embra-init
/// starts embrad with these alone ([`kept_environment`]) and embrad scrubs
/// its environment to them again: the boot line is a channel for `embra.*`
/// knobs.
pub const KEPT_AT_BOOT: [&str; 2] = ["HOME", "TERM"];

/// Whether PID 1 keeps the variable `name` ([`KEPT_AT_BOOT`]).
pub fn kept_at_boot(name: &str) -> bool {
    KEPT_AT_BOOT.contains(&name)
}

/// An environment split by [`kept_at_boot`]: the variables kept, in their
/// order and with their values as they are, and the names of the rest
/// (a name that is not UTF-8 is one of the rest).
pub fn kept_environment<I: IntoIterator<Item = (OsString, OsString)>>(vars: I) -> (Vec<(OsString, OsString)>, Vec<OsString>) {
    let (mut kept, mut dropped) = (Vec::new(), Vec::new());
    for (name, value) in vars {
        if name.to_str().is_some_and(kept_at_boot) {
            kept.push((name, value));
        } else {
            dropped.push(name);
        }
    }
    (kept, dropped)
}

pub const SLOT_KEY: &str = "embra.slot";
pub const MODE_KEY: &str = "embra.mode";
pub const TRIAL_KEY: &str = "embra.trial";
pub const WEB_KEY: &str = "embra.web";
pub const TUI_KEY: &str = "embra.tui";
pub const DB_VERBOSE_KEY: &str = "embra.dbverbose";
pub const LOG_LEVEL_KEY: &str = "embra.loglevel";
pub const GRAPHICS_KEY: &str = "embra.graphics";
pub const COLS_KEY: &str = "embra.cols";
pub const ROWS_KEY: &str = "embra.rows";
/// The display console: the web console on the machine's display.
pub const KIOSK_KEY: &str = "embra.kiosk";
/// The display console's keyboard layout (an XKB layout name).
pub const KEYBOARD_KEY: &str = "embra.kbd";
/// The display console's device scale, 1 or 2.
pub const KIOSK_SCALE_KEY: &str = "embra.kioskscale";
/// The display console's video mode: `<width>x<height>`, or `native` for the
/// display's own. GRUB reads the same knob for the firmware's framebuffer
/// (`buildroot/board/embraos/grub.cfg.in`, `boot_slot`).
pub const KIOSK_MODE_KEY: &str = "embra.kioskmode";

/// What `embra.kioskmode=` asks of the display console's video mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KioskMode {
    /// The display's own: the firmware's mode, a driver's preferred one.
    Native,
    /// `<width>x<height>`, in pixels.
    Size(u32, u32),
}

impl KioskMode {
    /// `native`, or `<width>x<height>`, each a number of one to five digits
    /// that begins with none of zero: the two forms GRUB's pattern takes, so
    /// both read a line alike.
    pub fn parse(value: &str) -> Option<Self> {
        if value == "native" {
            return Some(Self::Native);
        }
        let (w, h) = value.split_once('x')?;
        let number = |s: &str| (s.len() <= 5 && !s.starts_with('0') && s.chars().all(|c| c.is_ascii_digit())).then(|| s.parse::<u32>().ok()).flatten();
        Some(Self::Size(number(w)?, number(h)?))
    }
}
/// How the display console's page is drawn. The display console leaves
/// WebKit its default: the page's layers painted by CPU threads and by GPU
/// threads beside them, on the card's GL where the image has one for its
/// driver and on Mesa's software GL (`kms_swrast`) on every other card.
/// `embra.kioskpaint=cpu` asks WebKit for its CPU painting
/// alone for one boot. A 2D canvas is drawn through Skia's GPU backend
/// either way: WebKit accelerates a canvas whatever that switch says.
pub const KIOSK_PAINT_KEY: &str = "embra.kioskpaint";

/// What `embra.kioskpaint=` asks of the display console's drawing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KioskPaint {
    /// The layers painted by Skia's CPU code alone.
    Cpu,
    /// WebKit's default: what the display console draws with.
    Gpu,
}

impl KioskPaint {
    /// `cpu` or `gpu`, and nothing else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "cpu" => Some(Self::Cpu),
            "gpu" => Some(Self::Gpu),
            _ => None,
        }
    }
}
/// Whether the display console draws on the machine's GPU. It does by
/// default wherever the image carries a Mesa driver for the card it shows
/// (embrad's display profile); `embra.kioskgpu=off` draws it in software,
/// through Mesa's kms_swrast, for one boot.
pub const KIOSK_GPU_KEY: &str = "embra.kioskgpu";

/// What `embra.kioskgpu=` asks of the display console's drawing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KioskGpu {
    /// On the GPU wherever the image has the card's driver: the default.
    On,
    /// In software on any card.
    Off,
}

impl KioskGpu {
    /// `on` or `off`, and nothing else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}
/// The installation medium, instead of the scan (`embra.media=/dev/sr0`).
pub const MEDIA_KEY: &str = "embra.media";
/// The time server embrad asks at boot (`embra.ntp=<host>[:<port>]`), or
/// `embra.ntp=off` for none.
pub const TIME_SERVER_KEY: &str = "embra.ntp";

/// What `embra.ntp=` asks of the time fetch at boot (`embrad/src/clock.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeServer<'a> {
    /// No knob on the line: embrad's own default server.
    Default,
    /// `embra.ntp=off`: no time server is asked.
    Off,
    /// `embra.ntp=<host>` or `<host>:<port>`: a name, an IPv4 address, or an
    /// IPv6 address (in brackets when a port follows).
    Named { host: &'a str, port: u16 },
}

impl<'a> TimeServer<'a> {
    /// NTP's port, used when the knob names none.
    pub const NTP_PORT: u16 = 123;

    /// `off`, or a host with an optional port. A host is letters, digits,
    /// dots and dashes, or an IPv6 address; anything else is no value, so a
    /// garbled knob changes nothing.
    pub fn parse(value: &'a str) -> Option<Self> {
        if value == "off" {
            return Some(TimeServer::Off);
        }
        let (host, port) = if let Some(rest) = value.strip_prefix('[') {
            let (host, tail) = rest.split_once(']')?;
            if !host.contains(':') {
                return None;
            }
            match tail {
                "" => (host, None),
                tail => (host, Some(tail.strip_prefix(':')?)),
            }
        } else if value.matches(':').count() == 1 {
            let (host, port) = value.split_once(':')?;
            (host, Some(port))
        } else {
            (value, None)
        };
        let port = match port {
            None => Self::NTP_PORT,
            Some(p) if !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()) => p.parse::<u16>().ok().filter(|p| *p != 0)?,
            Some(_) => return None,
        };
        let named = if host.contains(':') {
            host.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
        } else {
            host.len() <= 253
                && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
                && host.starts_with(|c: char| c.is_ascii_alphanumeric())
        };
        (named && !host.is_empty()).then_some(TimeServer::Named { host, port })
    }
}
/// The installer's target disk, unattended (`embra.install=vda`).
pub const INSTALL_KEY: &str = "embra.install";
/// The installer's target disk for an upgrade in place, unattended
/// (`embra.upgrade=vda`): the installation the disk holds keeps STATE and
/// DATA and takes the medium's OS into the slot that is not the default.
pub const UPGRADE_KEY: &str = "embra.upgrade";
/// `embra.downgrade=1`: an upgrade in place may write a release older than
/// the one installed.
pub const DOWNGRADE_KEY: &str = "embra.downgrade";
/// `embra.license=accept`: the operator who wrote the kernel line accepts
/// the licence the medium carries. An unattended install or upgrade
/// (`embra.install=<disk>`, `embra.upgrade=<disk>`) needs it, since it
/// asks nothing.
pub const LICENSE_KEY: &str = "embra.license";
/// `embra.esp=<partition identifier>`: the partition the boot menu was read
/// from, by its GPT identifier. The menu of an installed disk names its own
/// (`buildroot/board/embraos/grub.cfg.in`), and embra-init takes the slot,
/// STATE and DATA from the disk that holds that partition, so that a second
/// disk with the same layout is never taken for the one that was started.
pub const ESP_KEY: &str = "embra.esp";
/// `embra.loginreset=1`: embrad removes the console login's record before
/// the services start (`console_login`), the way back for a forgotten
/// console passphrase; the boot menu's Diagnostics submenu offers it.
pub const LOGIN_RESET_KEY: &str = "embra.loginreset";

/// What embrad runs: the services, or one maintenance job from the boot
/// menu (`embra.mode=update|backup|restore`, and for disk encryption
/// `embra.mode=encrypt|passphrase`), or the installer from the installation
/// medium (`embra.mode=install`: embra-init boots the rootfs the medium
/// carries), then a reboot. An encryption boot runs with STATE and DATA on
/// tmpfs, as the installer's does: embra-init mounts neither volume
/// (`luks`); a passphrase boot runs after embra-init has opened both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BootMode {
    #[default]
    Normal,
    Update,
    Backup,
    Restore,
    Install,
    /// STATE and DATA converted to LUKS2 volumes where they are, or an
    /// unfinished conversion finished (`embra-update encrypt`).
    Encrypt,
    /// The disk passphrase changed (`embra-update passphrase`).
    Passphrase,
}

impl BootMode {
    pub fn parse(s: &str) -> Option<BootMode> {
        match s {
            "normal" => Some(BootMode::Normal),
            "update" => Some(BootMode::Update),
            "backup" => Some(BootMode::Backup),
            "restore" => Some(BootMode::Restore),
            "install" => Some(BootMode::Install),
            "encrypt" => Some(BootMode::Encrypt),
            "passphrase" => Some(BootMode::Passphrase),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            BootMode::Normal => "normal",
            BootMode::Update => "update",
            BootMode::Backup => "backup",
            BootMode::Restore => "restore",
            BootMode::Install => "install",
            BootMode::Encrypt => "encrypt",
            BootMode::Passphrase => "passphrase",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CmdlineError {
    /// `embra.slot=` with a value that is neither `a` nor `b`.
    InvalidSlot(String),
    /// `embra.mode=` with a value no boot mode has.
    UnknownMode(String),
}

impl fmt::Display for CmdlineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CmdlineError::InvalidSlot(v) => write!(f, "{SLOT_KEY}={v} on the kernel line is not a slot (a or b)"),
            CmdlineError::UnknownMode(v) => {
                write!(f, "{MODE_KEY}={v} on the kernel line is not a boot mode (update, backup, restore, encrypt, passphrase or install)")
            }
        }
    }
}

impl std::error::Error for CmdlineError {}

/// The command line, split on whitespace as the kernel splits it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cmdline {
    tokens: Vec<String>,
}

impl Cmdline {
    /// `/proc/cmdline`; empty when it cannot be read (a host test, not the OS).
    pub fn read() -> Cmdline {
        Cmdline::parse(&std::fs::read_to_string(PATH).unwrap_or_default())
    }

    pub fn parse(text: &str) -> Cmdline {
        Cmdline { tokens: text.split_whitespace().map(str::to_string).collect() }
    }

    pub fn tokens(&self) -> &[String] {
        &self.tokens
    }

    fn values<'a>(&'a self, key: &str) -> impl Iterator<Item = &'a str> + use<'a> {
        let prefix = format!("{key}=");
        self.tokens.iter().filter_map(move |t| t.strip_prefix(prefix.as_str()))
    }

    /// The last `key=value` of the line, its value.
    pub fn last(&self, key: &str) -> Option<&str> {
        self.values(key).last()
    }

    /// The slot GRUB booted. `None` on a line without `embra.slot=` (the
    /// direct-kernel path, a Phase 1 disk); an error on a value that is not
    /// a slot, because the kernel came from one slot and the rootfs would
    /// come from another.
    pub fn slot(&self) -> Result<Option<Slot>, CmdlineError> {
        match self.last(SLOT_KEY) {
            None => Ok(None),
            Some(v) => Slot::parse(v).map(Some).ok_or_else(|| CmdlineError::InvalidSlot(v.to_string())),
        }
    }

    /// The boot mode; `Normal` without `embra.mode=`.
    pub fn mode(&self) -> Result<BootMode, CmdlineError> {
        match self.last(MODE_KEY) {
            None => Ok(BootMode::Normal),
            Some(v) => BootMode::parse(v).ok_or_else(|| CmdlineError::UnknownMode(v.to_string())),
        }
    }

    /// GRUB booted a staged slot (`embra.trial=1`): embrad confirms it once
    /// every service is healthy.
    pub fn trial(&self) -> bool {
        self.last(TRIAL_KEY) == Some("1")
    }

    /// The web console or the serial TUI: the last word of `embra.web` and
    /// `embra.tui` on the line (`embra.web=1`, `embra.tui=0` say web;
    /// `embra.web=0`, `embra.tui=1` say TUI); the serial TUI without either.
    pub fn web_console(&self) -> bool {
        let mut web = false;
        for t in &self.tokens {
            match t.as_str() {
                "embra.web=1" | "embra.tui=0" => web = true,
                "embra.web=0" | "embra.tui=1" => web = false,
                _ => {}
            }
        }
        web
    }

    /// `embra.dbverbose=1`: WardSONDB's per-request log lines.
    pub fn db_verbose(&self) -> bool {
        self.last(DB_VERBOSE_KEY) == Some("1")
    }

    /// `embra.loglevel=<spec>`, the brain's log filter; the last non-empty value.
    pub fn log_level(&self) -> Option<&str> {
        self.values(LOG_LEVEL_KEY).filter(|v| !v.is_empty()).last()
    }

    /// `embra.graphics=<mode>`, the serial console's image protocol; the last non-empty value.
    pub fn graphics(&self) -> Option<&str> {
        self.values(GRAPHICS_KEY).filter(|v| !v.is_empty()).last()
    }

    /// `embra.cols=` and `embra.rows=` for the serial TUI, 80×24 without them.
    pub fn terminal_size(&self) -> (u16, u16) {
        let cols = self.last(COLS_KEY).and_then(|v| v.parse().ok()).unwrap_or(80);
        let rows = self.last(ROWS_KEY).and_then(|v| v.parse().ok()).unwrap_or(24);
        (cols, rows)
    }

    /// `embra.kiosk=1|0`, the display console: the last `1` or `0` wins,
    /// any other value is ignored, and without one `display_console`
    /// decides from the machine.
    pub fn kiosk(&self) -> Option<bool> {
        let mut kiosk = None;
        for t in &self.tokens {
            match t.as_str() {
                "embra.kiosk=1" => kiosk = Some(true),
                "embra.kiosk=0" => kiosk = Some(false),
                _ => {}
            }
        }
        kiosk
    }

    /// `embra.wifi=0`: no wireless driver is loaded in this boot, the way
    /// out when one misbehaves on some card. The last `1` or `0` wins, any
    /// other value is ignored, and without one the drivers are loaded.
    pub fn wifi(&self) -> bool {
        let mut wifi = true;
        for t in &self.tokens {
            match t.as_str() {
                "embra.wifi=1" => wifi = true,
                "embra.wifi=0" => wifi = false,
                _ => {}
            }
        }
        wifi
    }

    /// `embra.gpu=0`: no GPU module is loaded in this boot (NVIDIA's, xe,
    /// vmwgfx, amdgpu on aarch64; `embra_boot::gpu`), the way out when one misbehaves on some card: the
    /// display console then finds the card the firmware's framebuffer gives,
    /// or none. The last `1` or `0` wins, any other value is ignored, and
    /// without one the modules are loaded.
    pub fn gpu_modules(&self) -> bool {
        let mut gpu = true;
        for t in &self.tokens {
            match t.as_str() {
                "embra.gpu=1" => gpu = true,
                "embra.gpu=0" => gpu = false,
                _ => {}
            }
        }
        gpu
    }

    /// `embra.native=0`: no model server is started in this boot (native
    /// models, experimental), the way out when a native model takes the
    /// machine's memory or stops on its processor. The last `1` or `0` wins,
    /// any other value is ignored, and without one the settings on STATE
    /// decide.
    pub fn native(&self) -> bool {
        let mut native = true;
        for t in &self.tokens {
            match t.as_str() {
                "embra.native=1" => native = true,
                "embra.native=0" => native = false,
                _ => {}
            }
        }
        native
    }

    /// `embra.swarm=0`: no swarm service is started in this boot
    /// (embraOS-Epoch-Swarm, experimental), whatever the operator's setting
    /// on STATE says: the service listens to other machines, and this is the
    /// way to a boot that does not. The last `1` or `0` wins, any other
    /// value is ignored, and without one the setting decides.
    pub fn swarm(&self) -> bool {
        let mut swarm = true;
        for t in &self.tokens {
            match t.as_str() {
                "embra.swarm=1" => swarm = true,
                "embra.swarm=0" => swarm = false,
                _ => {}
            }
        }
        swarm
    }

    /// `embra.qnm=0`: no QNM service is started in this boot (embraOS-QNM,
    /// experimental), whatever its operator's setting says, and none of its
    /// parts changes a turn: the way out when the service or what it
    /// learned stands in a boot's way. The last `1` or `0` wins, any other
    /// value is ignored, and without one the setting decides
    /// (`embra_boot::qnm`), which is off until the operator switches it on.
    pub fn qnm(&self) -> bool {
        let mut qnm = true;
        for t in &self.tokens {
            match t.as_str() {
                "embra.qnm=1" => qnm = true,
                "embra.qnm=0" => qnm = false,
                _ => {}
            }
        }
        qnm
    }

    /// `embra.nativegpu=off`: the model server runs a model on the processor
    /// in this boot, never on a GPU, the way out when a GPU's driver or its
    /// memory fails a native model. `on`, or no word, lets embrad take the
    /// GPU the server lists (`embra_boot::native_model::chosen_device`). The
    /// last `on` or `off` wins, any other value is ignored.
    pub fn native_gpu(&self) -> bool {
        let mut gpu = true;
        for t in &self.tokens {
            match t.as_str() {
                "embra.nativegpu=on" => gpu = true,
                "embra.nativegpu=off" => gpu = false,
                _ => {}
            }
        }
        gpu
    }

    /// `embra.nativedraft=on`: the model server drafts tokens from the block
    /// a model's file carries for that (`NativeModel::drafts`) and checks a
    /// draft in one step (llama.cpp's `--spec-type draft-mtp`). Off without
    /// the word: on a processor a model writes slower with it, so it is for
    /// a GPU that holds the model. The last `on` or `off` wins, any other
    /// value is ignored.
    pub fn native_draft(&self) -> bool {
        let mut draft = false;
        for t in &self.tokens {
            match t.as_str() {
                "embra.nativedraft=on" => draft = true,
                "embra.nativedraft=off" => draft = false,
                _ => {}
            }
        }
        draft
    }

    /// `embra.kbd=<layout>`, the display console's keyboard layout; the
    /// last non-empty value.
    pub fn keyboard_layout(&self) -> Option<&str> {
        self.values(KEYBOARD_KEY).filter(|v| !v.is_empty()).last()
    }

    /// `embra.kioskscale=1|2`, the display console's device scale; the
    /// last value that is one of the two.
    pub fn kiosk_scale(&self) -> Option<u8> {
        self.values(KIOSK_SCALE_KEY)
            .filter_map(|v| match v {
                "1" => Some(1),
                "2" => Some(2),
                _ => None,
            })
            .last()
    }

    /// `embra.kioskmode=<width>x<height>|native`, the display console's
    /// video mode; the last value that is one of the two forms. Without one
    /// the display console asks for its default where the display offers it.
    pub fn kiosk_mode(&self) -> Option<KioskMode> {
        self.values(KIOSK_MODE_KEY).filter_map(KioskMode::parse).last()
    }

    /// `embra.kioskpaint=cpu|gpu`, how the display console's page is drawn;
    /// the last value that is one of the two, and WebKit's default without one.
    pub fn kiosk_paint(&self) -> KioskPaint {
        self.values(KIOSK_PAINT_KEY).filter_map(KioskPaint::parse).last().unwrap_or(KioskPaint::Gpu)
    }

    /// `embra.kioskgpu=on|off`, whether the display console draws on the
    /// GPU; the last value that is one of the two, and on without one.
    pub fn kiosk_gpu(&self) -> KioskGpu {
        self.values(KIOSK_GPU_KEY).filter_map(KioskGpu::parse).last().unwrap_or(KioskGpu::On)
    }
}

impl Cmdline {
    /// `embra.media=<device>`, the installation medium, instead of the scan
    /// of every block device; the last non-empty value.
    pub fn media(&self) -> Option<&str> {
        self.values(MEDIA_KEY).filter(|v| !v.is_empty()).last()
    }

    /// `embra.ntp=<host>[:<port>]|off`, the time server embrad asks at boot;
    /// the last value that is one of the forms, embrad's default without one.
    pub fn time_server(&self) -> TimeServer<'_> {
        self.values(TIME_SERVER_KEY).filter_map(TimeServer::parse).last().unwrap_or(TimeServer::Default)
    }

    /// `embra.install=<disk>`, the installer's target, unattended: a bare
    /// device name (`vda`, `sda`, `nvme0n1`); anything else is ignored.
    pub fn install_disk(&self) -> Option<&str> {
        self.values(INSTALL_KEY).filter(|v| bare_disk_name(v)).last()
    }

    /// `embra.upgrade=<disk>`, the installer's target for an upgrade in
    /// place, unattended: a bare device name, as `embra.install` takes one;
    /// anything else is ignored.
    pub fn upgrade_disk(&self) -> Option<&str> {
        self.values(UPGRADE_KEY).filter(|v| bare_disk_name(v)).last()
    }

    /// `embra.downgrade=1`: the installer's upgrade in place may write a
    /// release older than the installed one.
    pub fn allow_downgrade(&self) -> bool {
        self.last(DOWNGRADE_KEY) == Some("1")
    }

    /// `embra.license=accept`: the licence the medium carries is accepted
    /// on the kernel line. The word `accept` and nothing else, as its last
    /// occurrence says.
    pub fn license_accepted(&self) -> bool {
        self.last(LICENSE_KEY) == Some("accept")
    }

    /// `embra.loginreset=1`: the console login's record is removed at this
    /// boot. The last `1` or `0` wins, any other value is ignored.
    pub fn login_reset(&self) -> bool {
        let mut reset = false;
        for t in &self.tokens {
            match t.as_str() {
                "embra.loginreset=1" => reset = true,
                "embra.loginreset=0" => reset = false,
                _ => {}
            }
        }
        reset
    }

    /// `embra.esp=<partition identifier>`, the partition the boot menu was
    /// read from: the last value that is written as a GPT identifier is.
    /// GRUB says `none` of a device that is no partition; that, and any
    /// other word, is no value, so a garbled knob leaves the one before it.
    pub fn boot_partition(&self) -> Option<&str> {
        self.values(ESP_KEY).filter(|v| partition_identifier(v)).last()
    }
}

/// A GPT partition identifier as GRUB (`probe --part-uuid`) and the kernel
/// (`PARTUUID=` in a partition's uevent) both write one: five groups of
/// hexadecimal digits, 8-4-4-4-12, in either case.
pub fn partition_identifier(v: &str) -> bool {
    let mut groups = v.split('-');
    let whole = [8usize, 4, 4, 4, 12]
        .iter()
        .all(|len| groups.next().is_some_and(|g| g.len() == *len && g.bytes().all(|b| b.is_ascii_hexdigit())));
    whole && groups.next().is_none()
}

/// A bare device name (`vda`, `sda`, `nvme0n1`): lowercase letters and digits.
fn bare_disk_name(v: &str) -> bool {
    !v.is_empty() && v.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// Whether the display console is wanted: under the web console, on a
/// machine with a card (`/dev/dri/card*`), unless `embra.kiosk=0`. embrad
/// registers none where the kernel lists cards and none of them has a
/// connector (its `display::no_card_has_a_connector`). `embra.kiosk=1`
/// conjures no display, and the serial TUI (`embra.tui=1`) never has it.
pub fn display_console(web: bool, kiosk: Option<bool>, display_present: bool) -> bool {
    web && display_present && kiosk.unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embra_wifi_0_loads_no_wireless_driver_and_the_last_word_wins() {
        assert!(Cmdline::parse("console=ttyS0 quiet").wifi(), "without the knob the drivers are loaded");
        assert!(!Cmdline::parse("embra.wifi=0").wifi());
        assert!(Cmdline::parse("embra.wifi=0 embra.wifi=1").wifi());
        assert!(!Cmdline::parse("embra.wifi=1 quiet embra.wifi=0").wifi());
        assert!(Cmdline::parse("embra.wifi=no embra.wifi=").wifi(), "any other value is ignored");
    }

    #[test]
    fn embra_qnm_0_starts_no_qnm_service_and_the_last_word_wins() {
        assert!(Cmdline::parse("console=ttyS0 quiet").qnm(), "without the knob the setting decides");
        assert!(!Cmdline::parse("embra.qnm=0").qnm());
        assert!(Cmdline::parse("embra.qnm=0 embra.qnm=1").qnm());
        assert!(!Cmdline::parse("embra.qnm=1 quiet embra.qnm=0").qnm());
        assert!(Cmdline::parse("embra.qnm=no embra.qnm=").qnm(), "any other value is ignored");
        // The boot menu's list of knobs names it, as the feature is called.
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        let line = menu.lines().find(|l| l.contains("echo \"  embra.qnm=0 ")).expect("the boot menu's list of knobs has a line for embra.qnm=0");
        assert!(line.contains("embraOS-QNM, experimental"), "{line}");
    }

    #[test]
    fn embra_gpu_0_loads_no_gpu_module_and_the_last_word_wins() {
        assert!(Cmdline::parse("quiet").gpu_modules(), "without the knob the GPU modules load");
        assert!(!Cmdline::parse("embra.gpu=0").gpu_modules());
        assert!(Cmdline::parse("embra.gpu=0 embra.gpu=1").gpu_modules(), "the last word wins");
        assert!(Cmdline::parse("embra.gpu=off").gpu_modules(), "a value that is neither is ignored");
        // The boot menu's list of knobs names it, with every module the
        // build makes embrad's to load (buildroot/board/embraos/gpu.sh).
        let repo = concat!(env!("CARGO_MANIFEST_DIR"), "/../../");
        let menu = std::fs::read_to_string(format!("{repo}buildroot/board/embraos/grub.cfg.in")).unwrap();
        let line = menu.lines().find(|l| l.contains("echo \"  embra.gpu=0 ")).expect("the boot menu's list of knobs").to_lowercase();
        let script = std::fs::read_to_string(format!("{repo}buildroot/board/embraos/gpu.sh")).unwrap();
        let entries = script.lines().find_map(|l| l.strip_prefix("EMBRAOS_GPU_ENTRIES=\"")).expect("gpu.sh's modules").trim_end_matches('"');
        assert_eq!(entries.split_whitespace().count(), 4, "{entries}");
        for module in entries.split_whitespace() {
            assert!(line.contains(module), "the boot menu's embra.gpu=0 does not name {module}: {line}");
        }
    }

    #[test]
    fn embra_swarm_0_starts_no_swarm_service_and_the_last_word_wins() {
        assert!(Cmdline::parse("console=ttyS0 quiet").swarm(), "without the knob the setting decides");
        assert!(!Cmdline::parse("embra.swarm=0").swarm());
        assert!(Cmdline::parse("embra.swarm=0 embra.swarm=1").swarm());
        assert!(!Cmdline::parse("embra.swarm=1 quiet embra.swarm=0").swarm());
        assert!(Cmdline::parse("embra.swarm=off embra.swarm=").swarm(), "any other value is ignored");
        // The boot menu's list of knobs names it.
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        assert!(menu.contains("echo \"  embra.swarm=0 "), "the boot menu's list of knobs");
    }

    #[test]
    fn embra_native_0_starts_no_model_server_and_the_last_word_wins() {
        assert!(Cmdline::parse("console=ttyS0 quiet").native(), "without the knob the settings decide");
        assert!(!Cmdline::parse("embra.native=0").native());
        assert!(Cmdline::parse("embra.native=0 embra.native=1").native());
        assert!(!Cmdline::parse("embra.native=1 quiet embra.native=0").native());
        assert!(Cmdline::parse("embra.native=off embra.native=").native(), "any other value is ignored");
        // The boot menu's list of knobs names it.
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        assert!(menu.contains("echo \"  embra.native=0 "), "the boot menu's list of knobs");
        assert!(menu.contains("echo \"  embra.nativegpu=off "), "the boot menu's list of knobs");
    }

    #[test]
    fn embra_nativegpu_off_runs_the_model_on_the_processor_and_the_last_word_wins() {
        assert!(Cmdline::parse("quiet").native_gpu(), "without the knob a GPU may be taken");
        assert!(!Cmdline::parse("embra.nativegpu=off").native_gpu());
        assert!(Cmdline::parse("embra.nativegpu=off embra.nativegpu=on").native_gpu(), "the last word wins");
        assert!(Cmdline::parse("embra.nativegpu=0").native_gpu(), "a value that is neither is ignored");
    }

    #[test]
    fn embra_nativedraft_on_asks_for_the_draft_and_no_word_asks_for_none() {
        assert!(!Cmdline::parse("quiet").native_draft(), "without the knob no draft: a processor writes slower with one");
        assert!(Cmdline::parse("embra.nativedraft=on").native_draft());
        assert!(!Cmdline::parse("embra.nativedraft=on embra.nativedraft=off").native_draft(), "the last word wins");
        assert!(!Cmdline::parse("embra.nativedraft=1").native_draft(), "a value that is neither is ignored");
        assert!(!Cmdline::parse("embra.nativegpu=on").native_draft(), "another knob's word is not this one's");
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        assert!(menu.contains("echo \"  embra.nativedraft=on "), "the boot menu's list of knobs");
    }

    /// `embra.loginreset=1` asks for the console login's record to be
    /// removed at this boot; the boot menu offers it as an entry of its own
    /// and names it in its list of knobs.
    #[test]
    fn embra_loginreset_1_asks_for_the_reset_and_the_last_word_wins() {
        assert!(!Cmdline::parse("quiet").login_reset(), "without the knob the record stays");
        assert!(Cmdline::parse("embra.loginreset=1").login_reset());
        assert!(!Cmdline::parse("embra.loginreset=1 embra.loginreset=0").login_reset(), "the last word wins");
        assert!(Cmdline::parse("embra.loginreset=0 embra.loginreset=1").login_reset());
        assert!(!Cmdline::parse("embra.loginreset=yes").login_reset(), "a value that is neither is ignored");
        assert!(!Cmdline::parse("embra.login=1").login_reset(), "another word is not this one");
    }

    #[test]
    fn the_boot_menu_has_the_reset_entry_and_names_the_knob_in_its_list() {
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        let entry = "    menuentry \"Forget the console passphrase at this boot (embra.loginreset=1)\" {\n        shift\n        boot_slot \"$slot_active\" \"$active_dev\" \"embra.loginreset=1 $*\"\n    }\n";
        let diagnostics = menu.find("submenu \"Diagnostics\"").expect("the Diagnostics submenu");
        let at = menu.find(entry).expect("the entry boots the active slot with the knob and what the editor adds");
        assert!(at > diagnostics, "the entry is in the Diagnostics submenu");
        assert!(menu.contains("echo \"  embra.loginreset=1 "), "the boot menu's list of knobs");
        assert_eq!(LOGIN_RESET_KEY, "embra.loginreset");
    }

    #[test]
    fn the_boot_menu_offers_the_encryption_and_the_passphrase_change() {
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        let submenu = menu.find("submenu \"Disk encryption\" --id encryption {").expect("a top-level submenu");
        for (title, mode) in [("Encrypt STATE and DATA", "encrypt"), ("Change the disk passphrase", "passphrase")] {
            let entry = format!("    menuentry \"{title} (embra.mode={mode})\" {{\n        shift\n        boot_slot \"$slot_active\" \"$active_dev\" \"embra.mode={mode} $*\"\n    }}\n");
            let at = menu.find(&entry).unwrap_or_else(|| panic!("{title}: the active slot with the mode and what the editor adds"));
            assert!(at > submenu, "{title} is in the Disk encryption submenu");
            assert_eq!(BootMode::parse(mode).map(BootMode::name), Some(mode), "a mode embrad knows");
        }
        assert!(menu.contains("echo \"  embra.mode=update|backup|restore|encrypt|passphrase "), "the boot menu's list of knobs");
        assert!(menu.contains("Everything the Diagnostics,\n# Backup and Disk encryption entries read is exported here"), "the submenu's entries see the exported variables");
    }

    /// Both boot menus read the machine's SMBIOS OEM string for the
    /// launcher's knobs, and a machine's firmware has such a string of its
    /// own ("Default string", a board's name, an address). Neither menu
    /// puts the string on a kernel line: each takes the words of it that
    /// are `embra.*` knobs into `$extra`, and every kernel line ends in
    /// `$extra`. A word the kernel does not know is handed to the first
    /// process, and the kernel stops the boot at the 33rd.
    #[test]
    fn the_boot_menus_take_only_the_embra_knobs_of_the_firmwares_oem_string() {
        for name in ["grub.cfg.in", "grub-installer.cfg.in"] {
            let menu = std::fs::read_to_string(format!("{}/../../buildroot/board/embraos/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
            let code: Vec<&str> = menu.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("@@")).collect();
            // The table is read once, into a variable of its own.
            let reads: Vec<&str> = code.iter().copied().filter(|l| l.starts_with("smbios ")).collect();
            assert_eq!(reads, ["smbios --type 11 --get-string 4 --set=oem_string"], "{name}");
            // Its words that are knobs go into $extra, one at a time.
            let at = code
                .iter()
                .position(|l| *l == "for word in $oem_string; do")
                .unwrap_or_else(|| panic!("{name}: no loop over the string's words"));
            assert_eq!(
                code[at + 1..at + 5],
                [
                    r#"if regexp '^embra\.[a-z]' "$word"; then"#,
                    r#"if [ -z "$extra" ]; then set extra="$word"; else set extra="$extra $word"; fi"#,
                    "fi",
                    "done",
                ],
                "{name}"
            );
            let mut kernel_lines = 0;
            for (i, line) in code.iter().enumerate() {
                // Nothing but the loop writes $extra: it starts empty.
                if line.starts_with("set extra=") {
                    assert!(matches!(*line, "set extra=" | "set extra=\"\""), "{name}: {line}");
                } else if line.contains("set extra=") {
                    assert_eq!(i, at + 2, "{name}: {line}");
                }
                // The string itself reaches the loop, and nothing else.
                if line.contains("oem_string") && !line.starts_with("set oem_string=") {
                    assert!(line.starts_with("smbios ") || *line == "for word in $oem_string; do", "{name}: {line}");
                }
                if line.starts_with("linux ") {
                    kernel_lines += 1;
                    assert!(line.ends_with(" $extra"), "{name}: a kernel line that does not end in the knobs: {line}");
                }
            }
            assert!(kernel_lines >= 1, "{name}: no kernel line was read");
        }
    }

    /// The words the menus' pattern takes and the words it leaves, on the
    /// strings three machines' firmwares and the launcher have.
    #[test]
    fn the_menus_pattern_takes_a_knob_and_leaves_a_firmwares_word() {
        // `^embra\.[a-z]`, as the menus hand it to GRUB's regexp.
        let taken = |word: &str| word.strip_prefix("embra.").and_then(|rest| rest.chars().next()).is_some_and(|c| c.is_ascii_lowercase());
        let knobs = |string: &str| string.split_whitespace().filter(|w| taken(w)).collect::<Vec<_>>().join(" ");
        assert_eq!(knobs("embra.cols=120 embra.rows=40 embra.ntp=off"), "embra.cols=120 embra.rows=40 embra.ntp=off");
        assert_eq!(knobs("Default string"), "");
        assert_eq!(knobs("Supermicro motherboard-X11 Series"), "");
        assert_eq!(knobs("https://example.org/firmware"), "");
        assert_eq!(knobs("To be filled by O.E.M."), "");
        assert_eq!(knobs("ignore_loglevel embra.tui=1 video=efifb:off"), "embra.tui=1");
        assert_eq!(knobs("embra. embra.=1 EMBRA.TUI=1 xembra.tui=1 embra.Tui=1"), "");
        // Every knob the kernel line's reader knows is a word the pattern takes.
        let source = include_str!("cmdline.rs");
        let mut seen = 0;
        for word in source.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_')).filter(|w| w.starts_with("embra.") && w.len() > 6) {
            if word.ends_with('.') || word == "embra.Tui" {
                continue;
            }
            seen += 1;
            assert!(taken(word), "{word} is named in this file as a knob and the menus would drop it");
        }
        assert!(seen > 20, "the knobs of this file were not read: {seen}");
    }

    #[test]
    fn embra_slot_and_embra_mode_take_the_last_occurrence_and_refuse_an_unknown_value() {
        let c = Cmdline::parse("console=ttyS0 embra.slot=a quiet embra.slot=b embra.mode=update");
        assert_eq!(c.slot(), Ok(Some(Slot::B)));
        assert_eq!(c.mode(), Ok(BootMode::Update));
        assert!(!c.trial());

        let c = Cmdline::parse("console=ttyS0 root=/dev/vda2 ro quiet");
        assert_eq!(c.slot(), Ok(None));
        assert_eq!(c.mode(), Ok(BootMode::Normal));

        let c = Cmdline::parse("embra.slot=c");
        assert_eq!(c.slot(), Err(CmdlineError::InvalidSlot("c".into())));
        let c = Cmdline::parse("embra.mode=rescue");
        assert_eq!(c.mode(), Err(CmdlineError::UnknownMode("rescue".into())));
        assert!(c.mode().unwrap_err().to_string().contains("rescue"));

        let c = Cmdline::parse("embra.slot=b embra.trial=1");
        assert!(c.trial());
        assert_eq!(c.slot(), Ok(Some(Slot::B)));
        // A prefix is not a key: `embra.slots=` says nothing about the slot.
        let c = Cmdline::parse("embra.slots=zz");
        assert_eq!(c.slot(), Ok(None));
    }

    #[test]
    fn web_mode_is_the_last_word_of_embra_web_and_embra_tui() {
        assert!(!Cmdline::parse("console=ttyS0 quiet").web_console());
        assert!(Cmdline::parse("embra.web=1").web_console());
        assert!(!Cmdline::parse("embra.web=1 embra.web=0").web_console());
        assert!(!Cmdline::parse("embra.web=1 embra.tui=1").web_console());
        assert!(Cmdline::parse("embra.tui=1 embra.web=1").web_console());
        assert!(Cmdline::parse("embra.web=0 embra.tui=0").web_console());
        // An unknown value changes nothing.
        assert!(Cmdline::parse("embra.web=1 embra.web=yes").web_console());
    }

    #[test]
    fn the_knobs_keep_their_phase_1_meaning_and_the_last_value_wins() {
        let c = Cmdline::parse("embra.cols=120 embra.rows=40 embra.dbverbose=1 embra.loglevel=info,kg::traversal=debug embra.graphics=sixel");
        assert_eq!(c.terminal_size(), (120, 40));
        assert!(c.db_verbose());
        assert_eq!(c.log_level(), Some("info,kg::traversal=debug"));
        assert_eq!(c.graphics(), Some("sixel"));

        let c = Cmdline::parse("embra.cols=zz embra.dbverbose=0 embra.loglevel= embra.graphics=auto embra.graphics=");
        assert_eq!(c.terminal_size(), (80, 24));
        assert!(!c.db_verbose());
        assert_eq!(c.log_level(), None, "an empty value is no value");
        assert_eq!(c.graphics(), Some("auto"), "an empty value does not clear an earlier one");
        assert_eq!(Cmdline::parse("embra.loglevel=debug embra.loglevel=trace").log_level(), Some("trace"));
        assert!(Cmdline::read().tokens().iter().all(|t| !t.is_empty()));
    }
}

#[cfg(test)]
mod display_console_tests {
    use super::*;

    #[test]
    fn the_display_console_follows_embra_kiosk_and_is_on_by_default_where_a_display_exists() {
        assert!(!display_console(false, None, true), "the serial TUI never has it");
        assert!(!display_console(true, Some(true), false), "no display, no console, whatever the knob says");
        assert!(display_console(true, None, true), "on by default under the web console with a display");
        assert!(!display_console(true, Some(false), true), "embra.kiosk=0 turns it off");
        assert_eq!(Cmdline::parse("embra.web=1 embra.kiosk=0 embra.kiosk=1").kiosk(), Some(true), "the last word wins");
        assert_eq!(Cmdline::parse("embra.kiosk=maybe").kiosk(), None, "an unknown value changes nothing");
        assert_eq!(Cmdline::parse("quiet").kiosk(), None);
    }

    #[test]
    fn the_keyboard_layout_and_scale_knobs_take_the_last_usable_value() {
        let c = Cmdline::parse("embra.kbd=de embra.kbd= embra.kioskscale=3 embra.kioskscale=2");
        assert_eq!(c.keyboard_layout(), Some("de"));
        assert_eq!(c.kiosk_scale(), Some(2));
        assert_eq!(Cmdline::parse("quiet").keyboard_layout(), None);
        assert_eq!(Cmdline::parse("embra.kioskscale=4").kiosk_scale(), None);
    }

    /// The boot menu's own list of knobs (Diagnostics, Command-line knobs)
    /// names each knob of the display console, in the form it is typed in.
    #[test]
    fn the_boot_menus_list_of_knobs_names_the_display_consoles() {
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        let start = menu.find("menuentry \"Command-line knobs\"").expect("the entry");
        let list = &menu[start..start + menu[start..].find("\n    }\n").expect("the entry's end")];
        for key in [KIOSK_KEY, KEYBOARD_KEY, KIOSK_MODE_KEY, KIOSK_SCALE_KEY, KIOSK_PAINT_KEY, KIOSK_GPU_KEY] {
            assert!(list.lines().any(|l| l.trim_start().starts_with(&format!("echo \"  {key}="))), "the list has no line for {key}");
        }
        assert!(list.contains(&format!("echo \"  {KIOSK_PAINT_KEY}=cpu ")), "the one value that asks for something");
        assert!(list.contains(&format!("echo \"  {KIOSK_GPU_KEY}=off ")), "the one value that asks for something");
    }

    /// The display console draws on the GPU unless the line says `off`, and
    /// a value that is neither word asks nothing.
    #[test]
    fn the_gpu_drawing_knob_takes_on_or_off_and_the_last_well_formed_one_wins() {
        assert_eq!(Cmdline::parse("embra.web=1").kiosk_gpu(), KioskGpu::On, "without the knob");
        assert_eq!(Cmdline::parse("embra.kioskgpu=on").kiosk_gpu(), KioskGpu::On);
        assert_eq!(Cmdline::parse("embra.kioskgpu=off").kiosk_gpu(), KioskGpu::Off);
        assert_eq!(Cmdline::parse("embra.kioskgpu=on embra.kioskgpu=off").kiosk_gpu(), KioskGpu::Off, "the last occurrence");
        assert_eq!(Cmdline::parse("embra.kioskgpu=off embra.kioskgpu=on").kiosk_gpu(), KioskGpu::On);
        for line in ["embra.kioskgpu=OFF", "embra.kioskgpu=0", "embra.kioskgpu=", "embra.kioskgpu=no", "embra.kioskgpu=off,on"] {
            assert_eq!(Cmdline::parse(line).kiosk_gpu(), KioskGpu::On, "{line}");
        }
        assert_eq!(Cmdline::parse("embra.kioskgpu=off embra.kioskgpu=maybe").kiosk_gpu(), KioskGpu::Off, "a word that is neither is passed over");
    }

    /// The display console draws as WebKit does by default unless the line
    /// asks for the CPU painting, and a value that is neither word asks nothing.
    #[test]
    fn the_drawing_knob_takes_cpu_or_gpu_and_the_last_well_formed_one_wins() {
        assert_eq!(Cmdline::parse("embra.web=1").kiosk_paint(), KioskPaint::Gpu, "without the knob");
        assert_eq!(Cmdline::parse("embra.kioskpaint=gpu").kiosk_paint(), KioskPaint::Gpu);
        assert_eq!(Cmdline::parse("embra.kioskpaint=cpu").kiosk_paint(), KioskPaint::Cpu);
        assert_eq!(Cmdline::parse("embra.kioskpaint=gpu embra.kioskpaint=cpu").kiosk_paint(), KioskPaint::Cpu, "the last occurrence");
        assert_eq!(Cmdline::parse("embra.kioskpaint=cpu embra.kioskpaint=gpu").kiosk_paint(), KioskPaint::Gpu);
        for line in ["embra.kioskpaint=CPU", "embra.kioskpaint=1", "embra.kioskpaint=", "embra.kioskpaint=cpu,gpu", "embra.kioskpaint=software"] {
            assert_eq!(Cmdline::parse(line).kiosk_paint(), KioskPaint::Gpu, "{line}");
        }
        assert_eq!(Cmdline::parse("embra.kioskpaint=cpu embra.kioskpaint=fast").kiosk_paint(), KioskPaint::Cpu, "a word that is neither is passed over");
    }

    #[test]
    fn the_video_mode_knob_takes_a_size_or_native_and_the_last_well_formed_one_wins() {
        let mode = |line: &str| Cmdline::parse(line).kiosk_mode();
        assert_eq!(mode("quiet"), None);
        assert_eq!(mode("embra.kioskmode=1280x800"), Some(KioskMode::Size(1280, 800)));
        assert_eq!(mode("embra.kioskmode=native"), Some(KioskMode::Native));
        assert_eq!(mode("embra.kioskmode=1280x800 embra.kioskmode=native"), Some(KioskMode::Native), "the last one wins");
        assert_eq!(mode("embra.kioskmode=native embra.kioskmode=1600x900"), Some(KioskMode::Size(1600, 900)));
        // a value that is neither form is skipped, as GRUB's pattern skips it
        assert_eq!(mode("embra.kioskmode=1600x900 embra.kioskmode=big"), Some(KioskMode::Size(1600, 900)));
        for bad in ["", "1920", "1920x", "x1080", "0x1080", "1920x0", "+1920x1080", "1920x1080-32", "1920X1080", "Native", "123456x1", "01920x1080"] {
            assert_eq!(KioskMode::parse(bad), None, "{bad:?}");
        }
    }

    /// GRUB reads the knob too, for the firmware's framebuffer, by a pattern
    /// of its own: it takes what [`KioskMode::parse`] takes and no more, or
    /// the last knob of a line is one thing to it and another to embrad.
    /// Asked of grep, whose extended pattern is the one GRUB compiles.
    #[test]
    fn grub_takes_the_video_modes_that_embrad_takes() {
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).expect("the menu");
        let from = menu.find("embra\\.kioskmode=(").expect("the pattern") + "embra\\.kioskmode=".len();
        let pattern = &menu[from..from + menu[from..].find(')').expect("its end") + 1];
        for value in [
            "native", "1280x800", "1920x1080", "1x1", "99999x99999", "10x20", "", "0x0", "0x1080", "1920x0", "01920x1080", "1920x01080", "123456x1", "1x123456", "1920", "1920x", "x1080", "1920x1080-32",
            "1920X1080", "Native", "natives", "+1x1", "1x1x1",
        ] {
            let taken = std::process::Command::new("sh").args(["-c", "printf '%s\n' \"$1\" | grep -Exq -- \"$2\"", "sh", value, pattern]).status().expect("grep runs").success();
            assert_eq!(taken, KioskMode::parse(value).is_some(), "{value:?} by {pattern}");
        }
    }
}

#[cfg(test)]
mod install_tests {
    use super::*;

    #[test]
    fn install_mode_is_a_boot_mode_and_rescue_is_still_unknown() {
        assert_eq!(Cmdline::parse("embra.mode=install").mode(), Ok(BootMode::Install));
        assert_eq!(BootMode::Install.name(), "install");
        assert_eq!(BootMode::parse("install"), Some(BootMode::Install));
        assert!(matches!(Cmdline::parse("embra.mode=rescue").mode(), Err(CmdlineError::UnknownMode(_))));
    }

    #[test]
    fn encrypt_and_passphrase_are_boot_modes_and_rescue_is_still_unknown() {
        for (word, mode) in [("encrypt", BootMode::Encrypt), ("passphrase", BootMode::Passphrase)] {
            assert_eq!(Cmdline::parse(&format!("embra.mode={word}")).mode(), Ok(mode));
            assert_eq!(BootMode::parse(word), Some(mode));
            assert_eq!(mode.name(), word, "the name is the word on the kernel line");
        }
        let unknown = Cmdline::parse("embra.mode=rescue").mode().unwrap_err().to_string();
        for named in ["update", "backup", "restore", "encrypt", "passphrase", "install"] {
            assert!(unknown.contains(named), "the refusal lists {named}: {unknown}");
        }
        assert_eq!(BootMode::parse("encrypted"), None, "the word, not a prefix");
    }

    #[test]
    fn the_medium_and_the_unattended_disk_come_from_their_knobs() {
        let c = Cmdline::parse("embra.mode=install embra.media=/dev/sr0 embra.install=sda embra.install=vda");
        assert_eq!(c.media(), Some("/dev/sr0"));
        assert_eq!(c.install_disk(), Some("vda"), "the last wins");
        assert_eq!(Cmdline::parse("embra.install=/dev/sda").install_disk(), None, "a bare name only");
        assert_eq!(Cmdline::parse("embra.install=sd;rm").install_disk(), None);
        assert_eq!(Cmdline::parse("quiet").media(), None);
    }

    #[test]
    fn the_upgrade_knob_names_a_disk_as_the_install_knob_does_and_the_downgrade_knob_is_a_switch() {
        let c = Cmdline::parse("embra.mode=install embra.upgrade=sda embra.upgrade=nvme0n1 embra.downgrade=1");
        assert_eq!(c.upgrade_disk(), Some("nvme0n1"), "the last wins");
        assert_eq!(c.install_disk(), None, "an upgrade names no clean install");
        assert!(c.allow_downgrade());
        assert_eq!(Cmdline::parse("embra.upgrade=/dev/sda").upgrade_disk(), None, "a bare name only");
        assert_eq!(Cmdline::parse("embra.upgrade=").upgrade_disk(), None);
        assert!(!Cmdline::parse("embra.upgrade=vda embra.downgrade=yes").allow_downgrade(), "1 and nothing else");
        assert!(!Cmdline::parse("embra.upgrade=vda").allow_downgrade());
        assert_eq!(Cmdline::parse("embra.install=vda").upgrade_disk(), None);
        // The licence's acceptance beside them: the word accept and nothing else, the last occurrence.
        assert!(Cmdline::parse("embra.mode=install embra.install=vda embra.license=accept").license_accepted());
        for line in ["embra.install=vda", "embra.license=1", "embra.license=yes", "embra.license=ACCEPT", "embra.license=", "embra.license=accept embra.license=no"] {
            assert!(!Cmdline::parse(line).license_accepted(), "{line}");
        }
        assert!(Cmdline::parse("embra.license=no embra.license=accept").license_accepted(), "the last occurrence");
    }
}

#[cfg(test)]
mod time_server_tests {
    use super::*;

    #[test]
    fn the_time_server_knob_names_a_host_a_port_or_off_and_the_last_well_formed_one_wins() {
        let check = |line: &str, want: TimeServer<'_>| assert_eq!(Cmdline::parse(line).time_server(), want, "{line}");
        check("console=ttyS0 quiet", TimeServer::Default);
        check("embra.ntp=off", TimeServer::Off);
        check("embra.ntp=ntp.example.org", TimeServer::Named { host: "ntp.example.org", port: 123 });
        check("embra.ntp=10.0.2.2:12300", TimeServer::Named { host: "10.0.2.2", port: 12300 });
        check("embra.ntp=2606:4700:f1::1", TimeServer::Named { host: "2606:4700:f1::1", port: 123 });
        check("embra.ntp=[2606:4700:f1::1]:1123", TimeServer::Named { host: "2606:4700:f1::1", port: 1123 });
        check("embra.ntp=[::1]", TimeServer::Named { host: "::1", port: 123 });
        // the last one wins
        check("embra.ntp=off embra.ntp=time.example.org", TimeServer::Named { host: "time.example.org", port: 123 });
        check("embra.ntp=time.example.org embra.ntp=off", TimeServer::Off);
        // a value that is none of the forms is skipped: the one before it stands
        check("embra.ntp=off embra.ntp=bad_host", TimeServer::Off);
        for bad in ["", "a b", "host:", "host:0", "host:99999", "host:12x", ":123", "-host", ".host", "ho$t", "[host]:123", "[::1]123", "[::1", "host/path", "http://host"] {
            assert_eq!(TimeServer::parse(bad), None, "{bad:?}");
        }
        assert_eq!(TimeServer::NTP_PORT, 123);
    }
}

#[cfg(test)]
mod boot_partition_tests {
    use super::*;

    #[test]
    fn the_boot_menus_partition_is_an_identifier_and_the_last_well_formed_one_wins() {
        let id = "0fc63daf-8483-4772-8e79-3d69d8477de4";
        assert_eq!(Cmdline::parse("console=ttyS0 quiet embra.slot=a").boot_partition(), None, "a line without the knob");
        assert_eq!(Cmdline::parse(&format!("embra.slot=a embra.esp={id} embra.web=1")).boot_partition(), Some(id));
        // The last one that is an identifier: an entry's knob or the host's string comes after the menu's own.
        let other = "A1B2C3D4-0000-1111-2222-333344445555";
        assert_eq!(Cmdline::parse(&format!("embra.esp={id} quiet embra.esp={other}")).boot_partition(), Some(other));
        // What GRUB says of a device that is no partition, and every other word, is no value.
        for garbled in ["none", "", "vda1", "0fc63daf-8483-4772-8e79", "0fc63daf-8483-4772-8e79-3d69d8477de4-00", "0fc63daf84834772-8e79-3d69d8477de4", "zfc63daf-8483-4772-8e79-3d69d8477de4"] {
            assert_eq!(Cmdline::parse(&format!("embra.esp={id} embra.esp={garbled}")).boot_partition(), Some(id), "{garbled:?}");
            assert!(!partition_identifier(garbled), "{garbled:?}");
        }
        assert!(partition_identifier(id) && partition_identifier(other));
    }

    /// The installed disk's boot menu asks GRUB once for the identifier of
    /// the partition it was read from, and every kernel line it writes
    /// carries it, before the entry's knobs and the host's string, which may
    /// name another. The variable is exported: an entry inside a submenu
    /// reads an unexported one as empty.
    #[test]
    fn the_installed_disks_boot_menu_names_the_partition_it_was_read_from() {
        let menu = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub.cfg.in")).unwrap();
        let code: Vec<&str> = menu.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
        // Asked once, of $root, into a variable of its own.
        let asked: Vec<&str> = code.iter().copied().filter(|l| l.starts_with("probe ")).collect();
        assert_eq!(asked, [r#"probe --set=esp_uuid --part-uuid "$root""#]);
        // The knob is made of that answer alone, and of none when GRUB has no partition to name.
        let at = code.iter().position(|l| l.starts_with("probe ")).unwrap();
        assert_eq!(
            code[at + 1..at + 6],
            [
                r#"if [ -n "$esp_uuid" ]; then"#,
                r#"if [ "$esp_uuid" != "none" ]; then"#,
                r#"set esp_knob="embra.esp=$esp_uuid""#,
                "fi",
                "fi",
            ]
        );
        for line in &code {
            if line.contains("set esp_knob=") {
                assert!(matches!(*line, "set esp_knob=" | r#"set esp_knob="embra.esp=$esp_uuid""#), "{line}");
            }
        }
        assert!(code.iter().position(|l| *l == "set esp_knob=").unwrap() < at, "the knob starts empty");
        // Every kernel line: GRUB's defaults, this knob, the entry's knobs, the host's string.
        let kernel: Vec<&str> = code.iter().copied().filter(|l| l.starts_with("linux ")).collect();
        assert!(!kernel.is_empty());
        for line in kernel {
            assert!(line.ends_with(" embra.slot=$1 embra.web=1 $esp_knob $3 $extra"), "{line}");
        }
        let exported = code.iter().find(|l| l.starts_with("export ")).expect("the menu's export line");
        for name in ["esp_knob", "esp_uuid"] {
            assert!(exported.split_whitespace().any(|w| w == name), "{name} is not exported: {exported}");
        }
        // The knob's name is the one this file reads.
        assert!(menu.contains(&format!("{ESP_KEY}=$esp_uuid")));
        // The medium's own menu boots the medium and names no disk.
        let medium = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../buildroot/board/embraos/grub-installer.cfg.in")).unwrap();
        assert!(!medium.contains(ESP_KEY));
    }
}

#[cfg(test)]
mod boot_environment_tests {
    use super::{kept_at_boot, kept_environment, KEPT_AT_BOOT};
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn pid_one_keeps_home_and_term_and_drops_the_rest_of_the_boot_line() {
        assert_eq!(KEPT_AT_BOOT, ["HOME", "TERM"]);
        for kept in KEPT_AT_BOOT {
            assert!(kept_at_boot(kept), "{kept} is kept");
        }
        // The loader's variables, glibc's and musl's, are among the rest.
        for dropped in [
            "EMBRA_PROVIDER", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "EMBRA_API_KEY", "GITHUB_TOKEN", "EMBRA_OLLAMA_BEARER", "EMBRA_CA_DIR", "EMBRA_WEB_TOKEN", "RUST_LOG", "embra",
            "LD_PRELOAD", "LD_LIBRARY_PATH", "LD_AUDIT", "LD_BIND_NOW", "LD_DEBUG", "GLIBC_TUNABLES", "MALLOC_ARENA_MAX", "PATH", "path", "HOME ", "=a", "",
        ] {
            assert!(!kept_at_boot(dropped), "{dropped} never reaches a service from the boot line");
        }
    }

    #[test]
    fn an_environment_is_split_into_the_kept_variables_in_order_and_the_names_of_the_rest() {
        let os = |s: &str| OsString::from(s);
        let vars = vec![
            (os("LD_PRELOAD"), os("/embra/workspace/x.so")),
            (os("TERM"), OsString::from_vec(b"linux\xff".to_vec())),
            (os("=a"), os("b")),
            (OsString::from_vec(b"N\xffAME".to_vec()), os("v")),
            (os("HOME"), os("/")),
            (os("GLIBC_TUNABLES"), os("glibc.malloc.check=3")),
            (os("PATH"), os("/bin")),
        ];
        let (kept, dropped) = kept_environment(vars);
        assert_eq!(kept, vec![(os("TERM"), OsString::from_vec(b"linux\xff".to_vec())), (os("HOME"), os("/"))], "in their order, the values as they are");
        assert_eq!(dropped, vec![os("LD_PRELOAD"), os("=a"), OsString::from_vec(b"N\xffAME".to_vec()), os("GLIBC_TUNABLES"), os("PATH")]);
    }
}
